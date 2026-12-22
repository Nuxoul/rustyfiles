//! Running Windows applications strip rendered in the top titlebar (left of the window controls).
//!
//! Works independently of the Dock by subscribing only to the shared WinEvent task-list watch
//! (`dock::task_feed::subscribe_tasks_only`) without triggering Dock-only side effects such as
//! notification toast repositioning or badge hooks. All window enumeration, friendly-name lookups,
//! icon loading and window/file actions run off the UI thread.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_win::dock::winops::{self, WinRef};
use rf_win::dock::{DockItem, IconSource, Launch, model};
use rf_win::tasklist::Task as WinTask;

use crate::dock::icons::{self, IconCache};
use crate::fluent_menu::{self, Item, Menu, MenuIcon};
use crate::t;
use crate::settings::{Settings, TitlebarAppsDrop, TitlebarAppsScope};
use crate::theme::{self, Palette};
use crate::workspace::Workspace;

/// Bitmap resolution requested for 16 px logical icons (crisp from 100% through 200% DPI).
const ICON_PX: u32 = 32;
/// Hover duration before dragging files over a running app brings that window to the front.
const RAISE_WAIT_MS: u64 = 500;

/// Width of each running-app icon button in logical px.
pub(crate) const BTN_W: f32 = 24.0;
/// Gap between adjacent icon buttons in logical px.
pub(crate) const BTN_GAP: f32 = 2.0;
/// Leading vertical divider (`1 px` bar + horizontal margins).
pub(crate) const DIVIDER_W: f32 = 11.0;
/// Width of the `>>` overflow button in logical px.
pub(crate) const OVERFLOW_W: f32 = 22.0;
/// Trailing margin before the window control buttons (`-`, `□`, `×`).
pub(crate) const TRAIL_PAD: f32 = 4.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub minimized: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningApp {
    pub key: String,
    pub name: String,
    pub launch: Option<Launch>,
    pub icon_chain: Vec<IconSource>,
    pub windows: Vec<RunningWindow>,
    pub active: bool,
}

/// Per-workspace drag-hover spring-raise state for the titlebar apps strip.
#[derive(Default)]
pub(crate) struct TitlebarAppsDragState {
    /// `(app_key, already_raised, timer_task)` for the currently hovered app icon during a file drag.
    pending: Option<(String, bool, Task<()>)>,
}

/// Shared global handle so every open `Workspace` window observes one task-list feed and icon cache.
struct SharedTitlebarApps(Entity<TitlebarAppsState>);
impl Global for SharedTitlebarApps {}

pub(crate) struct TitlebarAppsState {
    apps: Vec<RunningApp>,
    seen_order: Vec<String>,
    names: HashMap<String, String>,
    icons: IconCache,
    started: bool,
    refreshing: bool,
    dirty: bool,
}

impl TitlebarAppsState {
    fn new() -> Self {
        Self {
            apps: Vec::new(),
            seen_order: Vec::new(),
            names: HashMap::new(),
            icons: IconCache::default(),
            started: false,
            refreshing: false,
            dirty: false,
        }
    }

