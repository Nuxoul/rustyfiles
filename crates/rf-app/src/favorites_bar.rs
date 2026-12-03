//! The favorites bar and the navigation row's extra buttons, after Directory Opus 13's Favorites Bar and location bar.
//!
//! The bar is a row of folder buttons under the navigation row, as a browser's bookmarks bar: folders dragged onto it are added,
//! a click opens one, a middle click (or Ctrl+click) opens it in a new tab, files dropped on a button go into that folder, and a
//! button dragged onto another one moves there. At its end, "Other favorites" lists every button (the ones the window is too
//! narrow for too) and "Quick access" the known folders, the drives and the Recycle Bin. The list is the setting `favorites`; it
//! is apart from the sidebar's pinned folders.
//!
//! The navigation row's extras (setting `nav_extra_buttons`) stand after Refresh: Home (setting `home_folder`, set from its
//! right-click menu), the sidebar and dual-pane switches, and the This PC menu of drives.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::Location;
use serde::{Deserialize, Serialize};

use super::Workspace;
use crate::fluent_menu::{Item, Menu, MenuIcon};
use crate::t;
use crate::theme::{self, Palette};

/// The Recycle Bin and This PC, as `Favorite::target` names them (the names Explorer takes: `Location::from_shell_name`).
pub const RECYCLE_BIN: &str = "shell:RecycleBinFolder";
#[allow(dead_code)]
pub const THIS_PC: &str = "shell:MyComputerFolder";
const RECYCLE_PARSING: &str = "::{645ff040-5081-101b-9f08-00aa002f954e}";

/// The bar's height (logical px).
const BAR_H: f32 = 30.;
/// Directory Opus 13 layout bar heights (logical px).
pub(super) const OPUS_TITLEBAR_H: f32 = 32.;
pub(super) const OPUS_TABS_H: f32 = 34.;
pub(super) const OPUS_NAV_H: f32 = 38.;

/// Vertical bar stack geometry shared by the workspace renderer and every dropdown/flyout anchor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LayoutGeometry {
    pub titlebar_h: f32,
    pub top_commandbar_h: f32,
    pub favorites_h: f32,
    pub content_tabs_h: f32,
    pub nav_row_h: f32,
    pub commandbar_bottom: f32,
    pub favorites_bottom: f32,
    pub nav_bottom: f32,
}

pub(super) fn layout_geometry(
    opus: bool,
    explorer: bool,
    compact_overlay: bool,
    show_toolbar: bool,
    show_favorites: bool,
    base_titlebar_h: f32,
    base_address_h: f32,
    base_command_h: f32,
) -> LayoutGeometry {
    let titlebar_h = if opus { OPUS_TITLEBAR_H } else { base_titlebar_h };
    let favorites_h = if show_favorites && !compact_overlay { BAR_H } else { 0. };
    if opus {
        // TitleBar -> full-width Command bar -> full-width Favorites bar -> [Sidebar | (Tabs -> Nav/Address -> List)]
        let top_commandbar_h = if show_toolbar { base_command_h } else { 0. };
        let content_tabs_h = OPUS_TABS_H;
        let nav_row_h = OPUS_NAV_H;
        let commandbar_bottom = titlebar_h + top_commandbar_h;
        let favorites_bottom = commandbar_bottom + favorites_h;
        let nav_bottom = favorites_bottom + content_tabs_h + nav_row_h;
        LayoutGeometry {
            titlebar_h,
            top_commandbar_h,
            favorites_h,
            content_tabs_h,
            nav_row_h,
            commandbar_bottom,
            favorites_bottom,
            nav_bottom,
        }
    } else {
        // TitleBar (with tabs) -> Nav/Address -> Favorites bar -> Command bar (top in Explorer, inside content otherwise)
        let top_commandbar_h = if explorer && show_toolbar && !compact_overlay { base_command_h } else { 0. };
        let nav_row_h = base_address_h;
        let nav_bottom = titlebar_h + nav_row_h;
        let favorites_bottom = nav_bottom + favorites_h;
        let commandbar_bottom = favorites_bottom + if show_toolbar { base_command_h } else { 0. };
        LayoutGeometry {
            titlebar_h,
            top_commandbar_h,
            favorites_h,
            content_tabs_h: 0.,
            nav_row_h,
            commandbar_bottom,
            favorites_bottom,
            nav_bottom,
        }
    }
}

/// One button of the favorites bar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Favorite {
    /// A folder's path, or a place of the shell by the name Explorer takes ([`RECYCLE_BIN`], [`THIS_PC`]).
    pub target: String,
    /// The button's text; empty: the folder's own (localized) name.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
}

impl Favorite {
    pub fn folder(path: &Path) -> Self {
        Favorite { target: path.to_string_lossy().into_owned(), name: String::new() }
    }

    pub fn location(&self) -> Location {
        if self.target.len() > 6 && self.target[..6].eq_ignore_ascii_case("shell:") {
            if let Some(loc) = Location::from_shell_name(&self.target) {
                return loc;
            }
        }
        Location::Path(PathBuf::from(&self.target))
    }

