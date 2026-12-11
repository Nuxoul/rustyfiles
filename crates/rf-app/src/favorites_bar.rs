//! Directory Opus 13 layout geometry, navigation-row Home button extras, and legacy `Favorite` data types
//! kept for one-time migration into the unified bookmarks bar (`bookmarks.rs` / `bookmarks_bar.rs`).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use gpui_kit::assets::IconName as L;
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

/// Directory Opus 13 layout bar heights (logical px).
pub(super) const OPUS_TITLEBAR_H: f32 = 32.;
pub(super) const OPUS_TABS_H: f32 = 34.;
pub(super) const OPUS_NAV_H: f32 = 38.;

/// Vertical bar stack geometry shared by the workspace renderer and every dropdown/flyout anchor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LayoutGeometry {
    pub titlebar_h: f32,
    pub top_commandbar_h: f32,
    pub bookmarks_h: f32,
    pub content_tabs_h: f32,
    pub nav_row_h: f32,
    pub commandbar_bottom: f32,
    pub nav_bottom: f32,
}

pub(super) fn layout_geometry(
    opus: bool,
    explorer: bool,
    compact_overlay: bool,
    show_toolbar: bool,
    bookmarks_bar_h: f32,
    base_titlebar_h: f32,
    base_address_h: f32,
    base_command_h: f32,
) -> LayoutGeometry {
    let titlebar_h = if opus { OPUS_TITLEBAR_H } else { base_titlebar_h };
    let bookmarks_h = if compact_overlay { 0. } else { bookmarks_bar_h.max(0.) };
    if opus {
        // TitleBar -> full-width Command bar -> full-width Bookmarks bar -> [Sidebar | (Tabs -> Nav/Address -> List)]
        let top_commandbar_h = if show_toolbar { base_command_h } else { 0. };
        let content_tabs_h = OPUS_TABS_H;
        let nav_row_h = OPUS_NAV_H;
        let commandbar_bottom = titlebar_h + top_commandbar_h;
        let nav_bottom = commandbar_bottom + bookmarks_h + content_tabs_h + nav_row_h;
        LayoutGeometry {
            titlebar_h,
            top_commandbar_h,
            bookmarks_h,
            content_tabs_h,
            nav_row_h,
            commandbar_bottom,
            nav_bottom,
        }
    } else {
        // TitleBar (with tabs) -> Nav/Address -> Bookmarks bar -> Command bar (top in Explorer, inside content otherwise)
        let top_commandbar_h = if explorer && show_toolbar && !compact_overlay { base_command_h } else { 0. };
        let nav_row_h = base_address_h;
        let nav_bottom = titlebar_h + nav_row_h;
        let commandbar_bottom = nav_bottom + bookmarks_h + if show_toolbar { base_command_h } else { 0. };
        LayoutGeometry {
            titlebar_h,
            top_commandbar_h,
            bookmarks_h,
            content_tabs_h: 0.,
            nav_row_h,
            commandbar_bottom,
            nav_bottom,
        }
    }
}

/// Legacy favorites-bar item kept so older `settings.toml` `[[favorites]]` entries deserialize and migrate into `bookmarks.json`.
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
}

fn same_target(a: &str, b: &str) -> bool {
    let tidy = |s: &str| {
        let t = s.trim_end_matches(['\\', '/']);
        if t.len() == 2 && t.ends_with(':') { s.to_string() } else { t.to_string() }
    };
    tidy(a).eq_ignore_ascii_case(&tidy(b))
}

/// Default shortcuts seeded on first launch when no bookmarks or legacy favorites exist yet:
/// Downloads, Documents, Pictures, and the Recycle Bin.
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

fn known() -> &'static [(rf_win::KnownFolder, PathBuf)] {
    static K: OnceLock<Vec<(rf_win::KnownFolder, PathBuf)>> = OnceLock::new();
    K.get_or_init(rf_win::known_folders)
}

fn known_path(k: rf_win::KnownFolder) -> Option<PathBuf> {
    known().iter().find(|(x, _)| *x == k).map(|(_, p)| p.clone())
}

/// Display name for a legacy `Favorite`: custom name, known folder's localized name, or folder leaf name.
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

impl Workspace {
    /// Directory Opus 13 layout: TitleBar -> full-width Command bar -> full-width Bookmarks bar ->
    /// [Sidebar | (Tabs -> Nav/Address bar -> File list -> Status bar)].
    /// Active in normal windows when the Windows File Explorer look is off.
    pub(super) fn opus_layout(&self, cx: &App) -> bool {
        self.compact.is_none() && !cx.global::<crate::settings::Settings>().windows_file_explorer_theme
    }

