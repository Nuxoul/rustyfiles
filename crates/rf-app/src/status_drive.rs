//! Idle status-bar drive capacity widget.
//!
//! Displays the active tab's volume free space, total capacity, and a compact usage progress bar
//! on the right side of the bottom status bar whenever the bar is idle (no active transfer strip,
//! search stage, or property scan occupying it) and has enough horizontal room.
//!
//! Disk queries run strictly off the UI thread (`cx.background_spawn`) with a short TTL cache and
//! an invalidation epoch bumped after file operations; local drives seed immediately from
//! `Places::drives` so there is no delay or flicker when switching tabs or folders.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::component::h_flex;
use gpui_kit::*;
use rf_core::format;
use rf_core::history::Location;
use rf_win::drives::Drive;

use crate::t;
use crate::theme::{self, Palette};
use crate::workspace::Workspace;

/// How long a volume's space reading is reused before refreshing in the background.
const CACHE_TTL: Duration = Duration::from_secs(15);
/// Minimum unused status-bar width (logical px) for the full layout: `(D:) 空闲 107 GB · 共 653 GB · 已用 [84%]`.
const FULL_MIN_W: f32 = 340.0;
/// Minimum unused status-bar width (logical px) for the compact layout: `(D:) 空闲 107 GB [84%]`.
const COMPACT_MIN_W: f32 = 200.0;
/// Usage progress bar dimensions (logical px).
const BAR_W: f32 = 72.0;
const BAR_H: f32 = 15.0;