    /// The same place as `other` (paths compared as Windows does: case and a trailing backslash do not count).
    pub fn same(&self, other: &str) -> bool {
        same_target(&self.target, other)
    }
}

fn same_target(a: &str, b: &str) -> bool {
    let tidy = |s: &str| {
        let t = s.trim_end_matches(['\\', '/']);
        // ("C:\" keeps its backslash: "C:" alone is the drive's current folder)
        if t.len() == 2 && t.ends_with(':') { s.to_string() } else { t.to_string() }
    };
    tidy(a).eq_ignore_ascii_case(&tidy(b))
}

/// The bar of a user who never changed it: Downloads, Documents, Pictures and the Recycle Bin (as Directory Opus' default bar has
/// the folders one goes to most). Read once: the known folders' paths do not change while the program runs.
pub fn defaults() -> Vec<Favorite> {
    static D: OnceLock<Vec<Favorite>> = OnceLock::new();
    D.get_or_init(|| {
        use rf_win::KnownFolder as K;
        let mut v: Vec<Favorite> =
            [K::Downloads, K::Documents, K::Pictures].into_iter().filter_map(|k| known_path(k)).map(|p| Favorite::folder(&p)).collect();
        v.push(Favorite { target: RECYCLE_BIN.into(), name: String::new() });
        v
    })
    .clone()
}

/// The known folders (Desktop, Downloads...) and their paths, asked of Windows once: the buttons' names are looked up in them on
/// every frame.
fn known() -> &'static [(rf_win::KnownFolder, PathBuf)] {
    static K: OnceLock<Vec<(rf_win::KnownFolder, PathBuf)>> = OnceLock::new();
    K.get_or_init(rf_win::known_folders)
}

fn known_path(k: rf_win::KnownFolder) -> Option<PathBuf> {
    known().iter().find(|(x, _)| *x == k).map(|(_, p)| p.clone())
}

/// The bar's buttons as they are now: the user's list, else the defaults.
pub fn current(cx: &App) -> Vec<Favorite> {
    cx.global::<crate::settings::Settings>().favorites.clone().unwrap_or_else(defaults)
}

fn store(list: Vec<Favorite>, cx: &mut App) {
    crate::settings::update(cx, move |s| s.favorites = Some(list));
}

/// `dirs` added at the end of `list`, skipping any already present. Returns whether anything was added.
fn add_to_list(list: &mut Vec<Favorite>, dirs: impl IntoIterator<Item = PathBuf>) -> bool {
    let before = list.len();
    for d in dirs {
        let f = Favorite::folder(&d);
        if !list.iter().any(|x| x.same(&f.target)) {
            list.push(f);
        }
    }
    list.len() > before
}

fn remove_from_list(list: &mut Vec<Favorite>, target: &str) -> bool {
    let before = list.len();
    list.retain(|f| !f.same(target));
    list.len() != before
}

fn rename_in_list(list: &mut [Favorite], target: &str, name: String) -> bool {
    if let Some(f) = list.iter_mut().find(|f| f.same(target)) {
        f.name = name;
        true
    } else {
        false
    }
}

fn move_in_list(list: &mut Vec<Favorite>, from: &str, to: &str) -> bool {
    let (Some(a), Some(b)) = (list.iter().position(|f| f.same(from)), list.iter().position(|f| f.same(to))) else { return false };
    if a == b {
        return false;
    }
    let item = list.remove(a);
    list.insert(b, item);
    true
}

fn move_to_end_in_list(list: &mut Vec<Favorite>, from: &str) -> bool {
    let Some(a) = list.iter().position(|f| f.same(from)) else { return false };
    if a + 1 >= list.len() {
        return false;
    }
    let item = list.remove(a);
    list.push(item);
    true
}

/// `dirs` added at the bar's end, less the ones it has. Returns whether anything was added.
pub fn add_folders(dirs: impl IntoIterator<Item = PathBuf>, cx: &mut App) -> bool {
    let mut list = current(cx);
    let added = add_to_list(&mut list, dirs);
    if added {
        store(list, cx);
    }
    added
}

pub fn remove(target: &str, cx: &mut App) {
    let mut list = current(cx);
    if remove_from_list(&mut list, target) {
        store(list, cx);
    }
}

pub fn rename(target: &str, name: String, cx: &mut App) {
    let mut list = current(cx);
    if rename_in_list(&mut list, target, name) {
        store(list, cx);
    }
}

/// The button `from` moved to where `to` is (by target, not index: the drawn list may be older than the setting).
pub fn move_to(from: &str, to: &str, cx: &mut App) {
    let mut list = current(cx);
    if move_in_list(&mut list, from, to) {
        store(list, cx);
    }
}

/// The button `from` moved to the bar's end (dropped on the empty space after the buttons).
pub fn move_to_end(from: &str, cx: &mut App) {
    let mut list = current(cx);
    if move_to_end_in_list(&mut list, from) {
        store(list, cx);
    }
}