    pub(super) fn layout_geometry(&self, cx: &App) -> LayoutGeometry {
        let s = cx.global::<crate::settings::Settings>();
        let opus = self.opus_layout(cx);
        let explorer = s.windows_file_explorer_theme;
        let bookmarks_h = super::bookmarks_bar::bar_height(s, self.picker.is_some(), self.compact.is_some());
        layout_geometry(
            opus,
            explorer,
            self.compact.is_some(),
            s.show_toolbar,
            bookmarks_h,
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

    pub(super) fn nav_row_bottom(&self, cx: &App) -> Pixels {
        px(self.layout_geometry(cx).nav_bottom)
    }

    /// Opens `loc` in a new tab and keeps the current one in front (a middle click, as the sidebar's).
    fn open_in_background(&mut self, loc: Location, window: &mut Window, cx: &mut Context<Self>) {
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

    use super::{Favorite, OPUS_NAV_H, OPUS_TABS_H, OPUS_TITLEBAR_H, RECYCLE_BIN, THIS_PC, layout_geometry, same_target};

    fn fav(target: &str) -> Favorite {
        Favorite { target: target.into(), name: String::new() }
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
    fn settings_defaults_and_roundtrip_for_bookmarks_and_nav_extras() {
        let s: crate::settings::Settings = toml::from_str("").expect("empty settings parse");
        assert!(s.bookmarks_bar);
        assert!(s.nav_extra_buttons);
        assert!(s.favorites.is_none());
        assert!(!s.favorites_migrated);
        assert!(s.home_folder.is_none());

        let mut custom = s;
        custom.bookmarks_bar = false;
        custom.nav_extra_buttons = false;
        custom.favorites_migrated = true;
        custom.home_folder = Some(PathBuf::from(r"D:\Code"));
        custom.favorites = Some(vec![
            Favorite { target: r"D:\Code".into(), name: "Work".into() },
            Favorite { target: RECYCLE_BIN.into(), name: String::new() },
        ]);
        let encoded = toml::to_string(&custom).expect("serialize settings");
        let decoded: crate::settings::Settings = toml::from_str(&encoded).expect("deserialize settings");
        assert!(!decoded.bookmarks_bar);
        assert!(!decoded.nav_extra_buttons);
        assert!(decoded.favorites_migrated);
        assert_eq!(decoded.home_folder, Some(PathBuf::from(r"D:\Code")));
        assert_eq!(decoded.favorites, custom.favorites);
    }

    #[test]
    fn opus_layout_geometry_stacks_command_then_bookmarks_then_tabs_then_nav() {
        const BM_H: f32 = 32.;
        let g = layout_geometry(true, false, false, true, BM_H, 40., 48., 44.);
        assert_eq!(g.titlebar_h, OPUS_TITLEBAR_H);
        assert_eq!(g.commandbar_bottom, OPUS_TITLEBAR_H + 44.);
        assert_eq!(g.bookmarks_h, BM_H);
        assert_eq!(g.nav_bottom, OPUS_TITLEBAR_H + 44. + BM_H + OPUS_TABS_H + OPUS_NAV_H);

        // Hiding command bar shifts bookmarks and nav anchors up by command bar height
        let no_cmd = layout_geometry(true, false, false, false, BM_H, 40., 48., 44.);
        assert_eq!(no_cmd.commandbar_bottom, OPUS_TITLEBAR_H);
        assert_eq!(no_cmd.nav_bottom, OPUS_TITLEBAR_H + BM_H + OPUS_TABS_H + OPUS_NAV_H);

        // Hiding bookmarks bar shifts nav anchor up by BM_H
        let no_bm = layout_geometry(true, false, false, true, 0., 40., 48., 44.);
        assert_eq!(no_bm.bookmarks_h, 0.);
        assert_eq!(no_bm.nav_bottom, OPUS_TITLEBAR_H + 44. + OPUS_TABS_H + OPUS_NAV_H);
    }

    #[test]
    fn explorer_and_compact_layouts_keep_nav_above_bookmarks_and_commandbar() {
        const BM_H: f32 = 32.;
        let exp = layout_geometry(false, true, false, true, BM_H, 40., 60., 58.);
        assert_eq!(exp.titlebar_h, 40.);
        assert_eq!(exp.nav_bottom, 40. + 60.);
        assert_eq!(exp.commandbar_bottom, 40. + 60. + BM_H + 58.);

        // Compact overlay hides bookmarks bar and top command bar
        let compact = layout_geometry(false, false, true, true, BM_H, 32., 40., 38.);
        assert_eq!(compact.bookmarks_h, 0.);
        assert_eq!(compact.top_commandbar_h, 0.);
        assert_eq!(compact.nav_bottom, 32. + 40.);
    }
}