    fn ensure_started(&mut self, cx: &mut Context<Self>) {
        if !self.started {
            self.started = true;
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
            crate::dock::task_feed::subscribe_tasks_only(tx);
            cx.spawn(async move |this, cx| {
                while rx.next().await.is_some() {
                    // Coalesce burst window events (e.g. launching or closing an app).
                    while rx.try_recv().is_ok() {}
                    let keep = this.update(cx, |me, cx| {
                        if cx.try_global::<Settings>().is_some_and(|s| s.show_titlebar_apps) {
                            me.request_refresh(cx);
                        }
                    });
                    if keep.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
        self.request_refresh(cx);
    }

    fn request_refresh(&mut self, cx: &mut Context<Self>) {
        if !cx.try_global::<Settings>().is_some_and(|s| s.show_titlebar_apps) {
            return;
        }
        if self.refreshing {
            self.dirty = true;
            return;
        }
        self.refreshing = true;
        self.dirty = false;
        let known_names = self.names.clone();
        cx.spawn(async move |this, cx| {
            let mut known = known_names;
            loop {
                let known_snapshot = known.clone();
                let (apps, discovered_names) = cx
                    .background_executor()
                    .spawn(async move { collect_running_apps(&known_snapshot) })
                    .await;
                for (k, v) in &discovered_names {
                    known.insert(k.clone(), v.clone());
                }
                let again = this.update(cx, |me, cx| {
                    for (k, v) in discovered_names {
                        me.names.insert(k, v);
                    }
                    me.apply(apps, cx);
                    let run_again = me.dirty && cx.try_global::<Settings>().is_some_and(|s| s.show_titlebar_apps);
                    me.dirty = false;
                    me.refreshing = run_again;
                    run_again
                });
                if !matches!(again, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply(&mut self, apps: Vec<RunningApp>, cx: &mut Context<Self>) {
        let ordered = stabilize_order(&mut self.seen_order, apps);
        if ordered == self.apps {
            return;
        }
        let active_keys: HashSet<&str> = ordered.iter().map(|a| a.key.as_str()).collect();
        self.icons.retain(|k| active_keys.contains(k));
        self.apps = ordered;
        self.ensure_icons(cx);
        cx.notify();
    }

    fn ensure_icons(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        for app in &self.apps {
            if !self.icons.start_loading(&app.key, now) {
                continue;
            }
            let key = app.key.clone();
            let chain = app.icon_chain.clone();
            cx.spawn(async move |this, cx| {
                let bgra = cx
                    .background_executor()
                    .spawn(async move { icons::load_bgra(&chain, ICON_PX) })
                    .await;
                let _ = this.update(cx, |me, cx| {
                    let image = bgra.and_then(icons::to_image);
                    let got = image.is_some();
                    let retry = me.icons.finish(&key, image, Instant::now());
                    if got {
                        cx.notify();
                    }
                    if retry {
                        cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(icons::RETRY_AFTER).await;
                            let _ = this.update(cx, |me, cx| me.ensure_icons(cx));
                        })
                        .detach();
                    }
                });
            })
            .detach();
        }
    }
}

/// Ensures the global `TitlebarAppsState` entity exists and returns it.
fn shared_entity(cx: &mut App) -> Entity<TitlebarAppsState> {
    if let Some(g) = cx.try_global::<SharedTitlebarApps>() {
        return g.0.clone();
    }
    let entity = cx.new(|_| TitlebarAppsState::new());
    cx.set_global(SharedTitlebarApps(entity.clone()));
    entity
}

/// Starts watching running applications when `show_titlebar_apps` is enabled in Settings.
/// Safe to call repeatedly (e.g. on startup and when toggling the setting at runtime).
pub(crate) fn sync_enabled(cx: &mut App) {
    if !cx.try_global::<Settings>().is_some_and(|s| s.show_titlebar_apps) {
        return;
    }
    let entity = shared_entity(cx);
    entity.update(cx, |me, cx| me.ensure_started(cx));
}

/// Subscribes a `Workspace` to changes in the shared titlebar running-apps list and starts the feed if enabled.
pub(crate) fn observe_in_workspace(cx: &mut Context<Workspace>) -> Subscription {
    let entity = shared_entity(cx);
    if cx.try_global::<Settings>().is_some_and(|s| s.show_titlebar_apps) {
        entity.update(cx, |me, cx| me.ensure_started(cx));
    }
    cx.observe(&entity, |_, _, cx| cx.notify())
}

/// Background worker: enumerates running taskbar windows, filters out RustyFiles/DirectLook,
/// merges them through the shared dock identity/icon pipeline and resolves cached friendly names.
fn collect_running_apps(known_names: &HashMap<String, String>) -> (Vec<RunningApp>, Vec<(String, String)>) {
    let own_pid = std::process::id();
    let raw_groups = crate::dock::task_feed::running_groups(true);
    let mut win_meta: HashMap<isize, RunningWindow> = HashMap::new();
    let mut filtered = Vec::with_capacity(raw_groups.len());
    for (key, tasks) in raw_groups {
        if is_self_app(&key, &tasks, own_pid) {
            continue;
        }
        for t in &tasks {
            win_meta.insert(
                t.hwnd,
                RunningWindow {
                    hwnd: t.hwnd,
                    pid: t.pid,
                    title: t.title.clone(),
                    minimized: t.minimized,
                },
            );
        }
        filtered.push((key, tasks));
    }
    let foreground = rf_win::dock::foreground_root();
    let merged = model::merge(&[], filtered, foreground);
    let mut apps = Vec::new();
    let mut discovered_names = Vec::new();
    for item in merged {
        let DockItem::App(app) = item else { continue };
        if app.windows.is_empty() {
            continue;
        }
        let icon_chain = app.icon_chain();
        let name = if let Some(cached) = known_names.get(&app.key) {
            cached.clone()
        } else {
            let resolved = rf_win::dock::launch::friendly_name(&app.icon)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| app.name.clone());
            discovered_names.push((app.key.clone(), resolved.clone()));
            resolved
        };
        let windows = app
            .windows
            .into_iter()
            .map(|hwnd| {
                win_meta.remove(&hwnd).unwrap_or(RunningWindow {
                    hwnd,
                    pid: 0,
                    title: String::new(),
                    minimized: false,
                })
            })
            .collect();
        apps.push(RunningApp {
            key: app.key,
            name,
            launch: app.launch,
            icon_chain,
            windows,
            active: app.active,
        });
    }
    (apps, discovered_names)
}

/// Whether the running-apps strip should be rendered in the current titlebar.
pub fn should_show(show: bool, scope: TitlebarAppsScope, opus_layout: bool, is_picker: bool) -> bool {
    if !show || is_picker {
        return false;
    }
    match scope {
        TitlebarAppsScope::Both => true,
        TitlebarAppsScope::ContentTabsOnly => opus_layout,
        TitlebarAppsScope::TitlebarTabsOnly => !opus_layout,
    }
}

/// Returns true when a running group belongs to RustyFiles itself (or its DirectLook companion).
pub fn is_self_app(key: &str, tasks: &[WinTask], own_pid: u32) -> bool {
    if tasks.is_empty() {
        return true;
    }
    if key_is_self(key) {
        return true;
    }
    tasks.iter().all(|t| {
        t.pid == own_pid
            || t.exe
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("rustyfiles.exe") || n.eq_ignore_ascii_case("directlook.exe"))
    })
}

fn key_is_self(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    let is_path = k.contains('\\') || k.contains('/');
    if !is_path {
        return k == "velopack.rustyfiles"
            || k.ends_with(".rustyfiles")
            || k.contains("rustyfiles_")
            || k == "directlook"
            || k.ends_with(".directlook")
            || k.contains("directlook_");
    }
    Path::new(&k)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "rustyfiles.exe" || n == "directlook.exe")
}

/// Keeps apps in order of first appearance so clicking or Alt+Tabbing does not reshuffle icons.
pub fn stabilize_order(seen: &mut Vec<String>, mut apps: Vec<RunningApp>) -> Vec<RunningApp> {
    seen.retain(|k| apps.iter().any(|a| a.key == *k));
    for app in &apps {
        if !seen.contains(&app.key) {
            seen.push(app.key.clone());
        }
    }
    apps.sort_by_key(|a| seen.iter().position(|s| s == &a.key).unwrap_or(usize::MAX));
    apps
}

/// Maximum horizontal width allocated to the running-apps strip inside a titlebar of width `bar_w`.
pub fn max_strip_width(bar_w: f32, opus_layout: bool) -> f32 {
    if opus_layout {
        // Leave room for the menu button, folder icon/title and a draggable empty stretch.
        (bar_w - 220.0).min(bar_w * 0.65).max(0.0)
    } else {
        // Default titlebar-tab layout: keep generous room for tabs while still showing running apps.
        (bar_w - 344.0).min(bar_w * 0.36).max(0.0)
    }
}

/// Width required to render `shown` icon buttons plus an optional `>>` overflow button.
pub fn strip_width(shown: usize, has_overflow: bool) -> f32 {
    if shown == 0 && !has_overflow {
        return 0.0;
    }
    let mut w = DIVIDER_W + TRAIL_PAD;
    if shown > 0 {
        w += shown as f32 * BTN_W + (shown - 1) as f32 * BTN_GAP;
    }
    if has_overflow {
        if shown > 0 {
            w += BTN_GAP;
        }
        w += OVERFLOW_W;
    }
    w
}

/// Computes `(visible_count, has_overflow)` that strictly fits within `avail_w`.
pub fn visible_slots(avail_w: f32, total_apps: usize) -> (usize, bool) {
    if total_apps == 0 || avail_w < strip_width(0, true) {
        return (0, false);
    }
    if strip_width(total_apps, false) <= avail_w {
        return (total_apps, false);
    }
    let mut shown = 0usize;
    while shown + 1 < total_apps && strip_width(shown + 1, true) <= avail_w {
        shown += 1;
    }
    (shown, true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropAction {
    OpenFiles,
    ActivateOnly,
}

/// Resolves what releasing dragged files onto a running-app icon does for the chosen setting.
pub fn resolve_drop_action(mode: TitlebarAppsDrop, shift_held: bool) -> DropAction {
    match mode {
        TitlebarAppsDrop::RaiseAndOpen | TitlebarAppsDrop::DropOpenOnly => DropAction::OpenFiles,
        TitlebarAppsDrop::HoverRaiseOnly => {
            if shift_held {
                DropAction::OpenFiles
            } else {
                DropAction::ActivateOnly
            }
        }
    }
}

fn is_shift_held() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
    // SAFETY: reads instantaneous keyboard shift state during an OLE drop.
    unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) < 0 }
}

/// Tooltip label for a running-app button in the titlebar.
pub fn app_tooltip(app: &RunningApp) -> String {
    match app.windows.as_slice() {
        [] => app.name.clone(),
        [only] => {
            let title = only.title.trim();
            if title.is_empty() || title.eq_ignore_ascii_case(app.name.trim()) {
                app.name.clone()
            } else {
                let short = truncate_chars(title, 56);
                format!("{} · {short}", app.name)
            }
        }
        many => format!("{} ({})", app.name, many.len()),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{head}…") } else { head }
}

/// Single-character fallback drawn while an app's icon is still loading or unavailable.
pub fn monogram(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

fn activate_window_async(hwnd: isize) {
    std::thread::spawn(move || rf_win::dock::launch::activate(hwnd));
}

/// Activates an external window from a `fluent_menu` item: suppresses the menu's delayed
/// main-window reactivation and defers the switch by one tick until popup teardown finishes.
fn activate_from_menu(hwnd: isize, cx: &mut App) {
    fluent_menu::keep_external_focus();
    cx.defer(move |_| activate_window_async(hwnd));
}

fn minimize_window_async(hwnd: isize) {
    std::thread::spawn(move || rf_win::dock::launch::minimize(hwnd));
}

fn close_windows_async(wins: Vec<WinRef>) {
    if wins.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for w in wins {
            winops::close_window(w);
        }
    });
}

fn start_new_instance_async(name: String, launch: Option<Launch>, first_hwnd: Option<isize>) {
    std::thread::spawn(move || {
        let launch = launch.or_else(|| {
            let exe = first_hwnd.and_then(rf_win::dock::launch::program_of_window)?;
            Some(Launch::Exe { path: exe, args: String::new() })
        });
        let Some(launch) = launch else { return };
        if let Err(e) = rf_win::dock::launch::start(&launch) {
            log::warn!("titlebar_apps: {name} could not launch a new instance: {e:#}");
        }
    });
}

fn open_files_with_app_async(name: String, launch: Option<Launch>, first_hwnd: Option<isize>, files: Vec<PathBuf>) {
    if files.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let launch = launch.or_else(|| {
            let exe = first_hwnd.and_then(rf_win::dock::launch::program_of_window)?;
            Some(Launch::Exe { path: exe, args: String::new() })
        });
        let Some(launch) = launch else { return };
        if let Err(e) = rf_win::dock::launch::open_files(&launch, &files) {
            log::warn!("titlebar_apps: {name} could not open dropped files: {e:#}");
        }
    });
}

fn menu_icon_for(icon: &Option<Arc<RenderImage>>) -> MenuIcon {
    icon.clone().map(MenuIcon::Image).unwrap_or(MenuIcon::Lucide(L::AppWindow))
}

fn window_display_title(w: &RunningWindow, fallback_app: &str) -> String {
    let live = winops::window_title(w.hwnd);
    let raw = if !live.trim().is_empty() {
        live
    } else if !w.title.trim().is_empty() {
        w.title.clone()
    } else {
        fallback_app.to_string()
    };
    truncate_chars(raw.trim(), 52)
}

fn window_picker_items(app: &RunningApp, icon: &Option<Arc<RenderImage>>, include_new: bool) -> Vec<Item> {
    let mut items = Vec::new();
    let row_icon = menu_icon_for(icon);
    for w in &app.windows {
        let hwnd = w.hwnd;
        let win_ref = WinRef { hwnd: w.hwnd, pid: w.pid };
        let label = window_display_title(w, &app.name);
        let mut row = Item::action(label, row_icon.clone(), move |_, cx| activate_from_menu(hwnd, cx))
            .side(L::X, t!("Pencereyi kapat"), false, move |_, _| close_windows_async(vec![win_ref]));
        if w.minimized {
            row = row.hint(t!("Simge durumunda"));
        }
        items.push(row);
    }
    if include_new || app.windows.len() > 1 {
        items.push(Item::Separator);
    }
    if include_new && (app.launch.is_some() || !app.windows.is_empty()) {
        let name = app.name.clone();
        let launch = app.launch.clone();
        let first_hwnd = app.windows.first().map(|w| w.hwnd);
        items.push(Item::action(t!("Yeni pencere"), MenuIcon::Lucide(L::Plus), move |_, _| {
            fluent_menu::keep_external_focus();
            start_new_instance_async(name.clone(), launch.clone(), first_hwnd);
        }));
    }
    if app.windows.len() > 1 {
        let refs: Vec<WinRef> = app.windows.iter().map(|w| WinRef { hwnd: w.hwnd, pid: w.pid }).collect();
        let label = format!("{} ({})", t!("Tüm pencereleri kapat"), refs.len());
        items.push(Item::action(label, MenuIcon::Lucide(L::X), move |_, _| close_windows_async(refs.clone())));
    }
    items
}

fn open_window_picker(app: &RunningApp, icon: &Option<Arc<RenderImage>>, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let items = window_picker_items(app, icon, true);
    fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
}

fn open_app_context_menu(app: &RunningApp, icon: &Option<Arc<RenderImage>>, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let mut items = Vec::new();
    if app.windows.len() == 1 {
        let w = &app.windows[0];
        let hwnd = w.hwnd;
        items.push(Item::action(t!("Öne getir"), MenuIcon::Lucide(L::SquareArrowOutUpRight), move |_, cx| {
            activate_from_menu(hwnd, cx);
        }));
        if !w.minimized {
            items.push(Item::action(t!("Simge durumuna küçült"), MenuIcon::Lucide(L::Minus), move |_, _| {
                minimize_window_async(hwnd);
            }));
        }
    } else {
        let row_icon = menu_icon_for(icon);
        for w in &app.windows {
            let hwnd = w.hwnd;
            let win_ref = WinRef { hwnd: w.hwnd, pid: w.pid };
            let label = window_display_title(w, &app.name);
            let mut row = Item::action(label, row_icon.clone(), move |_, cx| activate_from_menu(hwnd, cx))
                .side(L::X, t!("Pencereyi kapat"), false, move |_, _| close_windows_async(vec![win_ref]));
            if w.minimized {
                row = row.hint(t!("Simge durumunda"));
            }
            items.push(row);
        }
    }

    items.push(Item::Separator);

    if app.launch.is_some() || !app.windows.is_empty() {
        let name = app.name.clone();
        let launch = app.launch.clone();
        let first_hwnd = app.windows.first().map(|w| w.hwnd);
        items.push(Item::action(t!("Yeni pencere"), MenuIcon::Lucide(L::Plus), move |_, _| {
            fluent_menu::keep_external_focus();
            start_new_instance_async(name.clone(), launch.clone(), first_hwnd);
        }));
    }

    let refs: Vec<WinRef> = app.windows.iter().map(|w| WinRef { hwnd: w.hwnd, pid: w.pid }).collect();
    if refs.len() == 1 {
        items.push(Item::action(t!("Pencereyi kapat"), MenuIcon::Lucide(L::X), move |_, _| {
            close_windows_async(refs.clone());
        }));
    } else if refs.len() > 1 {
        let label = format!("{} ({})", t!("Tüm pencereleri kapat"), refs.len());
        items.push(Item::action(label, MenuIcon::Lucide(L::X), move |_, _| {
            close_windows_async(refs.clone());
        }));
    }

    items.push(Item::Separator);
    items.push(Item::action(
        t!("Başlık çubuğundaki uygulamaları gizle"),
        MenuIcon::Lucide(L::EyeOff),
        |_, cx| crate::settings::update(cx, |s| s.show_titlebar_apps = false),
    ));

    fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
}

fn open_overflow_menu(apps: &[(RunningApp, Option<Arc<RenderImage>>)], pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let mut items = Vec::with_capacity(apps.len() + 2);
    for (app, icon) in apps {
        let row_icon = menu_icon_for(icon);
        if app.windows.len() <= 1 {
            if let Some(w) = app.windows.first() {
                let hwnd = w.hwnd;
                let win_ref = WinRef { hwnd: w.hwnd, pid: w.pid };
                let label = app_tooltip(app);
                let mut row = Item::action(label, row_icon, move |_, cx| activate_from_menu(hwnd, cx))
                    .side(L::X, t!("Pencereyi kapat"), false, move |_, _| close_windows_async(vec![win_ref]));
                if w.minimized {
                    row = row.hint(t!("Simge durumunda"));
                }
                items.push(row);
            }
        } else {
            let sub = window_picker_items(app, icon, true);
            let first_hwnd = app.windows[0].hwnd;
            let label = format!("{} ({})", app.name, app.windows.len());
            items.push(Item::sub_click(label, row_icon, sub, move |_, cx| activate_from_menu(first_hwnd, cx)));
        }
    }
    if !items.is_empty() {
        items.push(Item::Separator);
        items.push(Item::action(
            t!("Başlık çubuğundaki uygulamaları gizle"),
            MenuIcon::Lucide(L::EyeOff),
            |_, cx| crate::settings::update(cx, |s| s.show_titlebar_apps = false),
        ));
        fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
    }
}

/// Renders the running-applications strip for the titlebar if enabled and space permits.
/// Returns `(allocated_width, element)` so the caller can reserve exact room in titlebar-tab mode.
pub(crate) fn render_strip(
    bar_w: f32,
    bar_h: Pixels,
    opus_layout: bool,
    is_picker: bool,
    popups_open: bool,
    p: &Palette,
    cx: &mut Context<Workspace>,
) -> Option<(f32, AnyElement)> {
    let (show, scope) = {
        let s = cx.global::<Settings>();
        (s.show_titlebar_apps, s.titlebar_apps_scope)
    };
    if !should_show(show, scope, opus_layout, is_picker) {
        return None;
    }

    let Some(shared) = cx.try_global::<SharedTitlebarApps>().map(|g| g.0.clone()) else {
        cx.defer(|cx| sync_enabled(cx));
        return None;
    };

    let (started, entries): (bool, Vec<(RunningApp, Option<Arc<RenderImage>>)>) = {
        let state = shared.read(cx);
        let list = state
            .apps
            .iter()
            .map(|app| (app.clone(), state.icons.get(&app.key)))
            .collect();
        (state.started, list)
    };
    if !started {
        cx.defer(|cx| sync_enabled(cx));
    }

    let avail_w = max_strip_width(bar_w, opus_layout);
    let (shown, has_overflow) = visible_slots(avail_w, entries.len());
    if shown == 0 && !has_overflow {
        return None;
    }

    let width = strip_width(shown, has_overflow);
    let hover_bg = p.hover;
    let drop_bg = p.selection;
    let drop_border = p.accent;
    let multi_dot = p.accent.opacity(0.8);
    let open_dot = p.text_secondary.opacity(0.55);
    let text_sec = p.text_secondary;
    let badge_bg = p.hover;

    let mut row = h_flex()
        .id("titlebar-apps")
        .h_full()
        .flex_shrink_0()
        .items_center()
        .gap(px(BTN_GAP))
        .pr(px(TRAIL_PAD))
        // Keep TitleBar's WindowControlArea::Drag (HTCAPTION) from swallowing clicks or file drops.
        .occlude()
        .child(
            div()
                .flex_shrink_0()
                .ml(px(4.))
                .mr(px(4.))
                .w(px(1.))
                .h(px(14.))
                .bg(p.divider),
        );

    for (idx, (app, icon)) in entries.iter().take(shown).enumerate() {
        let multi = app.windows.len() > 1;
        let all_minimized = !app.windows.is_empty() && app.windows.iter().all(|w| w.minimized);
        let tip = app_tooltip(app);
        let app_for_click = app.clone();
        let icon_for_click = icon.clone();
        let app_for_mid = app.clone();
        let app_for_ctx = app.clone();
        let icon_for_ctx = icon.clone();
        let app_key_drag = app.key.clone();
        let hwnd_for_drag = app.windows.first().map(|w| w.hwnd).unwrap_or(0);
        let app_for_drop = app.clone();

        let picture: AnyElement = match icon {
            Some(img_ref) => img(img_ref.clone())
                .size(px(16.))
                .when(all_minimized, |d| d.opacity(0.7))
                .into_any_element(),
            None => div()
                .size(px(16.))
                .rounded(px(3.))
                .bg(badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(text_sec)
                .child(monogram(&app.name))
                .into_any_element(),
        };

        let indicator: Option<AnyElement> = if multi {
            Some(
                div()
                    .absolute()
                    .bottom(px(1.))
                    .left(px(7.))
                    .w(px(10.))
                    .h(px(2.))
                    .rounded_full()
                    .bg(multi_dot)
                    .into_any_element(),
            )
        } else if !all_minimized {
            Some(
                div()
                    .absolute()
                    .bottom(px(1.))
                    .left(px(10.))
                    .w(px(4.))
                    .h(px(2.))
                    .rounded_full()
                    .bg(open_dot)
                    .into_any_element(),
            )
        } else {
            None
        };

        let btn = div()
            .id(("tb-app", idx))
            .role(Role::Button)
            .aria_label(app.name.clone())
            .relative()
            .size(px(BTN_W))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .occlude()
            .hover(move |s| s.bg(hover_bg))
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(drop_bg).border_1().border_color(drop_border))
            .when(!popups_open, |d| {
                d.tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
            })
            .child(picture)
            .children(indicator)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |_this, ev: &ClickEvent, window, cx| {
                if app_for_click.windows.len() <= 1 {
                    if let Some(w) = app_for_click.windows.first() {
                        activate_window_async(w.hwnd);
                    }
                } else {
                    let pos = point(ev.position().x, bar_h);
                    open_window_picker(&app_for_click, &icon_for_click, pos, window, cx);
                }
            }))
            .on_mouse_up(MouseButton::Middle, move |_, _, cx| {
                cx.stop_propagation();
                start_new_instance_async(
                    app_for_mid.name.clone(),
                    app_for_mid.launch.clone(),
                    app_for_mid.windows.first().map(|w| w.hwnd),
                );
            })
            .on_mouse_up(MouseButton::Right, move |ev: &MouseUpEvent, window, cx| {
                cx.stop_propagation();
                open_app_context_menu(&app_for_ctx, &icon_for_ctx, ev.position, window, cx);
            })
            .on_drag_move::<ExternalPaths>(cx.listener(move |this, ev: &DragMoveEvent<ExternalPaths>, _, cx| {
                let over = ev.bounds.contains(&ev.event.position);
                on_drag_over_app(this, &app_key_drag, hwnd_for_drag, over, cx);
            }))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                on_drop_on_app(this, &app_for_drop, paths.paths().to_vec(), cx);
            }));

        row = row.child(btn);
    }

    if has_overflow {
        let hidden: Vec<(RunningApp, Option<Arc<RenderImage>>)> = entries.into_iter().skip(shown).collect();
        let overflow_tip = format!("{} ({})", t!("Diğer çalışan uygulamalar"), hidden.len());
        let overflow_btn = h_flex()
            .id("tb-app-overflow")
            .role(Role::Button)
            .aria_label(overflow_tip.clone())
            .w(px(OVERFLOW_W))
            .h(px(BTN_W))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .text_color(text_sec)
            .occlude()
            .hover(move |s| s.bg(hover_bg))
            .when(!popups_open, |d| {
                d.tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(overflow_tip.clone()).build(w, cx))
            })
            .child(Icon::new(L::ChevronRight).size(px(13.)).text_color(text_sec))
            .child(div().ml(px(-8.)).child(Icon::new(L::ChevronRight).size(px(13.)).text_color(text_sec)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_click(move |ev: &ClickEvent, window, cx| {
                let pos = point(ev.position().x, bar_h);
                open_overflow_menu(&hidden, pos, window, cx);
            });
        row = row.child(overflow_btn);
    }

    Some((width, row.into_any_element()))
}

