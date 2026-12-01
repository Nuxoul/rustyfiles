//! Pure helpers for DOpus-style tab locking/colors, address-bar ghost crumbs,
//! dual-pane Navigation Lock mirroring, and inline rename selection cycling.

use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use rf_core::history::Location;

/// Preset tab colors (name key for `i18n::td`, RGB hex).
pub const TAB_COLORS: &[(&str, u32)] = &[
    ("Kırmızı", 0xE04F5F),
    ("Turuncu", 0xE68A2E),
    ("Sarı", 0xD9A91A),
    ("Yeşil", 0x2EA043),
    ("Mavi", 0x2D8CFF),
    ("Mor", 0x9B59B6),
];

/// Case-insensitive Windows path comparison ignoring trailing separators (except drive root).
pub fn same_path_ci(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy();
        let trimmed = s.trim_end_matches(['\\', '/']);
        if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
            format!("{trimmed}\\").to_ascii_lowercase()
        } else if trimmed.is_empty() {
            s.to_ascii_lowercase()
        } else {
            trimmed.to_ascii_lowercase()
        }
    };
    norm(a) == norm(b)
}

/// If `descendant` is strictly inside `ancestor` (case-insensitive), returns the relative suffix.
pub fn relative_subpath_ci(ancestor: &Path, descendant: &Path) -> Option<PathBuf> {
    let anc: Vec<Component<'_>> = ancestor.components().collect();
    let des: Vec<Component<'_>> = descendant.components().collect();
    if des.len() <= anc.len() || anc.is_empty() {
        return None;
    }
    for (a, d) in anc.iter().zip(des.iter()) {
        let sa = a.as_os_str().to_string_lossy();
        let sd = d.as_os_str().to_string_lossy();
        if !sa.eq_ignore_ascii_case(&sd) {
            return None;
        }
    }
    let mut rel = PathBuf::new();
    for c in &des[anc.len()..] {
        rel.push(c.as_os_str());
    }
    (!rel.as_os_str().is_empty()).then_some(rel)
}

/// Updates a pane's ghost-crumb trail after navigating from `from` to `to`.
///
/// - Stepping up to an ancestor remembers the deepest folder just left (preserving an even
///   deeper existing ghost trail if the user steps up multiple times).
/// - Stepping back down along the existing ghost trail keeps the remaining deeper trail.
/// - Reaching the trail's tip or jumping to an unrelated branch clears the trail.
pub fn update_ghost_trail(current: Option<PathBuf>, from: &Location, to: &Location) -> Option<PathBuf> {
    let Some(to_p) = to.path() else {
        return None;
    };
    if let Some(ref trail) = current {
        if same_path_ci(to_p, trail) {
            return None;
        }
        if relative_subpath_ci(to_p, trail).is_some() {
            // Still an ancestor of the remembered deeper trail (moved up further, or stepped
            // partially back down the ghost path).
            return current;
        }
    }
    if let Some(from_p) = from.path() {
        if relative_subpath_ci(to_p, from_p).is_some() {
            return Some(from_p.to_path_buf());
        }
    }
    None
}

/// Builds the trailing ghost breadcrumb segments beyond `current` toward `trail`.
pub fn ghost_segments(current: &Path, trail: &Path, real_names: bool) -> Vec<(String, PathBuf)> {
    let Some(rel) = relative_subpath_ci(current, trail) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut acc = current.to_path_buf();
    for comp in rel.components() {
        if let Component::Normal(name) = comp {
            acc = acc.join(name);
            let label = if real_names {
                name.to_string_lossy().into_owned()
            } else {
                rf_win::localized::label_if_known(&acc)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| name.to_string_lossy().into_owned())
            };
            out.push((label, acc.clone()));
        }
    }
    out
}

/// Result of attempting to mirror a pane's navigation onto the partner pane under Navigation Lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavLockStep {
    /// Navigate partner pane to this path.
    Go(PathBuf),
    /// Relative move was recognized, but the mirrored folder does not exist in the partner pane.
    OutOfSync,
    /// Unrelated jump (e.g. different drive or non-filesystem location); do not touch partner.
    Ignore,
}

/// Computes the mirrored partner directory for a Navigation Lock move from `from` to `to`,
/// given the partner pane's current directory `other` and an existence predicate `is_dir`.
pub fn nav_lock_step<F>(from: &Location, to: &Location, other: &Location, is_dir: F) -> NavLockStep
where
    F: Fn(&Path) -> bool,
{
    let (Some(from_p), Some(to_p), Some(other_p)) = (from.path(), to.path(), other.path()) else {
        return NavLockStep::Ignore;
    };
    if same_path_ci(from_p, to_p) {
        return NavLockStep::Ignore;
    }
    // Moved down into a child (or deeper descendant) subfolder.
    if let Some(rel) = relative_subpath_ci(from_p, to_p) {
        let candidate = other_p.join(rel);
        return if is_dir(&candidate) { NavLockStep::Go(candidate) } else { NavLockStep::OutOfSync };
    }
    // Moved up one or more ancestor levels.
    if let Some(rel) = relative_subpath_ci(to_p, from_p) {
        let levels = rel.components().filter(|c| matches!(c, Component::Normal(_))).count();
        if levels == 0 {
            return NavLockStep::Ignore;
        }
        let mut target = other_p.to_path_buf();
        for _ in 0..levels {
            let Some(parent) = target.parent() else {
                return NavLockStep::OutOfSync;
            };
            target = parent.to_path_buf();
        }
        return if is_dir(&target) { NavLockStep::Go(target) } else { NavLockStep::OutOfSync };
    }
    NavLockStep::Ignore
}

