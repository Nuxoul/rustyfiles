//! DOpus 13 Flat View (recursive mixed / files-only listing) and relative size bar helpers.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rf_core::entry::Entry;

/// Maximum folder nesting depth walked in Flat View (guards against pathological trees).
const MAX_DEPTH: u8 = 32;
/// Soft entry cap so accidentally activating Flat View on `C:\` stays responsive.
pub const MAX_FLAT_ENTRIES: usize = 100_000;
/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT` (symlinks / NTFS junctions).
const ATTR_REPARSE: u32 = 0x0400;

/// Flat View display mode for a `FolderView`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlatViewMode {
    #[default]
    Off,
    /// Show files and subfolders from every level below the current folder.
    Mixed,
    /// Show only files from every level below the current folder (omit folder rows).
    FilesOnly,
}

impl FlatViewMode {
    pub fn is_active(self) -> bool {
        self != Self::Off
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::Off => Self::Mixed,
            Self::Mixed => Self::FilesOnly,
            Self::FilesOnly => Self::Off,
        }
    }
}

/// Recursively walks `root` breadth-first and streams `(entries, parents)` batches.
pub fn walk_flat(
    root: &Path,
    mode: FlatViewMode,
    show_hidden: bool,
    cancel: &AtomicBool,
    on_batch: &mut impl FnMut(Vec<Entry>, Vec<Arc<Path>>),
) -> Result<usize, String> {
    if !mode.is_active() {
        return Ok(0);
    }
    let mut queue: VecDeque<(PathBuf, u8)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0));
    let mut total = 0usize;
    let mut out_e: Vec<Entry> = Vec::with_capacity(512);
    let mut out_p: Vec<Arc<Path>> = Vec::with_capacity(512);
    let mut root_err: Option<String> = None;

    while let Some((dir, depth)) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            return Err("İptal edildi".into());
        }
        if total >= MAX_FLAT_ENTRIES {
            break;
        }
        let parent_arc: Arc<Path> = dir.as_path().into();
        let mut subdirs: Vec<PathBuf> = Vec::new();
        let res = rf_win::list_dir(&dir, 512, &|| cancel.load(Ordering::Relaxed), &mut |batch| {
            for e in batch {
                if total >= MAX_FLAT_ENTRIES {
                    break;
                }
                let is_dir = e.is_dir();
                let hidden = e.is_hidden();
                if is_dir && depth < MAX_DEPTH && (e.attrs & ATTR_REPARSE == 0) && (show_hidden || !hidden) {
                    subdirs.push(dir.join(&*e.name));
                }
                if is_dir && mode == FlatViewMode::FilesOnly {
                    continue;
                }
                out_e.push(e);
                out_p.push(parent_arc.clone());
                total += 1;
                if out_e.len() >= 512 {
                    on_batch(std::mem::take(&mut out_e), std::mem::take(&mut out_p));
                }
            }
        });
        if let Err(e) = res {
            if depth == 0 {
                root_err = Some(e.to_string());
            }
            continue;
        }
        for sub in subdirs {
            queue.push_back((sub, depth + 1));
        }
    }
    if !out_e.is_empty() {
        on_batch(out_e, out_p);
    }
    if total == 0 {
        if let Some(e) = root_err {
            return Err(e);
        }
    }
    Ok(total)
}

/// Formats `parent` relative to the Flat View `root` for the Location column.
/// Items directly in `root` return `"."`; nested items return e.g. `crates\rf-app`.
pub fn relative_location(root: &Path, parent: &Path) -> String {
    if crate::tab_extras::same_path_ci(root, parent) {
        return ".".to_string();
    }
    if let Some(rel) = crate::tab_extras::relative_subpath_ci(root, parent) {
        return rel.to_string_lossy().into_owned();
    }
    parent.to_string_lossy().into_owned()
}

/// Proportional width `[0.0, 1.0]` for the Details Size column relative bar.
pub fn size_bar_ratio(size: u64, max_size: u64) -> f32 {
    if size == 0 || max_size == 0 {
        return 0.0;
    }
    (size as f64 / max_size as f64).clamp(0.02, 1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_mode_cycle_and_relative_location() {
        assert_eq!(FlatViewMode::Off.cycle(), FlatViewMode::Mixed);
        assert_eq!(FlatViewMode::Mixed.cycle(), FlatViewMode::FilesOnly);
        assert_eq!(FlatViewMode::FilesOnly.cycle(), FlatViewMode::Off);

        let root = Path::new(r"D:\Code\rustyfiles");
        assert_eq!(relative_location(root, Path::new(r"d:\code\rustyfiles\")), ".");
        assert_eq!(relative_location(root, Path::new(r"D:\Code\rustyfiles\crates\rf-app")), r"crates\rf-app");
        assert_eq!(relative_location(root, Path::new(r"C:\Other")), r"C:\Other");
    }

    #[test]
    fn size_bar_ratios_clamped_sensibly() {
        assert_eq!(size_bar_ratio(0, 1000), 0.0);
        assert_eq!(size_bar_ratio(500, 0), 0.0);
        assert!((size_bar_ratio(500, 1000) - 0.5).abs() < 1e-5);
        assert_eq!(size_bar_ratio(1, 1_000_000), 0.02);
        assert_eq!(size_bar_ratio(2000, 1000), 1.0);
    }

    #[test]
    fn walk_flat_lists_mixed_and_files_only() {
        let dir = std::env::temp_dir().join(format!("rf-flat-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub\\deep")).unwrap();
        std::fs::write(dir.join("root.txt"), b"a").unwrap();
        std::fs::write(dir.join("sub\\mid.txt"), b"bb").unwrap();
        std::fs::write(dir.join("sub\\deep\\leaf.txt"), b"ccc").unwrap();

        let cancel = AtomicBool::new(false);
        let mut mixed_names = Vec::new();
        walk_flat(&dir, FlatViewMode::Mixed, true, &cancel, &mut |es, _| {
            mixed_names.extend(es.into_iter().map(|e| e.name.to_string()));
        })
        .unwrap();
        assert!(mixed_names.contains(&"sub".to_string()));
        assert!(mixed_names.contains(&"deep".to_string()));
        assert!(mixed_names.contains(&"leaf.txt".to_string()));

        let mut files_only = Vec::new();
        walk_flat(&dir, FlatViewMode::FilesOnly, true, &cancel, &mut |es, _| {
            files_only.extend(es.into_iter().map(|e| e.name.to_string()));
        })
        .unwrap();
        files_only.sort();
        assert_eq!(files_only, vec!["leaf.txt", "mid.txt", "root.txt"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