fn on_drag_over_app(ws: &mut Workspace, app_key: &str, hwnd: isize, over: bool, cx: &mut Context<Workspace>) {
    if !over {
        if ws.titlebar_apps_drag.pending.as_ref().is_some_and(|(k, _, _)| k == app_key) {
            ws.titlebar_apps_drag.pending = None;
        }
        return;
    }

    // Signal to the OLE drag source that dropping onto a running app is accepted.
    gpui_platform_windows::dnd_hint::set(gpui_platform_windows::dnd_hint::COPY);

    let mode = cx.global::<Settings>().titlebar_apps_drop;
    if mode == TitlebarAppsDrop::DropOpenOnly || hwnd == 0 {
        ws.titlebar_apps_drag.pending = None;
        return;
    }

    if ws.titlebar_apps_drag.pending.as_ref().is_some_and(|(k, _, _)| k == app_key) {
        return;
    }

    let key = app_key.to_string();
    let key_check = key.clone();
    let task = cx.spawn(async move |this, cx| {
        cx.background_executor().timer(Duration::from_millis(RAISE_WAIT_MS)).await;
        let _ = this.update(cx, |me, cx| {
            let Some((k, raised, _)) = me.titlebar_apps_drag.pending.as_mut() else {
                return;
            };
            if k != &key_check || *raised || !cx.has_active_drag() {
                return;
            }
            *raised = true;
            activate_window_async(hwnd);
        });
    });
    ws.titlebar_apps_drag.pending = Some((key, false, task));
}