/// The button's text: the user's own name, a known folder's localized name, else the folder's name.
pub fn label(f: &Favorite) -> String {
    if !f.name.is_empty() {
        return f.name.clone();
    }
    match f.location() {
        Location::Path(p) => {
            if let Some((k, _)) = known().iter().find(|(_, kp)| same_target(&kp.to_string_lossy(), &f.target)) {
                return crate::i18n::td(k.title());
            }
            rf_win::localized::label_if_known(&p).map(|s| s.to_string()).unwrap_or_else(|| rf_core::history::display_name(&p))
        }
        Location::Home => crate::t!("Bu bilgisayar").to_string(),
        other => crate::i18n::td(&other.title()),
    }
}

/// Where Home goes: the folder set from its menu, else the Home page.
pub fn home_location(cx: &App) -> Location {
    match &cx.global::<crate::settings::Settings>().home_folder {
        Some(p) => Location::Path(p.clone()),
        None => Location::Home,
    }
}

/// Payload while a favorite is dragged along the bar (reordering).
#[derive(Clone)]
pub(super) struct FavDrag {
    ix: usize,
    target: String,
    label: SharedString,
}

impl Render for FavDrag {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        div().px_3().py_1().rounded(theme::RADIUS).bg(p.card_bg).border_1().border_color(p.accent).text_sm().text_color(p.text).shadow_md().child(self.label.clone())
    }
}

impl Workspace {
    /// Directory Opus 13 layout: TitleBar -> full-width Command bar -> full-width Favorites bar ->
    /// [Sidebar | (Tabs -> Nav/Address bar -> File list -> Status bar)].
    /// Active in normal windows when the Windows File Explorer look is off.
    pub(super) fn opus_layout(&self, cx: &App) -> bool {
        self.compact.is_none() && !cx.global::<crate::settings::Settings>().windows_file_explorer_theme
    }

    pub(super) fn layout_geometry(&self, cx: &App) -> LayoutGeometry {
        let s = cx.global::<crate::settings::Settings>();
        let opus = self.opus_layout(cx);
        let explorer = s.windows_file_explorer_theme;
        layout_geometry(
            opus,
            explorer,
            self.compact.is_some(),
            s.show_toolbar,
            s.show_favorites_bar,
            f32::from(theme::titlebar_h()),
            theme::address_row_h(explorer),
            theme::command_bar_h(explorer),
        )
    }

    pub(super) fn title_bar_h(&self, cx: &App) -> Pixels {
        px(self.layout_geometry(cx).titlebar_h)
    }

    pub(super) fn nav_row_h(&self, cx: &App) -> f32 {
        self.layout_geometry(cx).nav_row_h
    }

    pub(super) fn commandbar_bottom(&self, cx: &App) -> Pixels {
        px(self.layout_geometry(cx).commandbar_bottom)
    }

    pub(super) fn favorites_bar_bottom(&self, cx: &App) -> Pixels {
        px(self.layout_geometry(cx).favorites_bottom)
    }

    pub(super) fn nav_row_bottom(&self, cx: &App) -> Pixels {
        px(self.layout_geometry(cx).nav_bottom)
    }

    /// The favorites bar's height in this window (0 when it is not drawn).
    #[allow(dead_code)]
    pub(super) fn favorites_bar_h(&self, cx: &App) -> f32 {
        if self.shows_favorites_bar(cx) { BAR_H } else { 0. }
    }

    fn shows_favorites_bar(&self, cx: &App) -> bool {
        // (not in the compact overlay, which is the list alone)
        cx.global::<crate::settings::Settings>().show_favorites_bar && self.compact.is_none()
    }

    /// Opens `loc` in a new tab and keeps the current one in front (a middle click, as the sidebar's).
    fn open_in_background(&mut self, loc: Location, window: &mut Window, cx: &mut Context<Self>) {
        // (Home and the Recycle Bin that are open already: their tab comes forward, no second one)
        if matches!(loc, Location::Home | Location::RecycleBin)
            && let Some(ix) = self.tab_showing(&loc, cx)
        {
            self.activate(ix, window, cx);
            return;
        }
        let keep = self.active;
        let reused = self.open_tab(loc, window, cx);
        if !reused {
            self.activate(keep, window, cx);
        }
    }