/// DOpus 13 inline rename F2 selection cycling:
/// For a file with an extension (`stem.ext`), cycles `stem -> ext -> full -> stem`.
/// For folders or extensionless files (including leading-dot dotfiles like `.gitignore`),
/// selects the full text.
pub fn next_rename_selection(text: &str, is_dir: bool, current: Range<usize>) -> Range<usize> {
    let len = text.len();
    if is_dir || len == 0 {
        return 0..len;
    }
    let Some(dot) = text.rfind('.') else {
        return 0..len;
    };
    // Dotfile (".gitignore") or trailing dot ("foo.") has no separate stem+ext pair.
    if dot == 0 || dot + 1 >= len {
        return 0..len;
    }
    let stem = 0..dot;
    let ext = (dot + 1)..len;
    let full = 0..len;
    if current == stem {
        ext
    } else if current == ext {
        full
    } else {
        stem
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghost_trail_tracks_up_and_partial_return() {
        let a = Location::Path(PathBuf::from(r"D:\Code\rustyfiles\crates\rf-app"));
        let b = Location::Path(PathBuf::from(r"D:\Code\rustyfiles\crates"));
        let c = Location::Path(PathBuf::from(r"D:\Code\rustyfiles"));
        let x = Location::Path(PathBuf::from(r"D:\Other"));

        // Step up once: remembers deepest folder.
        let t1 = update_ghost_trail(None, &a, &b);
        assert_eq!(t1, Some(PathBuf::from(r"D:\Code\rustyfiles\crates\rf-app")));

        // Step up again: keeps the deepest trail (rf-app), not truncated to crates.
        let t2 = update_ghost_trail(t1, &b, &c);
        assert_eq!(t2, Some(PathBuf::from(r"D:\Code\rustyfiles\crates\rf-app")));

        // Ghost segments from c to trail: ["crates", "rf-app"].
        let segs = ghost_segments(Path::new(r"D:\Code\rustyfiles"), t2.as_ref().unwrap(), true);
        assert_eq!(
            segs,
            vec![
                ("crates".into(), PathBuf::from(r"D:\Code\rustyfiles\crates")),
                ("rf-app".into(), PathBuf::from(r"D:\Code\rustyfiles\crates\rf-app")),
            ]
        );

        // Click intermediate ghost crumb (b): trail stays intact for remaining "rf-app".
        let t3 = update_ghost_trail(t2, &c, &b);
        assert_eq!(t3, Some(PathBuf::from(r"D:\Code\rustyfiles\crates\rf-app")));

        // Click final ghost crumb (a): reached tip -> clears.
        let t4 = update_ghost_trail(t3.clone(), &b, &a);
        assert_eq!(t4, None);

        // Jump to unrelated folder -> clears.
        let t5 = update_ghost_trail(t3, &b, &x);
        assert_eq!(t5, None);
    }

    #[test]
    fn nav_lock_mirrors_down_and_up() {
        let left_root = Location::Path(PathBuf::from(r"C:\proj_a"));
        let left_sub = Location::Path(PathBuf::from(r"C:\proj_a\src\ui"));
        let right_root = Location::Path(PathBuf::from(r"D:\proj_b"));
        let right_sub = Location::Path(PathBuf::from(r"D:\proj_b\src\ui"));

        // Downward match exists.
        let step = nav_lock_step(&left_root, &left_sub, &right_root, |p| same_path_ci(p, Path::new(r"D:\proj_b\src\ui")));
        assert_eq!(step, NavLockStep::Go(PathBuf::from(r"D:\proj_b\src\ui")));

        // Downward match missing -> OutOfSync.
        let step = nav_lock_step(&left_root, &left_sub, &right_root, |_| false);
        assert_eq!(step, NavLockStep::OutOfSync);

        // Upward 2 levels.
        let step = nav_lock_step(&left_sub, &left_root, &right_sub, |p| same_path_ci(p, Path::new(r"D:\proj_b")));
        assert_eq!(step, NavLockStep::Go(PathBuf::from(r"D:\proj_b")));

        // Unrelated jump -> Ignore.
        let other_drive = Location::Path(PathBuf::from(r"E:\Docs"));
        let step = nav_lock_step(&left_root, &other_drive, &right_root, |_| true);
        assert_eq!(step, NavLockStep::Ignore);
    }

    #[test]
    fn rename_f2_cycles_stem_ext_full() {
        let name = "report.final.pdf";
        // Dot is at byte 12 ("report.final" = 0..12, "pdf" = 13..16, full = 0..16)
        assert_eq!(next_rename_selection(name, false, 0..12), 13..16);
        assert_eq!(next_rename_selection(name, false, 13..16), 0..16);
        assert_eq!(next_rename_selection(name, false, 0..16), 0..12);
        // Arbitrary caret jumps to stem first.
        assert_eq!(next_rename_selection(name, false, 5..5), 0..12);
        // Folder or dotfile always selects full name.
        assert_eq!(next_rename_selection("v1.2.3", true, 0..4), 0..6);
        assert_eq!(next_rename_selection(".gitignore", false, 0..10), 0..10);
        // Unicode filename.
        let zh = "报告文档.docx";
        let dot = zh.rfind('.').unwrap();
        assert_eq!(next_rename_selection(zh, false, 0..dot), (dot + 1)..zh.len());
        assert_eq!(next_rename_selection(zh, false, (dot + 1)..zh.len()), 0..zh.len());
    }
}
