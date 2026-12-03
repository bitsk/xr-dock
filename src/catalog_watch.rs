// SPDX-License-Identifier: GPL-3.0-or-later
//! Watch application installs and removals without repeatedly scanning an idle desktop.
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CString, OsStr},
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
};

pub struct CatalogWatch {
    fd: OwnedFd,
    roots: Vec<PathBuf>,
    watches: BTreeMap<i32, PathBuf>,
}

impl CatalogWatch {
    pub fn new(roots: &[PathBuf]) -> io::Result<Self> {
        // SAFETY: inotify_init1 returns a new descriptor with no borrowed arguments.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful descriptor is uniquely owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let cwd = std::env::current_dir()?;
        let mut watcher = Self {
            fd,
            roots: roots.iter().map(|p| cwd.join(p)).collect(),
            watches: BTreeMap::new(),
        };
        watcher.update_watches()?;
        Ok(watcher)
    }

    pub fn changed(&mut self) -> io::Result<bool> {
        let mut changed = false;
        let mut retired = BTreeSet::new();
        let mut buffer = [0u8; 16384];
        loop {
            // SAFETY: buffer is writable for exactly the supplied length.
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if n < 0 {
                match io::Error::last_os_error().kind() {
                    io::ErrorKind::WouldBlock => break,
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(io::Error::last_os_error()),
                }
            }
            if n == 0 {
                break;
            }
            let mut offset = 0;
            let header = std::mem::size_of::<libc::inotify_event>();
            while offset + header <= n as usize {
                // SAFETY: a complete header is present; a byte buffer need not be aligned.
                let event = unsafe {
                    buffer
                        .as_ptr()
                        .add(offset)
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                let end = offset + header + event.len as usize;
                if end > n as usize {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated application directory event",
                    ));
                }
                if event.mask & libc::IN_Q_OVERFLOW != 0 {
                    changed = true;
                } else if let Some(dir) = self.watches.get(&event.wd) {
                    if event.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED)
                        != 0
                    {
                        retired.insert(event.wd);
                    }
                    let name = &buffer[offset + header..end];
                    let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
                    let path = dir.join(OsStr::from_bytes(name));
                    changed |= event.mask
                        & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED)
                        != 0
                        || (event.mask & libc::IN_ISDIR != 0
                            && self
                                .roots
                                .iter()
                                .any(|root| path.starts_with(root) || root.starts_with(&path)))
                        || (path.file_name() == Some(OsStr::new("apps.json"))
                            && self
                                .roots
                                .iter()
                                .any(|r| r == dir && r.ends_with("xr-synapse/android-apps")))
                        || (path.extension().is_some_and(|ext| ext == "desktop")
                            && self.roots.iter().any(|root| path.starts_with(root)));
                }
                offset = end;
            }
        }
        if changed {
            for wd in retired {
                self.watches.remove(&wd);
                // SAFETY: this watch belonged to this descriptor; already removed IDs are harmless.
                unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
            }
            self.update_watches()?;
        }
        Ok(changed)
    }

    fn update_watches(&mut self) -> io::Result<()> {
        let mut wanted = BTreeSet::new();
        for root in &self.roots {
            if root.is_dir() {
                collect_dirs(root, 0, &mut wanted);
            } else if let Some(parent) = root.ancestors().skip(1).find(|p| p.is_dir()) {
                // XDG_DATA_HOME/applications may not exist until the first user install.
                wanted.insert(parent.to_path_buf());
            }
        }
        self.watches.retain(|wd, path| {
            if wanted.contains(path) {
                true
            } else {
                // SAFETY: this descriptor and watch ID belong to this watcher.
                unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), *wd) };
                false
            }
        });
        for path in wanted {
            if self.watches.values().any(|p| p == &path) {
                continue;
            }
            let name = CString::new(path.as_os_str().as_bytes())?;
            let mask = libc::IN_CLOSE_WRITE
                | libc::IN_MOVED_TO
                | libc::IN_MOVED_FROM
                | libc::IN_CREATE
                | libc::IN_DELETE
                | libc::IN_ATTRIB
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF
                | libc::IN_ONLYDIR;
            // SAFETY: name is NUL-terminated and remains valid for this call.
            let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), name.as_ptr(), mask) };
            if wd < 0 {
                let error = io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) {
                    continue;
                }
                return Err(error);
            }
            self.watches.insert(wd, path);
        }
        Ok(())
    }
}

fn collect_dirs(dir: &Path, depth: usize, out: &mut BTreeSet<PathBuf>) {
    if depth > 8 {
        return;
    }
    out.insert(dir.to_path_buf());
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                collect_dirs(&entry.path(), depth + 1, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, model::Model};

    #[test]
    fn running_catalog_tracks_install_replace_and_remove() {
        let temp = std::env::temp_dir().join(format!("xr-dock-catalog-{}", std::process::id()));
        fs::create_dir_all(&temp).unwrap();
        let apps = temp.join("applications");
        let dirs = vec![apps.clone()];
        let mut watcher = CatalogWatch::new(&dirs).unwrap();
        let mut model = Model::new(vec![], vec![]);
        model.menu_open = true;
        assert!(!watcher.changed().unwrap());
        fs::create_dir_all(&apps).unwrap();
        let desktop = apps.join("org.openkylin.XRFiles.desktop");
        fs::write(&desktop, "[Desktop Entry]\nType=Application\nName=XR Files\nExec=xr-files-desktop\nCategories=FileManager;\n").unwrap();
        assert!(watcher.changed().unwrap());
        let catalog = catalog::load(&dirs);
        assert!(model.refresh_catalog(catalog.clone(), catalog::pinned(&catalog, &[])));
        assert_eq!(model.pinned[0].id, "org.openkylin.XRFiles.desktop");
        assert!(model.scene().widgets.iter().any(|w| w.text == "XR Files"));

        // An atomic desktop-file replacement must update an already open launcher.
        fs::write(apps.join("entry.tmp"), "[Desktop Entry]\nType=Application\nName=Hidden Files\nExec=xr-files-desktop\nHidden=true\n").unwrap();
        fs::rename(apps.join("entry.tmp"), &desktop).unwrap();
        assert!(watcher.changed().unwrap());
        let catalog = catalog::load(&dirs);
        assert!(model.refresh_catalog(catalog.clone(), catalog::pinned(&catalog, &[])));
        assert!(model.apps.is_empty() && model.pinned.is_empty());
        assert!(model.menu_open);
        fs::remove_file(&desktop).unwrap();
        assert!(watcher.changed().unwrap());
        assert!(!watcher.changed().unwrap());
        fs::write(apps.join("unrelated.txt"), "not an application").unwrap();
        assert!(!watcher.changed().unwrap());
        // Replacing the whole directory must retire the watch on its old inode.
        fs::rename(&apps, temp.join("old-applications")).unwrap();
        fs::create_dir(&apps).unwrap();
        fs::write(
            &desktop,
            "[Desktop Entry]\nType=Application\nName=XR Files\nExec=xr-files-desktop\n",
        )
        .unwrap();
        assert!(watcher.changed().unwrap());
        fs::remove_file(&desktop).unwrap();
        assert!(watcher.changed().unwrap());
        fs::remove_dir_all(&temp).unwrap();
    }
}