    /// The folders of the bar whose localized names were not read yet are read off the interface's thread, then the bar is drawn again.
    fn warm_favorite_names(&self, favs: &[Favorite], cx: &mut Context<Self>) {
        static ASKED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
        let mut new: Vec<PathBuf> = Vec::new();
        if let Ok(mut asked) = ASKED.lock() {
            for f in favs {
                if let Location::Path(p) = f.location()
                    && !asked.contains(&p)
                    && !rf_win::localized::is_known(&p)
                {
                    asked.push(p.clone());
                    new.push(p);
                }
            }
        }
        if new.is_empty() {
            return;
        }
        let work = cx.background_spawn(async move { rf_win::localized::warm(new) });
        cx.spawn(async move |this, cx| {
            if work.await > 0 {
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
    }

    pub(super) fn render_favorites_bar(&mut self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.shows_favorites_bar(cx) {
            return None;
        }
        let favs = current(cx);
        self.warm_favorite_names(&favs, cx);
        let cur = self.active_tab().read(cx).location().clone();
        let drop_bg = p.selection;
        let accent = p.accent;
        let mut row = h_flex()
            .id("favbar-items")
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_0p5()
            .items_center()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Right, cx.listener(|this, _: &MouseDownEvent, window, cx| this.favorites_bar_menu(window, cx)));
        for (i, f) in favs.iter().enumerate() {
            let active = cur == f.location();
            row = row.child(self.favorite_button(i, f, active, p, cx));
        }
        // Empty space after the buttons (or the whole row when empty): drop folders here to add them, or a dragged favorite to move it to the end.
        let mut empty_drop = h_flex()
            .id("favbar-drop")
            .flex_1()
            .min_w(px(24.))
            .h_full()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(drop_bg))
            .on_drag_move::<ExternalPaths>(|ev, _, cx| {
                if ev.bounds.contains(&ev.event.position) {
                    let has_dir = ev.drag(cx).paths().iter().any(|p| p.is_dir());
                    gpui_windows::dnd_hint::set(if has_dir { gpui_windows::dnd_hint::COPY } else { gpui_windows::dnd_hint::NONE });
                }
            })
            .on_drop(cx.listener(|_, paths: &ExternalPaths, _, cx| {
                let dirs: Vec<PathBuf> = paths.paths().iter().filter(|p| p.is_dir()).cloned().collect();
                add_folders(dirs, cx);
            }))
            .drag_over::<FavDrag>(move |s, _, _, _| s.border_l_2().border_color(accent))
            .on_drop(cx.listener(|_, d: &FavDrag, _, cx| move_to_end(&d.target, cx)));
        if favs.is_empty() {
            empty_drop = empty_drop.child(div().px_2().text_xs().text_color(p.text_tertiary).whitespace_nowrap().child(t!("Eklemek için klasörleri buraya sürükleyin")));
        }
        row = row.child(empty_drop);
        let explorer_look = cx.global::<crate::settings::Settings>().windows_file_explorer_theme;
        let other_btn = self
            .favbar_drop_down("favbar-other", L::Star, t!("Diğer sık kullanılanlar"), p, cx, |this, at, window, cx| {
                this.other_favorites_menu(at, window, cx)
            })
            // When the bar is full of buttons, dropping a folder on "Other favorites" also adds it.
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(drop_bg).border_1().border_color(accent))
            .on_drag_move::<ExternalPaths>(|ev, _, cx| {
                if ev.bounds.contains(&ev.event.position) {
                    let has_dir = ev.drag(cx).paths().iter().any(|p| p.is_dir());
                    gpui_windows::dnd_hint::set(if has_dir { gpui_windows::dnd_hint::COPY } else { gpui_windows::dnd_hint::NONE });
                }
            })
            .on_drop(cx.listener(|_, paths: &ExternalPaths, _, cx| {
                let dirs: Vec<PathBuf> = paths.paths().iter().filter(|p| p.is_dir()).cloned().collect();
                add_folders(dirs, cx);
            }));
        let quick_btn = self.favbar_drop_down("favbar-quick", L::Folder, t!("Hızlı Erişim"), p, cx, |this, at, window, cx| {
            let items = this.quick_access_items(cx);
            crate::fluent_menu::show(Menu { quick: Vec::new(), items }, at, window, cx);
        });
        Some(
            h_flex()
                .id("favbar")
                .w_full()
                .h(px(BAR_H))
                .flex_shrink_0()
                .px_2()
                .gap_1()
                .items_center()
                .when(explorer_look, |d| d.bg(p.address_bg))
                .border_b_1()
                .border_color(p.divider)
                .child(row)
                .child(other_btn)
                .child(quick_btn)
                .into_any_element(),
        )
    }

    /// The picture of a place: Windows' own icon (the yellow folder, the drive, the full or empty bin), else a Lucide one.
    fn place_icon(&self, loc: &Location, size: f32, color: Hsla, cx: &mut Context<Self>) -> AnyElement {
        let px_u = size as u32;
        let shell = match loc {
            Location::Path(path) if !rf_win::localized::is_network(path) => {
                let s = path.to_string_lossy().into_owned();
                self.images.update(cx, |im, cx| im.shell_icon_ui(&s, px_u, cx))
            }
            Location::RecycleBin => {
                let state = self.places.read(cx).recycle_full.map_or(0, |full| if full { 2 } else { 1 });
                self.images.update(cx, |im, cx| im.shell_icon_state_ui(RECYCLE_PARSING, px_u, state, cx))
            }
            _ => None,
        };
        match shell {
            Some(image) => img(image).size(px(size)).flex_shrink_0().into_any_element(),
            None => {
                let icon = match loc {
                    Location::RecycleBin => L::Trash,
                    Location::Home => L::Monitor,
                    Location::Path(p) if p.parent().is_none() => L::HardDrive,
                    _ => L::Folder,
                };
                Icon::new(icon).size(px(size)).text_color(color).flex_shrink_0().into_any_element()
            }
        }
    }

