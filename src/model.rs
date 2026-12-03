// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    catalog::App,
    clock::Clock,
    tasks::{self, TaskGroup},
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use xr_spatial_kit::{Action, InteractionState, Kind, Phase, PointerEvent, Scene, Widget, taskbar};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Window {
    pub surface_id: String,
    pub window_server_generation: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub mapped: bool,
    #[serde(default)]
    pub workspace: u32,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub role: String,
}
#[derive(Clone, Debug)]
pub enum Intent {
    Launch(String),
    Focus(Window),
    Workspace(u32),
}

pub struct Model {
    pub apps: Vec<App>,
    pub pinned: Vec<App>,
    pub windows: Vec<Window>,
    pub active_workspace: u32,
    pub state_revision: Option<u64>,
    pub awaiting_snapshot: bool,
    pub menu_open: bool,
    pub page: usize,
    category: usize,
    pub android: Option<Vec<App>>,
    android_folder: bool,
    pub task_page: usize,
    pub status: String,
    pub widgets: BTreeMap<String, Widget>,
    pub interactions: BTreeMap<String, InteractionState>,
    pub intents: BTreeMap<String, Intent>,
    group_actions: BTreeMap<String, String>,
    selected_group: Option<String>,
    window_page: usize,
    pending_focus: Option<(String, String)>,
    pub show_date: bool,
    clock: Clock,
}
impl Model {
    pub fn new(apps: Vec<App>, pinned: Vec<App>) -> Self {
        Self {
            apps,
            pinned,
            windows: Vec::new(),
            active_workspace: 0,
            state_revision: None,
            awaiting_snapshot: true,
            menu_open: false,
            page: 0,
            category: 0,
            android: None,
            android_folder: false,
            task_page: 0,
            status: String::new(),
            widgets: BTreeMap::new(),
            interactions: BTreeMap::new(),
            intents: BTreeMap::new(),
            group_actions: BTreeMap::new(),
            selected_group: None,
            window_page: 0,
            pending_focus: None,
            show_date: true,
            clock: Clock::new(),
        }
    }
    pub fn snapshot(&mut self, payload: &Value, incremental: bool) -> Result<bool> {
        let revision: u64 = payload["state_revision"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing state revision"))?
            .parse()?;
        if incremental {
            if self.awaiting_snapshot {
                return Ok(false);
            }
            if let Some(previous) = self.state_revision {
                if revision <= previous {
                    return Ok(false);
                }
                if revision != previous + 1 {
                    self.awaiting_snapshot = true;
                    return Ok(false);
                }
            }
        }
        let workspace = payload["active_workspace"].as_u64().unwrap_or(0);
        ensure!(workspace < 4, "unknown workspace");
        let windows: Vec<Window> =
            serde_json::from_value::<Vec<Window>>(payload["windows"].clone())?
                .into_iter()
                .filter(|w| w.mapped && (w.role.is_empty() || w.role == "toplevel"))
                .collect();
        let changed = self.state_revision.is_none()
            || windows != self.windows
            || workspace as u32 != self.active_workspace;
        if workspace as u32 != self.active_workspace {
            self.task_page = 0;
        }
        self.windows = windows;
        self.active_workspace = workspace as u32;
        self.state_revision = Some(revision);
        self.awaiting_snapshot = false;
        Ok(changed)
    }
    pub fn tick_clock(&mut self) -> bool {
        self.clock.refresh()
    }
    pub fn refresh_catalog(&mut self, apps: Vec<App>, pinned: Vec<App>) -> bool {
        if self.apps == apps && self.pinned == pinned {
            return false;
        }
        self.cancel();
        self.apps = apps;
        self.pinned = pinned;
        // The next scene clamps the page against the active category.
        self.task_page = 0;
        // Ignore actions from retired catalog widgets until the new scene is built.
        self.widgets.clear();
        self.intents.clear();
        self.group_actions.clear();
        true
    }
    fn task_groups(&self) -> Vec<TaskGroup> {
        tasks::groups(
            &self.apps,
            self.android.as_deref().unwrap_or(&[]),
            &self.pinned,
            &self.windows,
            self.active_workspace,
        )
    }
    /// A focus in another workspace is sent only after its authoritative
    /// snapshot confirms the workspace transition, never optimistically.
    pub fn ready_intent(&mut self) -> Option<Intent> {
        if self.awaiting_snapshot {
            return None;
        }
        let (generation, surface) = self.pending_focus.as_ref()?;
        let window = self
            .windows
            .iter()
            .find(|w| &w.window_server_generation == generation && &w.surface_id == surface)
            .cloned();
        let Some(window) = window else {
            self.pending_focus = None;
            return None;
        };
        if window.workspace != self.active_workspace {
            return None;
        }
        self.pending_focus = None;
        Some(Intent::Focus(window))
    }
    fn choose_window(&mut self, target: Window) -> Option<Intent> {
        let window = self
            .windows
            .iter()
            .find(|w| {
                w.window_server_generation == target.window_server_generation
                    && w.surface_id == target.surface_id
            })?
            .clone();
        self.selected_group = None;
        if window.workspace != self.active_workspace {
            self.pending_focus = Some((
                window.window_server_generation.clone(),
                window.surface_id.clone(),
            ));
            Some(Intent::Workspace(window.workspace))
        } else {
            self.pending_focus = None;
            Some(Intent::Focus(window))
        }
    }
    fn launch_or_focus(&mut self, app_id: String) -> Option<Intent> {
        let wm_class = self
            .apps
            .iter()
            .find(|app| app.id == app_id)
            .map(|app| app.startup_wm_class.to_lowercase())
            .unwrap_or_default();
        // A clicked desktop entry explicitly declares its activation class.
        // This also handles multiple launchers belonging to one Office process,
        // without inventing a desktop ID for an ambiguous running task group.
        let group = self.task_groups().into_iter().find(|group| {
            group.key == app_id
                || (!wm_class.is_empty()
                    && group
                        .windows
                        .iter()
                        .any(|window| window.app_id.to_lowercase() == wm_class))
        });
        if let Some(group) = group {
            self.activate_group(&group.key)
        } else {
            Some(Intent::Launch(app_id))
        }
    }
    fn activate_group(&mut self, key: &str) -> Option<Intent> {
        self.pending_focus = None;
        let group = self.task_groups().into_iter().find(|g| g.key == key)?;
        self.menu_open = false;
        if group.windows.len() == 1 {
            return self.choose_window(group.windows[0].clone());
        }
        if self.selected_group.as_deref() == Some(key) {
            self.selected_group = None;
        } else {
            self.selected_group = Some(key.into());
            self.window_page = 0;
        }
        None
    }
    pub fn scene(&mut self) -> Scene {
        let mut scene = Scene::new(
            taskbar::CENTER_LOGICAL,
            taskbar::CENTER_SIZE,
            taskbar::CENTER_POSITION,
            taskbar::POLICY,
        )
        .with_rotation(taskbar::ROTATION);
        let mut intents = BTreeMap::new();
        let mut group_actions = BTreeMap::new();
        scene.push(Widget::card(
            "dock-background",
            [
                0.0,
                0.0,
                taskbar::CENTER_LOGICAL[0],
                taskbar::LOGICAL_HEIGHT,
            ],
            "dock.background",
        ));
        scene.push(
            Widget::spatial_group(
                "data-island",
                taskbar::SIDE_LOGICAL,
                taskbar::SIDE_SIZE,
                taskbar::LEFT_POSITION,
            )
            .with_spatial_policy(taskbar::POLICY)
            .with_rotation(taskbar::ROTATION),
        );
        scene.push(
            Widget::card(
                "data-island-background",
                [0.0, 0.0, taskbar::SIDE_LOGICAL[0], taskbar::LOGICAL_HEIGHT],
                "dock.background",
            )
            .parent("data-island"),
        );
        scene.push(
            Widget::text(
                "local-clock",
                [18.0, 9.0, 116.0, 54.0],
                &self.clock.time,
                "taskbar.clock",
            )
            .parent("data-island"),
        );
        if self.show_date {
            scene.push(
                Widget::card(
                    "clock-separator",
                    [146.0, 19.0, 1.0, 34.0],
                    "taskbar.separator",
                )
                .parent("data-island"),
            );
            scene.push(
                Widget::text(
                    "local-date",
                    [157.0, 16.0, 171.0, 40.0],
                    &self.clock.date_weekday,
                    "taskbar.caption",
                )
                .parent("data-island"),
            );
        }
        scene.push(
            Widget::button(
                "launcher",
                [18.0, 8.0, 56.0, 56.0],
                "",
                "open-launcher",
                "dock.app-icon",
            )
            .with_icon("ukui-xr-launcher"),
        );
        scene.push(Widget::card(
            "launcher-separator",
            [88.0, 18.0, 1.0, 36.0],
            "taskbar.separator",
        ));
        let groups = self.task_groups();
        let pinned_ids: BTreeSet<_> = self.pinned.iter().map(|p| p.id.as_str()).collect();
        let unpinned: Vec<_> = groups
            .iter()
            .filter(|g| !pinned_ids.contains(g.key.as_str()))
            .collect();
        let overflow = self.pinned.len() + unpinned.len() > 8;
        let capacity: usize = if overflow { 7 } else { 8 };
        let running_slots = capacity.saturating_sub(self.pinned.len()).max(1);
        let task_pages = unpinned.len().div_ceil(running_slots).max(1);
        self.task_page = self.task_page.min(task_pages - 1);
        let visible_running: Vec<_> = unpinned
            .iter()
            .skip(self.task_page * running_slots)
            .take(running_slots)
            .collect();
        let visible_count = self.pinned.len() + visible_running.len();
        let (left, available) = if overflow { (151., 396.) } else { (110., 480.) };
        let gap = if visible_count > 1 {
            ((available - visible_count as f32 * 56.0) / (visible_count - 1) as f32)
                .clamp(0.0, 20.0)
        } else {
            0.0
        };
        let span = visible_count as f32 * 56.0 + visible_count.saturating_sub(1) as f32 * gap;
        let app_start = left + (available - span) / 2.0;
        let app_step = 56.0 + gap;
        for (i, app) in self.pinned.iter().enumerate() {
            let id = app_node("dock-app", &app.id);
            let group = groups.iter().find(|g| g.key == app.id);
            app_button(
                &mut scene,
                &id,
                app_start + i as f32 * app_step,
                app_icon(app),
                group.is_some_and(|g| g.focused()),
                group.is_some(),
            );
            if let Some(group) = group {
                group_actions.insert(id, group.key.clone());
            } else {
                intents.insert(id, Intent::Launch(app.id.clone()));
            }
        }
        for (i, group) in visible_running.into_iter().enumerate() {
            let id = app_node("running-app", &group.key);
            app_button(
                &mut scene,
                &id,
                app_start + (self.pinned.len() + i) as f32 * app_step,
                if group.key == "org.openkylin.Zhiwei.desktop" {
                    "xr-zhiwei-crystal-symbolic"
                } else {
                    &group.icon
                },
                group.focused(),
                true,
            );
            group_actions.insert(id, group.key.clone());
        }
        if task_pages > 1 {
            scene.push(
                Widget::button(
                    "tasks-prev",
                    [94., 10., 52., 52.],
                    "",
                    "tasks-prev",
                    "dock.app-icon",
                )
                .with_icon("go-previous")
                .enabled(self.task_page > 0),
            );
            scene.push(
                Widget::button(
                    "tasks-next",
                    [555., 10., 52., 52.],
                    "",
                    "tasks-next",
                    "dock.app-icon",
                )
                .with_icon("go-next")
                .enabled(self.task_page + 1 < task_pages),
            );
        }
        if self.menu_open {
            self.launcher(&mut scene, &mut intents);
        }
        if let Some(key) = self.selected_group.clone() {
            if let Some(group) = groups.iter().find(|g| g.key == key) {
                let panel = "window-picker";
                let pages = group.windows.len().div_ceil(6).max(1);
                self.window_page = self.window_page.min(pages - 1);
                scene.push(
                    Widget::horizon_panel(panel, [720., 432.], [0.82, 0.492], 0., 8., 1.72)
                        .with_action(format!(
                            "{}window-picker",
                            xr_protocols::PANEL_WINDOW_CONTROLS
                        )),
                );
                scene.push(
                    Widget::card(
                        "window-picker-background",
                        [0., 0., 720., 432.],
                        "panel.background",
                    )
                    .parent(panel),
                );
                scene.push(
                    Widget::text(
                        "window-picker-title",
                        [20.0, 16.0, 412.0, 32.0],
                        &format!(
                            "{} · {} 个窗口",
                            short(&group.name, 18),
                            group.windows.len()
                        ),
                        "text.primary",
                    )
                    .parent(panel),
                );
                scene.push(
                    Widget::button(
                        "window-picker-close",
                        [640., 12., 56., 56.],
                        "",
                        "window-picker-close",
                        "button.icon",
                    )
                    .with_icon("window-close")
                    .parent(panel),
                );
                for (i, window) in group
                    .windows
                    .iter()
                    .skip(self.window_page * 6)
                    .take(6)
                    .enumerate()
                {
                    let id = format!(
                        "pick-{}-{}",
                        window.window_server_generation, window.surface_id
                    );
                    let title = if window.title.is_empty() {
                        &window.app_id
                    } else {
                        &window.title
                    };
                    scene.push(
                        Widget::button(
                            &id,
                            [
                                24. + (i % 2) as f32 * 346.,
                                84. + (i / 2) as f32 * 90.,
                                326.,
                                76.,
                            ],
                            &format!("{} · 工作区 {}", short(title, 14), window.workspace + 1),
                            &id,
                            if window.focused {
                                "button.primary"
                            } else {
                                "button.secondary"
                            },
                        )
                        .with_icon(&group.icon)
                        .parent(panel),
                    );
                    intents.insert(id, Intent::Focus(window.clone()));
                }
                scene.push(
                    Widget::button(
                        "windows-prev",
                        [24., 366., 56., 52.],
                        "",
                        "windows-prev",
                        "button.icon",
                    )
                    .with_icon("go-previous")
                    .enabled(self.window_page > 0)
                    .parent(panel),
                );
                scene.push(
                    Widget::text(
                        "windows-page",
                        [306., 374., 120., 36.],
                        &format!("{}/{}", self.window_page + 1, pages),
                        "text.secondary",
                    )
                    .parent(panel),
                );
                scene.push(
                    Widget::button(
                        "windows-next",
                        [640., 366., 56., 52.],
                        "",
                        "windows-next",
                        "button.icon",
                    )
                    .with_icon("go-next")
                    .enabled(self.window_page + 1 < pages)
                    .parent(panel),
                );
            } else {
                self.selected_group = None;
            }
        }
        let ids: BTreeSet<_> = scene.widgets.iter().map(|w| w.id.clone()).collect();
        self.interactions.retain(|id, _| ids.contains(id));
        self.widgets = scene
            .widgets
            .iter()
            .map(|w| (w.id.clone(), w.clone()))
            .collect();
        self.intents = intents;
        self.group_actions = group_actions;
        scene
    }
    fn launcher(&mut self, scene: &mut Scene, intents: &mut BTreeMap<String, Intent>) {
        use xr_spatial_kit::controls::{self, DISTANCE_M, ICON_BUTTON, MARGIN, TRACK};
        let group = "launcher-space";
        let mut launcher =
            Widget::horizon_panel(group, [960., 640.], [0.96, 0.64], 0., 8., DISTANCE_M);
        launcher.action_id = format!("{}launcher", xr_protocols::PANEL_WINDOW_CONTROLS);
        scene.push(launcher);
        scene.push(
            Widget::card("launcher-panel", [0., 0., 960., 640.], "panel.glass").parent(group),
        );
        if self.android_folder {
            controls::pill(
                scene,
                group,
                "android-back",
                [MARGIN, 24., 94., ICON_BUTTON],
                "返回",
                "android-back",
                false,
            );
            scene.push(
                Widget::text(
                    "android-title",
                    [156., 24., 360., ICON_BUTTON],
                    "跨端安卓",
                    "taskbar.heading",
                )
                .parent(group),
            );
            let state = if self.android.is_some() {
                "已连接"
            } else {
                "未连接"
            };
            scene.push(
                Widget::text(
                    "android-state",
                    [680., 24., 166., ICON_BUTTON],
                    state,
                    "text.secondary",
                )
                .parent(group),
            );
        } else {
            for (i, name) in CATEGORIES.iter().enumerate() {
                let id = format!("category-{i}");
                controls::pill(
                    scene,
                    group,
                    &id,
                    [MARGIN + i as f32 * 88., 24., 76., ICON_BUTTON],
                    name,
                    &id,
                    self.category == i,
                );
            }
            for i in 0..4 {
                let id = format!("workspace-{i}");
                controls::pill(
                    scene,
                    group,
                    &id,
                    [574. + i as f32 * 70., 24., ICON_BUTTON, ICON_BUTTON],
                    &(i + 1).to_string(),
                    &id,
                    self.active_workspace == i,
                );
                intents.insert(id, Intent::Workspace(i));
            }
        }
        controls::icon_button(
            scene,
            group,
            "launcher-close",
            [880., 24., ICON_BUTTON, ICON_BUTTON],
            "ukui-xr-close",
            "launcher-close",
            true,
        );
        let folder = App {
            id: "android-folder".into(),
            name: "跨端安卓".into(),
            icon: "folder-remote".into(),
            categories: Vec::new(),
            startup_wm_class: String::new(),
        };
        let mut filtered: Vec<_> = if self.android_folder {
            self.android.iter().flatten().collect()
        } else {
            self.apps
                .iter()
                .filter(|app| self.category == 0 || category(app) == self.category)
                .collect()
        };
        if self.category == 4 && !self.android_folder {
            filtered.insert(0, &folder);
        }
        let pages = filtered.len().div_ceil(15).max(1);
        self.page = self.page.min(pages - 1);
        for (slot, app) in filtered.iter().skip(15 * self.page).take(15).enumerate() {
            let id = if app.id == folder.id {
                folder.id.clone()
            } else {
                app_node("application", &app.id)
            };
            let x = 30. + (slot % 5) as f32 * 184.;
            let y = 96. + (slot / 5) as f32 * 158.;
            scene.push(Widget::button(&id, [x, y, 164., 140.], "", &id, "app.cell").parent(group));
            let tile = format!("slot-{slot}-background");
            scene.push(
                Widget::icon(
                    &tile,
                    [42., 4., controls::APP_ICON, controls::APP_ICON],
                    "xr-app-slot-symbolic",
                    "tile.surface",
                )
                .parent(&id),
            );
            scene.push(
                Widget::icon(
                    &format!("slot-{slot}-icon"),
                    [42., 4., controls::APP_ICON, controls::APP_ICON],
                    app_icon(
                        self.pinned
                            .iter()
                            .find(|pin| pin.id == app.id)
                            .unwrap_or(app),
                    ),
                    "app.art",
                )
                .parent(&id),
            );
            let label = app_label(&app.name);
            scene.push(
                Widget::text(
                    &format!("slot-{slot}-name"),
                    [0., 90., 164., 38.],
                    &label,
                    "label.center",
                )
                .parent(&id),
            );
            if app.id != folder.id {
                intents.insert(id, Intent::Launch(app.id.clone()));
            }
        }
        if filtered.is_empty() {
            scene.push(
                Widget::text(
                    "apps-empty",
                    [MARGIN, 270., 904., 48.],
                    if self.android_folder && self.android.is_none() {
                        "请在空间设置「灵犀跨端」连接远程安卓"
                    } else {
                        "此分类暂无应用"
                    },
                    "label.center",
                )
                .parent(group),
            );
        }
        // A sliding window of dots keeps very large XDG catalogs within the panel.
        let dots = pages.min(9);
        let first = self.page.saturating_sub(4).min(pages - dots);
        let left = 480. - (dots as f32 * 20.) / 2.;
        for (slot, page) in (first..first + dots).enumerate() {
            let active = page == self.page;
            scene.push(
                Widget::card(
                    &format!("page-dot-{slot}"),
                    [
                        left + slot as f32 * 20.,
                        583.,
                        if active { 16. } else { 8. },
                        8.,
                    ],
                    if active {
                        "button.primary"
                    } else {
                        "taskbar.workspace"
                    },
                )
                .parent(group),
            );
        }
        for (id, x, icon, enabled) in [
            ("page-prev", left - 76., "go-previous", self.page > 0),
            (
                "page-next",
                960. - left + 20.,
                "go-next",
                self.page + 1 < pages,
            ),
        ] {
            controls::icon_button(scene, group, id, [x, 559., TRACK, TRACK], icon, id, enabled);
        }
        if !self.status.is_empty() {
            scene.push(
                Widget::text(
                    "launcher-status",
                    [MARGIN, 561., 270., 52.],
                    &short(&self.status, 18),
                    "taskbar.label",
                )
                .parent(group),
            );
        }
    }

    pub fn component_command(&mut self, payload: &Value) -> bool {
        if payload["endpoint"] == "dock"
            && payload["panel"] == "window-picker"
            && payload["intent"] == "hide"
        {
            return self.selected_group.take().is_some();
        }
        if payload["endpoint"].as_str() != Some("dock")
            || !matches!(payload["panel"].as_str(), Some("launcher" | "android-apps"))
        {
            return false;
        }
        let visible = match payload["intent"].as_str() {
            Some("show") => true,
            Some("hide") => false,
            Some("toggle") => !self.menu_open,
            _ => return false,
        };
        let folder = payload["panel"] == "android-apps";
        let changed = visible != self.menu_open || (visible && folder != self.android_folder);
        if visible && self.android_folder != folder {
            self.page = 0;
        }
        if visible {
            self.android_folder = folder;
            if folder {
                self.category = 4;
            }
        }
        self.menu_open = visible;
        if visible {
            self.selected_group = None;
            self.pending_focus = None;
        }
        changed
    }
    pub fn input(&mut self, payload: &Value, cancel: bool) -> (bool, Option<Intent>) {
        let Some(id) = payload["target_node_id"].as_str() else {
            if cancel {
                self.cancel();
            }
            return (false, None);
        };
        let Some(widget) = self.widgets.get_mut(id) else {
            return (false, None);
        };
        if !matches!(widget.kind, Kind::Button | Kind::Slider) {
            return (false, None);
        }
        let phase = if cancel {
            Phase::Cancel
        } else {
            match payload["phase"].as_str().unwrap_or("") {
                "hover" => Phase::Hover,
                "press" => Phase::Press,
                "drag" => Phase::Drag,
                "release" => Phase::Release,
                _ => return (false, None),
            }
        };
        let event = PointerEvent {
            phase,
            interaction_id: payload["capture_id"]
                .as_str()
                .or_else(|| payload["interaction_id"].as_str())
                .unwrap_or("pointer")
                .into(),
            local: [
                payload["local_x"].as_f64().unwrap_or(-1.0) as f32,
                payload["local_y"].as_f64().unwrap_or(-1.0) as f32,
            ],
        };
        let state = self.interactions.entry(id.into()).or_default();
        if let Some(Action::Activated(_)) = state.apply(widget, &event) {
            self.status.clear();
            if let Some(index) = id
                .strip_prefix("category-")
                .and_then(|s| s.parse::<usize>().ok())
            {
                self.category = index;
                self.page = 0;
                return (true, None);
            }
            match id {
                "android-folder" | "android-back" => {
                    self.android_folder = id == "android-folder";
                    self.page = 0;
                    return (true, None);
                }
                "launcher" => {
                    self.android_folder = false;
                    self.menu_open = !self.menu_open;
                    self.selected_group = None;
                    self.pending_focus = None;
                    return (true, None);
                }
                "launcher-close" => {
                    self.menu_open = false;
                    return (true, None);
                }
                "page-prev" => {
                    self.page = self.page.saturating_sub(1);
                    return (true, None);
                }
                "page-next" => {
                    self.page += 1;
                    return (true, None);
                }
                "window-picker-close" => {
                    self.selected_group = None;
                    return (true, None);
                }
                "windows-prev" => {
                    self.window_page = self.window_page.saturating_sub(1);
                    return (true, None);
                }
                "windows-next" => {
                    self.window_page += 1;
                    return (true, None);
                }
                "tasks-prev" => {
                    self.task_page = self.task_page.saturating_sub(1);
                    return (true, None);
                }
                "tasks-next" => {
                    self.task_page += 1;
                    return (true, None);
                }
                _ => {
                    if let Some(key) = self.group_actions.get(id).cloned() {
                        let intent = self.activate_group(&key);
                        return (true, intent);
                    }
                    let intent = match self.intents.get(id).cloned() {
                        Some(Intent::Launch(app_id)) => self.launch_or_focus(app_id),
                        Some(Intent::Focus(window)) => self.choose_window(window),
                        Some(Intent::Workspace(workspace)) => {
                            self.pending_focus = None;
                            self.selected_group = None;
                            Some(Intent::Workspace(workspace))
                        }
                        other => other,
                    };
                    if matches!(intent, Some(Intent::Launch(_))) {
                        self.pending_focus = None;
                        self.menu_open = false;
                    }
                    return (true, intent);
                }
            }
        }
        (false, None)
    }
    pub fn cancel(&mut self) {
        for state in self.interactions.values_mut() {
            state.cancel();
        }
    }
    pub fn disconnected(&mut self) {
        self.cancel();
        self.state_revision = None;
        self.awaiting_snapshot = true;
        self.windows.clear();
        self.widgets.clear();
        self.intents.clear();
        self.group_actions.clear();
        self.selected_group = None;
        self.pending_focus = None;
        self.menu_open = false;
        self.status.clear();
    }
}
const CATEGORIES: [&str; 5] = ["全部", "空间", "办公", "工具", "跨端"];

fn category(app: &App) -> usize {
    let has = |name| app.categories.iter().any(|c| c == name);
    let id = app.id.to_ascii_lowercase();
    if has("X-XR-Synapse")
        || has("RemoteAccess")
        || id.contains("synapse")
        || id.starts_with("waydroid.")
    {
        4
    } else if has("X-XR")
        || id.starts_with("org.openkylin.xr")
        || id == "xr-settings.desktop"
        || id == "org.openkylin.zhiwei.desktop"
    {
        1
    } else if has("Office") {
        2
    } else {
        3
    }
}

fn app_label(name: &str) -> String {
    // Each full-width glyph occupies approximately two Latin columns.
    let columns = |ch: char| if ch.is_ascii() { 1 } else { 2 };
    if name.chars().count() <= 12 && name.chars().map(columns).sum::<usize>() <= 14 {
        return name.into();
    }
    let mut used = 0;
    let mut label: String = name
        .chars()
        .take(11)
        .take_while(|ch| {
            used += columns(*ch);
            used <= 12
        })
        .collect();
    label.truncate(label.trim_end().len());
    label.push('…');
    label
}
fn short(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.into()
    } else {
        text.chars().take(limit - 1).chain(['…']).collect()
    }
}
fn app_node(prefix: &str, id: &str) -> String {
    let hash = id.bytes().fold(0xcbf29ce484222325u64, |hash, b| {
        (hash ^ b as u64).wrapping_mul(0x100000001b3)
    });
    format!("{prefix}-{hash:016x}")
}