/// Bumped whenever an in-app transfer, deletion, or archive rewrite finishes so cached space
/// figures refresh on the next status-bar render.
static EPOCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn invalidate() {
    EPOCH.fetch_add(1, Ordering::Relaxed);
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum VolumeKey {
    Drive(char),
    UncShare(PathBuf),
}

impl VolumeKey {
    pub(crate) fn badge(&self) -> String {
        match self {
            Self::Drive(c) => format!("({c}:)"),
            Self::UncShare(p) => format!("({})", p.display()),
        }
    }

    pub(crate) fn query_path(&self) -> PathBuf {
        match self {
            Self::Drive(c) => PathBuf::from(format!("{c}:\\")),
            Self::UncShare(p) => {
                let s = p.to_string_lossy();
                if s.ends_with('\\') {
                    p.clone()
                } else {
                    PathBuf::from(format!(r"{s}\"))
                }
            }
        }
    }

    pub(crate) fn disk_usage_root(&self) -> PathBuf {
        match self {
            Self::Drive(c) => PathBuf::from(format!("{c}:\\")),
            Self::UncShare(p) => p.clone(),
        }
    }
}

/// Extracts the volume (`D:` or `\\server\share`) for a filesystem path.
/// Returns `None` for FTP URLs, bare UNC server roots (`\\server`), and relative/non-volume paths.
pub(crate) fn volume_of_path(path: &Path) -> Option<VolumeKey> {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower_prefix = trimmed.get(..6).unwrap_or(trimmed);
    if lower_prefix.to_ascii_lowercase().starts_with("ftp://")
        || trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("ftps://"))
    {
        return None;
    }

    let normalized = if let Some(rest) = trimmed.strip_prefix(r"\\?\UNC\").or_else(|| trimmed.strip_prefix(r"\\?\unc\")) {
        format!(r"\\{rest}")
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        trimmed.to_string()
    };

    if let Some(rest) = normalized.strip_prefix(r"\\") {
        let mut parts = rest.split(['\\', '/']).filter(|s| !s.is_empty());
        let server = parts.next()?;
        let share = parts.next()?;
        return Some(VolumeKey::UncShare(PathBuf::from(format!(r"\\{server}\{share}"))));
    }

    let mut chars = normalized.chars();
    let letter = chars.next()?;
    let colon = chars.next()?;
    if letter.is_ascii_alphabetic() && colon == ':' {
        return Some(VolumeKey::Drive(letter.to_ascii_uppercase()));
    }
    None
}

fn volume_of_location(loc: &Location) -> Option<VolumeKey> {
    match loc {
        Location::Path(p) => volume_of_path(p),
        Location::Search { root, .. } if !root.as_os_str().is_empty() => volume_of_path(root),
        Location::DiskUsage(p) => volume_of_path(p),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriveBarLayout {
    Full,
    Compact,
}

/// Decides whether the idle drive indicator fits and which density tier to render.
pub(crate) fn choose_layout(free_room: f32, occupied: bool) -> Option<DriveBarLayout> {
    if occupied {
        return None;
    }
    if free_room >= FULL_MIN_W {
        Some(DriveBarLayout::Full)
    } else if free_room >= COMPACT_MIN_W {
        Some(DriveBarLayout::Compact)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct UsageStats {
    pub free: u64,
    pub used: u64,
    pub total: u64,
    pub used_pct: u8,
    pub used_ratio: f32,
}

pub(crate) fn usage_stats(free: u64, total: u64) -> Option<UsageStats> {
    if total == 0 {
        return None;
    }
    let free = free.min(total);
    let used = total - free;
    let ratio = (used as f64 / total as f64).clamp(0.0, 1.0);
    let used_pct = (ratio * 100.0).round().clamp(0.0, 100.0) as u8;
    Some(UsageStats {
        free,
        used,
        total,
        used_pct,
        used_ratio: ratio as f32,
    })
}

struct CachedSpace {
    space: Option<(u64, u64)>,
    fetched_at: Instant,
    epoch: u64,
}

#[derive(Default)]
pub(crate) struct StatusDriveState {
    cache: HashMap<VolumeKey, CachedSpace>,
    in_flight: HashSet<VolumeKey>,
}

impl StatusDriveState {
    pub(crate) fn finish_refresh(
        &mut self,
        key: VolumeKey,
        space: Option<(u64, u64)>,
        req_epoch: u64,
        cx: &mut Context<Workspace>,
    ) {
        self.in_flight.remove(&key);
        let prev = self.cache.get(&key).and_then(|c| c.space);
        self.cache.insert(
            key,
            CachedSpace {
                space,
                fetched_at: Instant::now(),
                epoch: req_epoch,
            },
        );
        if prev != space {
            cx.notify();
        }
    }

    fn resolve(
        &mut self,
        key: &VolumeKey,
        places_drives: &[Drive],
        cx: &mut Context<Workspace>,
    ) -> Option<(u64, u64)> {
        let now = Instant::now();
        let epoch = EPOCH.load(Ordering::Relaxed);
        let stale = match self.cache.get(key) {
            Some(c) => c.epoch != epoch || now.duration_since(c.fetched_at) >= CACHE_TTL,
            None => true,
        };
        if stale && self.in_flight.insert(key.clone()) {
            let k = key.clone();
            let query = k.query_path();
            let work = cx.background_spawn(async move { rf_win::drives::space_of(&query) });
            cx.spawn(async move |this, cx| {
                let res = work.await;
                let _ = this.update(cx, |ws, cx| {
                    ws.status_drive.finish_refresh(k, res, epoch, cx);
                });
            })
            .detach();
        }

        if let Some(c) = self.cache.get(key) {
            return c.space;
        }
        // First frame before background refresh returns: seed local drives from `Places::drives`.
        if let VolumeKey::Drive(letter) = key {
            return places_drives
                .iter()
                .find(|d| d.letter.eq_ignore_ascii_case(letter) && d.total > 0)
                .map(|d| (d.free, d.total));
        }
        None
    }

    /// Renders the drive space indicator when the status bar is idle and has enough room.
    pub(crate) fn render(
        &mut self,
        location: &Location,
        occupied: bool,
        free_room: f32,
        p: &Palette,
        places_drives: &[Drive],
        cx: &mut Context<Workspace>,
    ) -> Option<AnyElement> {
        let layout = choose_layout(free_room, occupied)?;
        let key = volume_of_location(location)?;
        let (free, total) = self.resolve(&key, places_drives, cx)?;
        let stats = usage_stats(free, total)?;
        let drive_meta = match &key {
            VolumeKey::Drive(c) => places_drives.iter().find(|d| d.letter.eq_ignore_ascii_case(c)),
            VolumeKey::UncShare(_) => None,
        };
        Some(render_pill(key, drive_meta, stats, layout, p, cx))
    }
}

fn hexa(c: u32, a: f32) -> Hsla {
    let mut h: Hsla = rgb(c).into();
    h.a = a;
    h
}

fn build_tooltip(key: &VolumeKey, drive_meta: Option<&Drive>, stats: &UsageStats) -> String {
    let mut header = match drive_meta {
        Some(d) if !d.label.is_empty() => format!("{} {}", d.label, key.badge()),
        _ => key.badge(),
    };
    if let Some(d) = drive_meta.filter(|d| !d.fs.is_empty()) {
        header.push_str(" · ");
        header.push_str(&d.fs);
    }
    format!(
        "{header} — {} {} · {} {} · {} {} ({}%) — {}",
        t!("Boş yer"),
        format::size(stats.free),
        t!("Kullanılan"),
        format::size(stats.used),
        t!("Toplam"),
        format::size(stats.total),
        stats.used_pct,
        t!("Disk kullanımını görmek için tıklayın"),
    )
}

fn render_pill(
    key: VolumeKey,
    drive_meta: Option<&Drive>,
    stats: UsageStats,
    layout: DriveBarLayout,
    p: &Palette,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let free_text = format::size(stats.free);
    let total_text = format::size(stats.total);
    let pct_text = format!("{}%", stats.used_pct);
    let tip = build_tooltip(&key, drive_meta, &stats);

    let free_color: Hsla = if stats.used_pct >= 95 {
        p.danger
    } else if p.dark {
        rgb(0x6CCB5F).into()
    } else {
        rgb(0x0F7B0F).into()
    };

    let bar_track_bg = if p.dark { hexa(0xFFFFFF, 0.08) } else { hexa(0x000000, 0.06) };
    let bar_border = if p.dark { hexa(0xFFFFFF, 0.18) } else { hexa(0x000000, 0.16) };
    let bar_fill_bg = if stats.used_pct >= 90 {
        if p.dark { hexa(0xE81123, 0.36) } else { hexa(0xC42B1C, 0.24) }
    } else if p.dark {
        hexa(0x7CCAF0, 0.38)
    } else {
        hexa(0x0078D4, 0.24)
    };
    let pct_color: Hsla = if stats.used_pct >= 80 {
        if p.dark { rgb(0xFF6B70).into() } else { rgb(0xC42B1C).into() }
    } else {
        p.text
    };

    let fill_w = (BAR_W * stats.used_ratio).round().clamp(0.0, BAR_W);
    let ws = cx.entity().downgrade();
    let root = key.disk_usage_root();

    let bar = div()
        .relative()
        .w(px(BAR_W))
        .h(px(BAR_H))
        .flex_shrink_0()
        .rounded(px(3.))
        .overflow_hidden()
        .bg(bar_track_bg)
        .border_1()
        .border_color(bar_border)
        .child(div().absolute().top_0().bottom_0().left_0().w(px(fill_w)).bg(bar_fill_bg))
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pct_color)
                .child(pct_text),
        );

    let mut pill = h_flex()
        .id("status-drive-space")
        .h(px(22.))
        .px_2()
        .gap(px(6.))
        .flex_shrink_0()
        .whitespace_nowrap()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .active(|s| s.bg(p.pressed))
        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
        .on_click(move |_, window, cx| {
            if let Some(ws) = ws.upgrade() {
                ws.update(cx, |ws, cx| {
                    ws.open_tab(Location::DiskUsage(root.clone()), window, cx);
                });
            }
        })
        .child(div().text_color(p.text).font_weight(FontWeight::MEDIUM).child(key.badge()))
        .child(
            h_flex()
                .gap(px(4.))
                .items_center()
                .child(div().w(px(5.)).h(px(5.)).rounded_full().bg(free_color))
                .child(
                    div()
                        .text_color(free_color)
                        .font_weight(FontWeight::MEDIUM)
                        .child(format!("{} {free_text}", t!("Boş yer"))),
                ),
        );

    if layout == DriveBarLayout::Full {
        pill = pill
            .child(div().text_color(p.text_tertiary).child("·"))
            .child(
                h_flex()
                    .gap(px(3.))
                    .items_center()
                    .child(div().text_color(p.text_secondary).child(t!("Toplam")))
                    .child(div().text_color(p.text).child(total_text)),
            )
            .child(div().text_color(p.text_tertiary).child("·"))
            .child(div().text_color(p.text_secondary).child(t!("Kullanılan")));
    }

    pill.child(bar).into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{choose_layout, usage_stats, volume_of_path, DriveBarLayout, VolumeKey, COMPACT_MIN_W, FULL_MIN_W};

    #[test]
    fn volume_of_path_parses_local_extended_and_unc_paths() {
        assert_eq!(volume_of_path(Path::new(r"d:\Code\rustyfiles")), Some(VolumeKey::Drive('D')));
        assert_eq!(volume_of_path(Path::new(r"C:")), Some(VolumeKey::Drive('C')));
        assert_eq!(volume_of_path(Path::new(r"\\?\E:\Videos\clip.mp4")), Some(VolumeKey::Drive('E')));
        assert_eq!(
            volume_of_path(Path::new(r"\\nas\media\movies")),
            Some(VolumeKey::UncShare(PathBuf::from(r"\\nas\media")))
        );
        assert_eq!(
            volume_of_path(Path::new(r"\\?\UNC\nas\media\sub")),
            Some(VolumeKey::UncShare(PathBuf::from(r"\\nas\media")))
        );
        assert_eq!(volume_of_path(Path::new(r"\\nas")), None);
        assert_eq!(volume_of_path(Path::new("ftp://example.com/pub")), None);
        assert_eq!(volume_of_path(Path::new("relative/path")), None);
        assert_eq!(volume_of_path(Path::new("")), None);
    }

    #[test]
    fn volume_key_formats_badge_and_query_path() {
        let d = VolumeKey::Drive('D');
        assert_eq!(d.badge(), "(D:)");
        assert_eq!(d.query_path(), PathBuf::from(r"D:\"));
        assert_eq!(d.disk_usage_root(), PathBuf::from(r"D:\"));

        let unc = VolumeKey::UncShare(PathBuf::from(r"\\nas\share"));
        assert_eq!(unc.badge(), r"(\\nas\share)");
        assert_eq!(unc.query_path(), PathBuf::from(r"\\nas\share\"));
        assert_eq!(unc.disk_usage_root(), PathBuf::from(r"\\nas\share"));
    }

    #[test]
    fn choose_layout_respects_occupied_and_room_thresholds() {
        assert_eq!(choose_layout(600.0, true), None);
        assert_eq!(choose_layout(400.0, false), Some(DriveBarLayout::Full));
        assert_eq!(choose_layout(FULL_MIN_W, false), Some(DriveBarLayout::Full));
        assert_eq!(choose_layout(260.0, false), Some(DriveBarLayout::Compact));
        assert_eq!(choose_layout(COMPACT_MIN_W, false), Some(DriveBarLayout::Compact));
        assert_eq!(choose_layout(150.0, false), None);
    }

    #[test]
    fn usage_stats_handles_bounds_and_rounding() {
        assert_eq!(usage_stats(0, 0), None);
        let s = usage_stats(107, 653).unwrap();
        assert_eq!(s.free, 107);
        assert_eq!(s.used, 546);
        assert_eq!(s.used_pct, 84);
        let full = usage_stats(0, 1000).unwrap();
        assert_eq!(full.used_pct, 100);
        let empty = usage_stats(1200, 1000).unwrap();
        assert_eq!(empty.free, 1000);
        assert_eq!(empty.used, 0);
        assert_eq!(empty.used_pct, 0);
    }
}