    fn favorite_button(&mut self, i: usize, f: &Favorite, active: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let loc = f.location();
        let text = label(f);
        let tip = match &loc {
            Location::Path(path) => path.display().to_string(),
            _ => text.clone(),
        };
        let icon = self.place_icon(&loc, 16., p.accent, cx);
        let drag = FavDrag { ix: i, target: f.target.clone(), label: text.clone().into() };
        let (drop_bg, accent) = (p.selection, p.accent);
        let (open, middle, menu_target, drop_target) = (loc.clone(), loc.clone(), f.target.clone(), f.target.clone());
        let drop_dir = loc.path().map(Path::to_path_buf);
        let recycle = matches!(loc, Location::RecycleBin);
        h_flex()
            .id(("fav", i))
            .flex_shrink_0()
            .h(px(24.))
            .px_1p5()
            .gap_1()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .text_sm()
            .text_color(p.text)
            .when(active, |d| d.bg(p.selection))
            .when(!active, |d| d.hover(|s| s.bg(p.hover)).active(|s| s.bg(p.pressed)))
            .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
            .child(icon)
            .child(div().max_w(px(180.)).overflow_hidden().text_ellipsis().whitespace_nowrap().child(text))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                if ev.modifiers().control {
                    this.open_in_background(open.clone(), window, cx);
                } else {
                    this.navigate(open.clone(), window, cx);
                }
            }))
            .on_mouse_down(MouseButton::Middle, cx.listener(move |this, _: &MouseDownEvent, window, cx| this.open_in_background(middle.clone(), window, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.favorite_menu(menu_target.clone(), window, cx);
                }),
            )
            // a button dragged onto another one moves there
            .on_drag(drag, |d: &FavDrag, _, _, cx| cx.new(|_| d.clone()))
            .drag_over::<FavDrag>(move |s, d: &FavDrag, _, _| {
                if d.ix == i {
                    s
                } else if d.ix < i {
                    s.border_r_2().border_color(accent)
                } else {
                    s.border_l_2().border_color(accent)
                }
            })
            .on_drop(cx.listener(move |_, d: &FavDrag, _, cx| {
                cx.stop_propagation();
                move_to(&d.target, &drop_target, cx);
            }))
            // files dropped on a folder's button go into it (copy or move, as everywhere); on the Recycle Bin's, into the bin
            .when_some(drop_dir, |d, dir| {
                d.drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(drop_bg).border_1().border_color(accent))
                    .on_drag_move::<ExternalPaths>(crate::folder_view::drop_effect_over(dir.clone()))
                    .on_drop(move |paths: &ExternalPaths, _, cx| {
                        cx.stop_propagation();
                        super::drop_files(paths, dir.clone(), cx);
                    })
            })
            .when(recycle, |d| {
                d.drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(drop_bg).border_1().border_color(accent))
                    .on_drag_move::<ExternalPaths>(|ev, _, _| {
                        if ev.bounds.contains(&ev.event.position) {
                            gpui_windows::dnd_hint::set(gpui_windows::dnd_hint::MOVE);
                        }
                    })
                    .on_drop(|paths: &ExternalPaths, _, cx| {
                        cx.stop_propagation();
                        let items: Vec<PathBuf> = paths.paths().iter().filter(|p| !rf_win::ftp::is_ftp(p)).cloned().collect();
                        if !items.is_empty() {
                            crate::status_center::delete(cx, items, false);
                        }
                    })
            })
            .into_any_element()
    }

    fn favbar_drop_down(
        &self,
        id: &'static str,
        icon: L,
        text: &'static str,
        p: &Palette,
        cx: &mut Context<Self>,
        f: fn(&mut Self, Point<Pixels>, &mut Window, &mut Context<Self>),
    ) -> Stateful<Div> {
        h_flex()
            .id(id)
            .flex_shrink_0()
            .h(px(24.))
            .px_1p5()
            .gap_1()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .text_sm()
            .text_color(p.text)
            .hover(|s| s.bg(p.hover))
            .active(|s| s.bg(p.pressed))
            .child(Icon::new(icon).size(px(14.)).text_color(p.accent))
            .child(div().whitespace_nowrap().child(text))
            .child(Icon::new(L::ChevronDown).size(px(12.)).text_color(p.text_secondary))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                let at = point(ev.position().x - px(10.), this.favorites_bar_bottom(cx));
                f(this, at, window, cx);
            }))
    }

    /// A menu row that runs `f` on this window's workspace.
    fn ws_item(&self, label: impl Into<SharedString>, icon: L, cx: &Context<Self>, f: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static) -> Item {
        let me = cx.entity().downgrade();
        Item::action(label, MenuIcon::Lucide(icon), move |w, cx| {
            let _ = me.update(cx, |ws, cx| f(ws, w, cx));
        })
    }

    /// A row that opens `loc` (a middle click on a menu row is not told apart: the row's own menu has "Open in new tab").
    fn place_item(&self, label: String, icon: L, loc: Location, cx: &Context<Self>) -> Item {
        self.ws_item(label, icon, cx, move |ws, w, cx| ws.navigate(loc.clone(), w, cx))
    }

    /// Right-click on a favorite: open it here, in a new tab or window; rename or remove the button; the folder's path and Properties.
    fn favorite_menu(&mut self, target: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = current(cx).into_iter().find(|f| f.same(&target)) else { return };
        let loc = f.location();
        let (l1, l2, l3) = (loc.clone(), loc.clone(), loc.clone());
        let mut items = vec![
            self.ws_item(t!("Aç"), L::SquareArrowOutUpRight, cx, move |ws, w, cx| ws.navigate(l1.clone(), w, cx)),
            self.ws_item(t!("Yeni sekmede aç"), L::SquarePlus, cx, move |ws, w, cx| ws.open_in_background(l2.clone(), w, cx)),
            Item::action(t!("Yeni pencerede aç"), MenuIcon::Lucide(L::AppWindow), move |w, cx| {
                let mut b = w.bounds();
                b.origin.x += px(36.);
                b.origin.y += px(36.);
                let loc = l3.clone();
                cx.defer(move |cx| crate::open_main_window(Some(loc), None, Some(WindowBounds::Windowed(b)), cx));
            }),
            Item::Separator,
        ];
        let (rename_target, old) = (target.clone(), label(&f));
        items.push(Item::action(t!("Yeniden adlandır"), MenuIcon::Lucide(L::TextCursorInput), move |w, cx| {
            let target = rename_target.clone();
            crate::prompt::show(
                t!("Yeniden adlandır"),
                None,
                Some((old.clone(), String::new())),
                vec![
                    crate::prompt::Button::new(t!("Yeniden adlandır"), crate::prompt::Kind::Primary, move |text, _, cx| {
                        rename(&target, text.unwrap_or_default().trim().to_string(), cx);
                        Ok(())
                    }),
                    crate::prompt::Button::cancel(),
                ],
                w,
                cx,
            );
        }));
        let remove_target = target.clone();
        items.push(Item::action(t!("Sık kullanılanlar çubuğundan kaldır"), MenuIcon::Lucide(L::StarOff), move |_, cx| remove(&remove_target, cx)));
        if let Some(path) = loc.path().map(Path::to_path_buf) {
            items.push(Item::Separator);
            let p1 = path.clone();
            items.push(Item::action(t!("Yolu kopyala"), MenuIcon::Lucide(L::ClipboardCopy), move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(p1.display().to_string()))
            }));
            let images = self.images.clone();
            items.push(Item::action(t!("Özellikler"), MenuIcon::Lucide(L::Wrench), move |_, cx| crate::properties_view::open(vec![path.clone()], images.clone(), cx)));
        }
        crate::fluent_menu::show(Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
    }

    /// Right-click on the bar between the buttons: add the open folder, hide the bar.
    fn favorites_bar_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = vec![
            self.add_current_item(cx),
            Item::action(t!("Sık kullanılanlar çubuğunu gizle"), MenuIcon::Lucide(L::EyeOff), |_, cx| crate::settings::update(cx, |s| s.show_favorites_bar = false)),
        ];
        crate::fluent_menu::show(Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
    }

    fn add_current_item(&self, cx: &Context<Self>) -> Item {
        let dir = self.active_tab().read(cx).location().path().map(Path::to_path_buf);
        let listed = dir.as_ref().is_some_and(|d| current(cx).iter().any(|f| f.same(&d.to_string_lossy())));
        Item::action(t!("Bu klasörü sık kullanılanlar çubuğuna ekle"), MenuIcon::Lucide(L::StarPlus), move |_, cx| {
            if let Some(d) = dir.clone() {
                add_folders([d], cx);
            }
        })
        .enabled(!listed && self.active_tab().read(cx).location().path().is_some())
    }

    /// "Other favorites": every button of the bar (also the ones the window is too narrow to show), then "add this folder".
    fn other_favorites_menu(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let mut items: Vec<Item> = current(cx)
            .into_iter()
            .map(|f| {
                let loc = f.location();
                let icon = match loc {
                    Location::RecycleBin => L::Trash,
                    Location::Home => L::Monitor,
                    _ => L::Folder,
                };
                self.place_item(label(&f), icon, loc, cx)
            })
            .collect();
        if !items.is_empty() {
            items.push(Item::Separator);
        }
        items.push(self.add_current_item(cx));
        crate::fluent_menu::show(Menu { quick: Vec::new(), items }, at, window, cx);
    }

    /// This PC, the known folders, the drives and the Recycle Bin (the bar's "Quick access" and the navigation row's This PC menu).
    fn quick_access_items(&self, cx: &Context<Self>) -> Vec<Item> {
        let mut items = vec![self.place_item(t!("Bu bilgisayar").to_string(), L::Monitor, Location::Home, cx), Item::Separator];
        use rf_win::KnownFolder as K;
        for k in [K::Desktop, K::Downloads, K::Documents, K::Pictures, K::Music, K::Videos, K::Profile] {
            let path = if k == K::Profile { k.path() } else { known_path(k) };
            if let Some(path) = path {
                items.push(self.place_item(crate::i18n::td(k.title()), crate::places::known_icon(k), Location::Path(path), cx));
            }
        }
        let drives = self.places.read(cx).drives.clone();
        if !drives.is_empty() {
            items.push(Item::Separator);
            for d in &drives {
                items.push(self.place_item(crate::places::drive_name(d), crate::places::drive_icon(d), Location::Path(d.root.clone()), cx));
            }
        }
        items.push(Item::Separator);
        items.push(self.place_item(t!("Geri dönüşüm kutusu").to_string(), L::Trash, Location::RecycleBin, cx));
        items
    }

    /// The navigation row's extra button after Refresh: Home (right-click to set the current folder as Home, middle-click for a new tab).
    pub(super) fn render_nav_extras(&mut self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !cx.global::<crate::settings::Settings>().nav_extra_buttons {
            return None;
        }
        let home = div()
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Right, cx.listener(|this, _: &MouseDownEvent, window, cx| this.home_menu(window, cx)))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    let loc = home_location(cx);
                    this.open_in_background(loc, window, cx)
                }),
            )
            .child(self.nav_button("nav-home", L::House, true, p, cx, |this, w, cx| {
                let loc = home_location(cx);
                this.navigate(loc, w, cx)
            }))
            .into_any_element();
        Some(home)
    }

    /// Right-click on Home: make the open folder the Home folder, or go back to the Home page.
    fn home_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dir = self.active_tab().read(cx).location().path().map(Path::to_path_buf);
        let set = cx.global::<crate::settings::Settings>().home_folder.is_some();
        let can = dir.is_some();
        let items = vec![
            Item::action(t!("Bu klasörü ana sayfa yap"), MenuIcon::Lucide(L::House), move |_, cx| {
                if let Some(d) = dir.clone() {
                    crate::settings::update(cx, move |s| s.home_folder = Some(d));
                }
            })
            .enabled(can),
            Item::action(t!("Ana sayfayı sıfırla"), MenuIcon::Lucide(L::RotateCcw), |_, cx| crate::settings::update(cx, |s| s.home_folder = None)).enabled(set),
        ];
        crate::fluent_menu::show(Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rf_core::Location;

    use super::{
        BAR_H, Favorite, OPUS_NAV_H, OPUS_TABS_H, OPUS_TITLEBAR_H, RECYCLE_BIN, THIS_PC, add_to_list, layout_geometry, move_in_list, move_to_end_in_list, remove_from_list, rename_in_list,
        same_target,
    };

    fn fav(target: &str) -> Favorite {
        Favorite { target: target.into(), name: String::new() }
    }

    fn targets(list: &[Favorite]) -> Vec<&str> {
        list.iter().map(|f| f.target.as_str()).collect()
    }

    #[test]
    fn same_target_ignores_case_and_trailing_slashes_except_drive_root() {
        assert!(same_target(r"D:\Code", r"d:\code\"));
        assert!(same_target(r"D:\Code/", r"D:\Code"));
        assert!(same_target(RECYCLE_BIN, "SHELL:RECYCLEBINFOLDER"));
        assert!(same_target(r"C:\", r"c:\"));
        assert!(!same_target(r"C:\", "C:"));
        assert!(!same_target(r"D:\Code", r"D:\Code2"));
    }

    #[test]
    fn favorite_location_resolves_shell_names_and_paths() {
        assert_eq!(fav(RECYCLE_BIN).location(), Location::RecycleBin);
        assert_eq!(fav("SHELL:RecycleBinFolder").location(), Location::RecycleBin);
        assert_eq!(fav(THIS_PC).location(), Location::Home);
        assert_eq!(fav(r"D:\Code").location(), Location::Path(PathBuf::from(r"D:\Code")));
    }

    #[test]
    fn add_to_list_appends_unique_folders_case_insensitively() {
        let mut list = vec![fav(r"D:\Code"), fav(RECYCLE_BIN)];
        assert!(add_to_list(&mut list, [PathBuf::from(r"d:\code\"), PathBuf::from(r"D:\Temp"), PathBuf::from(r"D:\temp")]));
        assert_eq!(targets(&list), vec![r"D:\Code", RECYCLE_BIN, r"D:\Temp"]);
        assert!(!add_to_list(&mut list, [PathBuf::from(r"D:\TEMP\")]));
    }

    #[test]
    fn remove_from_list_matches_case_and_trailing_slash() {
        let mut list = vec![fav(r"D:\Code"), fav(r"D:\Temp"), fav(RECYCLE_BIN)];
        assert!(remove_from_list(&mut list, r"d:\temp\"));
        assert_eq!(targets(&list), vec![r"D:\Code", RECYCLE_BIN]);
        assert!(!remove_from_list(&mut list, r"D:\Missing"));
        assert!(remove_from_list(&mut list, "shell:recyclebinfolder"));
        assert_eq!(targets(&list), vec![r"D:\Code"]);
    }

    #[test]
    fn rename_in_list_updates_and_resets_name() {
        let mut list = vec![fav(r"D:\Code"), fav(r"D:\Temp")];
        assert!(rename_in_list(&mut list, r"d:\code\", "Projects".into()));
        assert_eq!(list[0].name, "Projects");
        assert!(rename_in_list(&mut list, r"D:\Code", String::new()));
        assert_eq!(list[0].name, "");
        assert!(!rename_in_list(&mut list, r"D:\Other", "Nope".into()));
    }

    #[test]
    fn move_in_list_reorders_forward_backward_and_ignores_noop() {
        let mut list = vec![fav("A"), fav("B"), fav("C"), fav("D")];
        // Drag A onto C -> A lands after C (at index 2)
        assert!(move_in_list(&mut list, "a", "C"));
        assert_eq!(targets(&list), vec!["B", "C", "A", "D"]);
        // Drag D onto B -> D lands before B (at index 0)
        assert!(move_in_list(&mut list, "D", "b"));
        assert_eq!(targets(&list), vec!["D", "B", "C", "A"]);
        // Self and missing are no-ops
        assert!(!move_in_list(&mut list, "B", "B"));
        assert!(!move_in_list(&mut list, "Z", "B"));
        assert_eq!(targets(&list), vec!["D", "B", "C", "A"]);
    }

    #[test]
    fn move_to_end_in_list_moves_item_to_tail() {
        let mut list = vec![fav("A"), fav("B"), fav("C")];
        assert!(move_to_end_in_list(&mut list, "A"));
        assert_eq!(targets(&list), vec!["B", "C", "A"]);
        assert!(!move_to_end_in_list(&mut list, "A"));
        assert!(!move_to_end_in_list(&mut list, "Missing"));
    }

    #[test]
    fn settings_defaults_and_roundtrip_for_favorites_and_nav_extras() {
        let s: crate::settings::Settings = toml::from_str("").expect("empty settings parse");
        assert!(s.show_favorites_bar);
        assert!(s.nav_extra_buttons);
        assert!(s.favorites.is_none());
        assert!(s.home_folder.is_none());

        let mut custom = s;
        custom.show_favorites_bar = false;
        custom.nav_extra_buttons = false;
        custom.home_folder = Some(PathBuf::from(r"D:\Code"));
        custom.favorites = Some(vec![
            Favorite { target: r"D:\Code".into(), name: "Work".into() },
            Favorite { target: RECYCLE_BIN.into(), name: String::new() },
        ]);
        let encoded = toml::to_string(&custom).expect("serialize settings");
        let decoded: crate::settings::Settings = toml::from_str(&encoded).expect("deserialize settings");
        assert!(!decoded.show_favorites_bar);
        assert!(!decoded.nav_extra_buttons);
        assert_eq!(decoded.home_folder, Some(PathBuf::from(r"D:\Code")));
        assert_eq!(decoded.favorites, custom.favorites);
    }

    #[test]
    fn opus_layout_geometry_stacks_command_then_favorites_then_tabs_then_nav() {
        let g = layout_geometry(true, false, false, true, true, 40., 48., 44.);
        assert_eq!(g.titlebar_h, OPUS_TITLEBAR_H);
        assert_eq!(g.commandbar_bottom, OPUS_TITLEBAR_H + 44.);
        assert_eq!(g.favorites_bottom, OPUS_TITLEBAR_H + 44. + BAR_H);
        assert_eq!(g.nav_bottom, OPUS_TITLEBAR_H + 44. + BAR_H + OPUS_TABS_H + OPUS_NAV_H);

        // Hiding command bar shifts favorites and nav anchors up by command bar height
        let no_cmd = layout_geometry(true, false, false, false, true, 40., 48., 44.);
        assert_eq!(no_cmd.commandbar_bottom, OPUS_TITLEBAR_H);
        assert_eq!(no_cmd.favorites_bottom, OPUS_TITLEBAR_H + BAR_H);
        assert_eq!(no_cmd.nav_bottom, OPUS_TITLEBAR_H + BAR_H + OPUS_TABS_H + OPUS_NAV_H);

        // Hiding favorites bar shifts nav anchor up by BAR_H
        let no_fav = layout_geometry(true, false, false, true, false, 40., 48., 44.);
        assert_eq!(no_fav.favorites_h, 0.);
        assert_eq!(no_fav.nav_bottom, OPUS_TITLEBAR_H + 44. + OPUS_TABS_H + OPUS_NAV_H);
    }

    #[test]
    fn explorer_and_compact_layouts_keep_nav_above_favorites_and_commandbar() {
        let exp = layout_geometry(false, true, false, true, true, 40., 60., 58.);
        assert_eq!(exp.titlebar_h, 40.);
        assert_eq!(exp.nav_bottom, 40. + 60.);
        assert_eq!(exp.favorites_bottom, 40. + 60. + BAR_H);
        assert_eq!(exp.commandbar_bottom, 40. + 60. + BAR_H + 58.);

        // Compact overlay hides favorites bar and top command bar
        let compact = layout_geometry(false, false, true, true, true, 32., 40., 38.);
        assert_eq!(compact.favorites_h, 0.);
        assert_eq!(compact.top_commandbar_h, 0.);
        assert_eq!(compact.nav_bottom, 32. + 40.);
    }
}