fn on_drop_on_app(ws: &mut Workspace, app: &RunningApp, files: Vec<PathBuf>, cx: &mut Context<Workspace>) {
    ws.titlebar_apps_drag.pending = None;
    if files.is_empty() {
        return;
    }
    let mode = cx.global::<Settings>().titlebar_apps_drop;
    let first_hwnd = app.windows.first().map(|w| w.hwnd);
    match resolve_drop_action(mode, is_shift_held()) {
        DropAction::OpenFiles => {
            open_files_with_app_async(app.name.clone(), app.launch.clone(), first_hwnd, files);
        }
        DropAction::ActivateOnly => {
            if let Some(hwnd) = first_hwnd {
                activate_window_async(hwnd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rf_win::tasklist::Task as WinTask;

    use super::{
        DropAction, RunningApp, RunningWindow, app_tooltip, is_self_app, monogram, resolve_drop_action, should_show, stabilize_order, strip_width, visible_slots,
    };
    use crate::settings::{Settings, TitlebarAppsDrop, TitlebarAppsScope};

    fn fake_task(hwnd: isize, pid: u32, exe: Option<&str>) -> WinTask {
        WinTask {
            hwnd,
            title: format!("Window {hwnd}"),
            pid,
            exe: exe.map(PathBuf::from),
            app_id: None,
            minimized: false,
            relaunch: None,
        }
    }

    fn fake_app(key: &str, name: &str, windows: Vec<RunningWindow>) -> RunningApp {
        RunningApp {
            key: key.to_string(),
            name: name.to_string(),
            launch: None,
            icon_chain: Vec::new(),
            windows,
            active: false,
        }
    }

    #[test]
    fn scope_controls_visibility_and_hides_in_picker() {
        assert!(should_show(true, TitlebarAppsScope::Both, true, false));
        assert!(should_show(true, TitlebarAppsScope::Both, false, false));
        assert!(should_show(true, TitlebarAppsScope::ContentTabsOnly, true, false));
        assert!(!should_show(true, TitlebarAppsScope::ContentTabsOnly, false, false));
        assert!(!should_show(true, TitlebarAppsScope::TitlebarTabsOnly, true, false));
        assert!(should_show(true, TitlebarAppsScope::TitlebarTabsOnly, false, false));
        assert!(!should_show(false, TitlebarAppsScope::Both, true, false));
        assert!(!should_show(true, TitlebarAppsScope::Both, true, true));
    }

    #[test]
    fn filters_out_rustyfiles_and_directlook_without_catching_unrelated_tools() {
        assert!(is_self_app("velopack.rustyfiles", &[fake_task(1, 200, Some(r"C:\app\rustyfiles.exe"))], 100));
        assert!(is_self_app(r"c:\program files\rustyfiles\rustyfiles.exe", &[fake_task(1, 200, Some(r"C:\Program Files\rustyfiles\rustyfiles.exe"))], 100));
        assert!(is_self_app(r"c:\app\directlook.exe", &[fake_task(2, 300, Some(r"C:\app\DirectLook.exe"))], 100));
        assert!(is_self_app("custom.app", &[fake_task(3, 100, Some(r"C:\other\tool.exe"))], 100));
        // An unrelated binary stored inside a folder whose path happens to contain "rustyfiles" must stay visible.
        assert!(!is_self_app(r"d:\code\rustyfiles\tools\viewer.exe", &[fake_task(4, 400, Some(r"D:\Code\rustyfiles\tools\viewer.exe"))], 100));
        assert!(!is_self_app(r"c:\program files\google\chrome\chrome.exe", &[fake_task(5, 500, Some(r"C:\Program Files\Google\Chrome\chrome.exe"))], 100));
    }

    #[test]
    fn stabilize_order_preserves_first_seen_order_across_z_order_changes() {
        let mut seen = Vec::new();
        let initial = vec![
            fake_app("a", "A", Vec::new()),
            fake_app("b", "B", Vec::new()),
            fake_app("c", "C", Vec::new()),
        ];
        let r1 = stabilize_order(&mut seen, initial);
        assert_eq!(r1.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);

        // Z-order flips to [c, a, d] ("b" closed, "d" opened): a and c keep their slots, d joins at end.
        let next = vec![
            fake_app("c", "C", Vec::new()),
            fake_app("d", "D", Vec::new()),
            fake_app("a", "A", Vec::new()),
        ];
        let r2 = stabilize_order(&mut seen, next);
        assert_eq!(r2.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["a", "c", "d"]);
    }

    #[test]
    fn visible_slots_never_exceed_available_width() {
        assert_eq!(visible_slots(500.0, 0), (0, false));
        assert_eq!(visible_slots(10.0, 5), (0, false));
        assert_eq!(visible_slots(200.0, 3), (3, false));

        for avail in [37.0, 50.0, 63.0, 90.0, 140.0, 260.0, 480.0] {
            for total in 1..=20 {
                let (shown, overflow) = visible_slots(avail, total);
                assert!(shown <= total);
                if shown > 0 || overflow {
                    assert!(
                        strip_width(shown, overflow) <= avail + 0.001,
                        "avail={avail}, total={total}, shown={shown}, overflow={overflow}, w={}",
                        strip_width(shown, overflow)
                    );
                    assert_eq!(overflow, shown < total);
                }
            }
        }
    }

    #[test]
    fn drop_action_matches_setting_and_shift_override() {
        assert_eq!(resolve_drop_action(TitlebarAppsDrop::RaiseAndOpen, false), DropAction::OpenFiles);
        assert_eq!(resolve_drop_action(TitlebarAppsDrop::RaiseAndOpen, true), DropAction::OpenFiles);
        assert_eq!(resolve_drop_action(TitlebarAppsDrop::HoverRaiseOnly, false), DropAction::ActivateOnly);
        assert_eq!(resolve_drop_action(TitlebarAppsDrop::HoverRaiseOnly, true), DropAction::OpenFiles);
        assert_eq!(resolve_drop_action(TitlebarAppsDrop::DropOpenOnly, false), DropAction::OpenFiles);
        assert_eq!(resolve_drop_action(TitlebarAppsDrop::DropOpenOnly, true), DropAction::OpenFiles);
    }

    #[test]
    fn tooltip_and_monogram_handle_single_multi_and_empty_titles() {
        let single = fake_app(
            "code",
            "VS Code",
            vec![RunningWindow { hwnd: 1, pid: 1, title: "titlebar_apps.rs".into(), minimized: false }],
        );
        assert_eq!(app_tooltip(&single), "VS Code · titlebar_apps.rs");

        let same_title = fake_app(
            "qq",
            "QQ",
            vec![RunningWindow { hwnd: 2, pid: 2, title: "QQ".into(), minimized: false }],
        );
        assert_eq!(app_tooltip(&same_title), "QQ");

        let multi = fake_app(
            "chrome",
            "Chrome",
            vec![
                RunningWindow { hwnd: 3, pid: 3, title: "Tab 1".into(), minimized: false },
                RunningWindow { hwnd: 4, pid: 3, title: "Tab 2".into(), minimized: true },
            ],
        );
        assert_eq!(app_tooltip(&multi), "Chrome (2)");
        assert_eq!(monogram("notepad"), "N");
        assert_eq!(monogram("微信"), "微");
        assert_eq!(monogram("   "), "?");
    }

    #[test]
    fn settings_defaults_and_json_roundtrip() {
        let def = Settings::default();
        assert!(def.show_titlebar_apps);
        assert_eq!(def.titlebar_apps_scope, TitlebarAppsScope::Both);
        assert_eq!(def.titlebar_apps_drop, TitlebarAppsDrop::RaiseAndOpen);

        for scope in [TitlebarAppsScope::Both, TitlebarAppsScope::ContentTabsOnly, TitlebarAppsScope::TitlebarTabsOnly] {
            for drop in [TitlebarAppsDrop::RaiseAndOpen, TitlebarAppsDrop::HoverRaiseOnly, TitlebarAppsDrop::DropOpenOnly] {
                let mut s = Settings::default();
                s.show_titlebar_apps = false;
                s.titlebar_apps_scope = scope;
                s.titlebar_apps_drop = drop;
                let json = serde_json::to_string(&s).unwrap();
                let back: Settings = serde_json::from_str(&json).unwrap();
                assert!(!back.show_titlebar_apps);
                assert_eq!(back.titlebar_apps_scope, scope);
                assert_eq!(back.titlebar_apps_drop, drop);
            }
        }
    }
}