fn app_icon(app: &App) -> &str {
    if app.id == "org.openkylin.Zhiwei.desktop" {
        "xr-zhiwei-crystal-symbolic"
    } else if app.icon.is_empty() {
        "application-x-executable"
    } else {
        &app.icon
    }
}

fn app_button(scene: &mut Scene, id: &str, x: f32, icon: &str, focused: bool, running: bool) {
    scene.push(
        Widget::button(
            id,
            [x, 6.0, 56.0, 56.0],
            "",
            id,
            if focused {
                "dock.active-icon"
            } else {
                "dock.app-icon"
            },
        )
        .with_icon(icon),
    );
    if running {
        scene.push(Widget::card(
            &format!("{id}-running"),
            [x + 21., 64.0, 14., 4.],
            "taskbar.running",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn android_folder_is_separate_and_launches_the_selected_page_entry() {
        let mut dock = Model::new(vec![], vec![]);
        dock.android = Some(
            (0..22)
                .map(|index| App {
                    id: format!("xr-synapse-org.example.app{index}.desktop"),
                    name: format!("应用{index}"),
                    icon: format!("xr-android-{index:064x}"),
                    categories: vec![],
                    startup_wm_class: String::new(),
                })
                .collect(),
        );
        fn click(dock: &mut Model, id: &str) -> Option<Intent> {
            let mut result = None;
            for phase in ["press", "release"] {
                let (_, action) = dock.input(
                    &json!({"target_node_id":id,"phase":phase,
                    "capture_id":"ray","local_x":25,"local_y":25}),
                    false,
                );
                if action.is_some() {
                    result = action;
                }
            }
            result
        }
        dock.menu_open = true;
        dock.scene();
        assert!(
            !dock.widgets.contains_key("android-folder")
                && !dock
                    .intents
                    .values()
                    .any(|v| matches!(v,Intent::Launch(a) if a.starts_with("xr-synapse-")))
        );
        click(&mut dock, "category-4");
        dock.scene();
        assert!(dock.widgets.contains_key("android-folder"));
        click(&mut dock, "android-folder");
        dock.scene();
        assert!(dock.widgets.contains_key("android-back"));
        click(&mut dock, "page-next");
        dock.scene();
        let id = "xr-synapse-org.example.app15.desktop";
        assert!(
            matches!(click(&mut dock,&app_node("application",id)), Some(Intent::Launch(app)) if app==id)
        );
        assert!(!dock.menu_open);
    }

    #[test]
    fn paging_large_catalog_preserves_the_atomic_scene_and_filters_launches() {
        let apps = (0..48)
            .map(|i| App {
                id: format!("app-{i}.desktop"),
                name: format!("应用{i}"),
                icon: "application-x-executable".into(),
                categories: vec![if i % 3 == 0 { "Office" } else { "Utility" }.into()],
                startup_wm_class: String::new(),
            })
            .collect();
        let mut dock = Model::new(apps, vec![]);
        dock.menu_open = true;
        let scene = dock.scene();
        let (first, accepted) = scene.delta(&BTreeMap::new());
        assert!(first.len() <= 128);
        let click = |dock: &mut Model, id: &str| {
            for phase in ["press", "release"] {
                dock.input(&json!({"target_node_id":id,"phase":phase,"capture_id":"ray","local_x":25,"local_y":25}),false);
            }
        };
        click(&mut dock, "page-next");
        let (next, _) = dock.scene().delta(&accepted);
        assert!(next.len() <= 128);
        assert_eq!(dock.page, 1);
        assert!(
            dock.widgets
                .contains_key(&app_node("application", "app-15.desktop"))
        );
        click(&mut dock, "category-2");
        dock.scene();
        assert_eq!(dock.page, 0);
        assert!(
            !dock
                .widgets
                .contains_key(&app_node("application", "app-1.desktop"))
        );
        click(&mut dock, "page-next");
        dock.scene();
        assert!(
            dock.widgets
                .contains_key(&app_node("application", "app-45.desktop"))
        );
        assert!(!dock.widgets["page-next"].enabled);
    }
}
