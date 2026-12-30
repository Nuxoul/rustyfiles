//! Inline expandable folders in the Details view, after Directory Opus 13's Expandable Folders.
//!
//! Each folder row in Details view gets a chevron (`>` / `v`). Expanding a folder loads its children off the UI thread and splices
//! them directly below the folder, indented by depth (nested folders can be expanded recursively to arbitrary depth). Because
//! `FolderView::parent_of` and `path_of` resolve per-entry parents via `self.parents`, every existing operation — selection, copy,
//! cut, rename, delete, drag-and-drop, properties, Quick Look, Git status, tags, folder sizes, and sorting/filtering — works on
//! expanded items automatically.
//!
//! Invariant: root entries always live at `self.entries[0..root_len]`. Before any root rebuild, patch, or swap, `expand_strip_tail`
//! truncates materialized children back to `root_len` (saving selection/cursor/rename by full `PathBuf`), then `expand_materialize`
//! re-splices active branches into `self.entries`, `self.parents`, `self.visible`, and `self.rows`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::*;
use rf_core::entry::{Entry, Filter};
use rf_core::{Location, SortKey, SortSpec};

use super::{DirSize, FolderView, Row, ViewMode};

/// Indentation per nesting level in Details view (logical px).
pub(super) const INDENT_PX: f32 = 18.;
/// Width of the chevron slot next to each item's icon (logical px).
pub(super) const CHEVRON_SLOT_PX: f32 = 16.;
/// Guard against circular NTFS junctions / symlinks.
const MAX_DEPTH: u8 = 32;
/// Maximum number of active OS directory watchers held for expanded sub-folders.
const MAX_BRANCH_WATCHERS: usize = 16;
/// Maximum number of top-level folders expanded at once by "Expand all folders".
const MAX_EXPAND_ALL: usize = 128;

/// Normalized Windows path key (case-insensitive, trailing slash trimmed except for drive roots like `c:\`).
pub(super) fn norm_key(path: &Path) -> String {
    norm_str(&path.to_string_lossy())
}

fn norm_str(s: &str) -> String {
    let lower = s.to_lowercase();
    let trimmed = lower.trim_end_matches(['\\', '/']);
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        format!("{trimmed}\\")
    } else {
        trimmed.to_string()
    }
}

fn is_descendant_key(candidate: &str, ancestor: &str) -> bool {
    if ancestor.ends_with('\\') {
        candidate.len() > ancestor.len() && candidate.starts_with(ancestor)
    } else {
        candidate.len() > ancestor.len() && candidate.starts_with(ancestor) && candidate.as_bytes()[ancestor.len()] == b'\\'
    }
}

#[derive(Clone)]
enum Branch {
    Loading { dir: Arc<Path>, serial: u64, cancel: Arc<AtomicBool> },
    Loaded { dir: Arc<Path>, entries: Vec<Entry> },
}

struct BranchWatch {
    _watch: Option<rf_win::watch::DirWatch>,
    _task: Task<()>,
}

/// Focus, selection, and inline-rename state captured by full `PathBuf` before stripping materialized children.
pub(super) struct FocusSnapshot {
    selected: HashSet<String>,
    cursor: Option<String>,
    anchor: Option<String>,
    renaming: Option<String>,
}

#[derive(Default)]
pub(super) struct ExpandState {
    branches: HashMap<String, Branch>,
    /// Depth of each entry in `FolderView::entries` when materialized (`0` = root, `1` = child, ...). Empty otherwise.
    depths: Vec<u8>,
    /// Length of the root listing at the front of `FolderView::entries` while expanded children are materialized.
    root_len: Option<usize>,
    /// Bumped on every branch load or clear to discard stale async results.
    serial: u64,
    watchers: HashMap<String, BranchWatch>,
    /// Expanded folders to reopen after a manual F5 refresh.
    reopen: Vec<PathBuf>,
    /// Snapshot captured by `apply_patch` before stripping tail, consumed by `swap_in`.
    pending_restore: Option<FocusSnapshot>,
}

impl ExpandState {
    pub(super) fn is_empty(&self) -> bool {
        self.branches.is_empty()
    }

    pub(super) fn is_materialized(&self) -> bool {
        self.root_len.is_some()
    }

    pub(super) fn is_expanded(&self, path: &Path) -> bool {
        self.branches.contains_key(&norm_key(path))
    }

    pub(super) fn depth_of(&self, ei: u32) -> u8 {
        self.depths.get(ei as usize).copied().unwrap_or(0)
    }

    pub(super) fn max_depth(&self) -> u8 {
        self.depths.iter().copied().max().unwrap_or(0)
    }

    pub(super) fn expanded_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .branches
            .values()
            .map(|b| match b {
                Branch::Loading { dir, .. } | Branch::Loaded { dir, .. } => dir.to_path_buf(),
            })
            .collect();
        // Shorter paths (ancestors) first so F5 refresh expands parents cleanly alongside children.
        dirs.sort_by_key(|p| p.as_os_str().len());
        dirs
    }

    pub(super) fn set_reopen(&mut self, dirs: Vec<PathBuf>) {
        self.reopen = dirs;
    }

    fn cancel_all(&mut self) {
        self.serial += 1;
        for b in self.branches.values() {
            if let Branch::Loading { cancel, .. } = b {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        self.branches.clear();
        self.watchers.clear();
        self.depths.clear();
        self.root_len = None;
        self.pending_restore = None;
    }
}

struct Materialized {
    extra_entries: Vec<Entry>,
    extra_parents: Vec<Arc<Path>>,
    depths: Vec<u8>,
    visible: Vec<u32>,
    rows: Vec<Row>,
    row_of_vi: Vec<usize>,
}

/// Pure recursive materialization of expanded branches under `root_visible` (and `root_rows` when grouped).
fn materialize_branches(
    root_dir: &Path,
    root_entries: &[Entry],
    root_visible: &[u32],
    root_rows: &[Row],
    branches: &HashMap<String, Branch>,
    filter: &Filter,
    sort: SortSpec,
    dir_size_of: &impl Fn(&Path) -> Option<u64>,
) -> Materialized {
    let root_len = root_entries.len();
    let grouped = !root_rows.is_empty();
    let mut out = Materialized {
        extra_entries: Vec::new(),
        extra_parents: Vec::new(),
        depths: vec![0u8; root_len],
        visible: Vec::with_capacity(root_visible.len()),
        rows: if grouped { Vec::with_capacity(root_rows.len()) } else { Vec::new() },
        row_of_vi: if grouped { Vec::with_capacity(root_visible.len()) } else { Vec::new() },
    };
    let mut ancestors: Vec<String> = vec![norm_key(root_dir)];

    #[allow(clippy::too_many_arguments)]
    fn emit_children(
        parent_dir: &Path,
        depth: u8,
        grouped: bool,
        root_len: usize,
        branches: &HashMap<String, Branch>,
        filter: &Filter,
        sort: SortSpec,
        dir_size_of: &impl Fn(&Path) -> Option<u64>,
        ancestors: &mut Vec<String>,
        out: &mut Materialized,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let key = norm_key(parent_dir);
        if ancestors.iter().any(|a| a == &key) {
            return;
        }
        let Some(Branch::Loaded { dir, entries }) = branches.get(&key) else {
            return;
        };
        ancestors.push(key);
        let mut children: Vec<Entry> = entries
            .iter()
            .filter(|e| filter.accepts(e))
            .cloned()
            .collect();
        if sort.key == SortKey::Size {
            for e in &mut children {
                if e.is_dir() {
                    if let Some(sz) = dir_size_of(&dir.join(&*e.name)) {
                        e.size = sz;
                    }
                }
            }
        }
        children.sort_by(|a, b| sort.compare(a, b));
        for child in children {
            let is_dir = child.is_dir();
            let child_path = is_dir.then(|| dir.join(&*child.name));
            let child_ei = (root_len + out.extra_entries.len()) as u32;
            out.extra_entries.push(child);
            out.extra_parents.push(dir.clone());
            out.depths.push(depth);
            let child_vi = out.visible.len();
            out.visible.push(child_ei);
            if grouped {
                out.row_of_vi.push(out.rows.len());
                out.rows.push(Row::Item(child_vi));
            }
            if let Some(p) = child_path {
                emit_children(&p, depth + 1, grouped, root_len, branches, filter, sort, dir_size_of, ancestors, out);
            }
        }
        ancestors.pop();
    }

    if grouped {
        for r in root_rows {
            match r {
                Row::Header(label, n) => out.rows.push(Row::Header(label.clone(), *n)),
                Row::Item(old_vi) => {
                    let Some(&ei) = root_visible.get(*old_vi) else { continue };
                    let new_vi = out.visible.len();
                    out.visible.push(ei);
                    out.row_of_vi.push(out.rows.len());
                    out.rows.push(Row::Item(new_vi));
                    if let Some(e) = root_entries.get(ei as usize)
                        && e.is_dir()
                    {
                        let p = root_dir.join(&*e.name);
                        emit_children(&p, 1, true, root_len, branches, filter, sort, dir_size_of, &mut ancestors, &mut out);
                    }
                }
            }
        }
    } else {
        for &ei in root_visible {
            out.visible.push(ei);
            if let Some(e) = root_entries.get(ei as usize)
                && e.is_dir()
            {
                let p = root_dir.join(&*e.name);
                emit_children(&p, 1, false, root_len, branches, filter, sort, dir_size_of, &mut ancestors, &mut out);
            }
        }
    }
    out
}

impl FolderView {
    /// Whether this location supports inline expandable folders (real filesystem directory, not archive/FTP/virtual).
    pub(super) fn expandable_location(&self) -> bool {
        matches!(self.location(), Location::Path(p) if !rf_core::hyperdrive::is_cloud(p) && crate::archive_view::folder_has_size(p))
    }

    /// Whether expandable folder chevrons and inline trees are active right now in this pane.
    pub(super) fn expand_enabled(&self, cx: &App) -> bool {
        !self.flat_mode.is_active()
            && self.view_mode == ViewMode::Details
            && self.expandable_location()
            && cx.global::<crate::settings::Settings>().expandable_folders
    }

    /// Whether any expanded branch is currently open in this pane.
    pub(crate) fn has_expanded_folders(&self) -> bool {
        !self.expand.is_empty()
    }

    /// Whether the folder at `path` is currently expanded.
    pub(crate) fn is_folder_expanded(&self, path: &Path) -> bool {
        self.expand.is_expanded(path)
    }

    /// Whether the single selected item sits inside an expanded sub-folder (depth > 0).
    pub(crate) fn selected_is_nested(&self) -> bool {
        self.selected.len() == 1 && self.selected.iter().all(|&ei| self.expand.depth_of(ei) > 0)
    }

    /// Nesting depth of `ei` (`0` for root items, `1+` for items inside expanded sub-folders).
    pub(super) fn entry_depth(&self, ei: u32) -> u8 {
        self.expand.depth_of(ei)
    }

    /// Clears all expanded folders, watchers, and pending reopen list (called on folder navigation).
    pub(super) fn expand_clear(&mut self) {
        self.expand.cancel_all();
        self.expand.reopen.clear();
    }

    /// Captures selection, cursor, anchor, and rename target by full normalized path before stripping expanded tail entries.
    pub(super) fn expand_snapshot_focus(&self) -> FocusSnapshot {
        let key_of = |ei: u32| self.path_of(ei).map(|p| norm_key(&p));
        let selected = self.selected.iter().filter_map(|&ei| key_of(ei)).collect();
        let cursor = self.cursor.and_then(|vi| self.visible.get(vi)).and_then(|&ei| key_of(ei));
        let anchor = self.anchor.and_then(|vi| self.visible.get(vi)).and_then(|&ei| key_of(ei));
        let renaming = self.renaming.as_ref().and_then(|(ei, _)| key_of(*ei));
        FocusSnapshot { selected, cursor, anchor, renaming }
    }

    /// Restores selection, cursor, anchor, and inline-rename index after rematerialization.
    /// If `fallback_cursor` is given and the previous cursor disappeared (e.g. its parent was collapsed), focus moves there.
    pub(super) fn expand_restore_focus(&mut self, snap: FocusSnapshot, fallback_cursor: Option<&Path>) {
        let mut by_key: HashMap<String, (usize, u32)> = HashMap::with_capacity(self.visible.len());
        for (vi, &ei) in self.visible.iter().enumerate() {
            if let Some(p) = self.path_of(ei) {
                by_key.insert(norm_key(&p), (vi, ei));
            }
        }
        self.selected = snap.selected.iter().filter_map(|k| by_key.get(k).map(|&(_, ei)| ei)).collect();
        self.bump_selection();
        self.cursor = snap
            .cursor
            .as_deref()
            .and_then(|k| by_key.get(k).map(|&(vi, _)| vi))
            .or_else(|| fallback_cursor.and_then(|p| by_key.get(&norm_key(p)).map(|&(vi, _)| vi)));
        self.anchor = snap.anchor.as_deref().and_then(|k| by_key.get(k).map(|&(vi, _)| vi)).or(self.cursor);
        if let Some(rk) = snap.renaming {
            match by_key.get(&rk) {
                Some(&(_, ei)) => {
                    if let Some(r) = self.renaming.as_mut() {
                        r.0 = ei;
                    }
                }
                None => {
                    self.renaming = None;
                    self._rename_sub = None;
                }
            }
        }
    }

    /// Truncates any materialized expanded children from the tail of `self.entries` so `self.entries` holds root entries only.
    pub(super) fn expand_strip_tail(&mut self) {
        if let Some(root_len) = self.expand.root_len.take() {
            Arc::make_mut(&mut self.entries).truncate(root_len);
            self.parents.clear();
            self.expand.depths.clear();
        }
    }

    /// Called by `apply_patch` before it scans/replaces root entries: saves full-path focus and strips the expanded tail.
    pub(super) fn expand_before_root_patch(&mut self) {
        if self.expand.is_materialized() || !self.expand.is_empty() {
            self.expand.pending_restore = Some(self.expand_snapshot_focus());
            self.expand_strip_tail();
        }
    }

    /// Takes a snapshot saved by `expand_before_root_patch`, or snapshots now if called directly from `apply_soft`.
    pub(super) fn expand_take_swap_snapshot(&mut self) -> Option<FocusSnapshot> {
        if let Some(snap) = self.expand.pending_restore.take() {
            return Some(snap);
        }
        if self.expand.is_materialized() || !self.expand.is_empty() {
            let snap = self.expand_snapshot_focus();
            self.expand_strip_tail();
            return Some(snap);
        }
        None
    }

    /// Drops expanded branches whose top-level folder disappeared from the root listing.
    pub(super) fn expand_prune_missing_roots(&mut self) {
        if self.expand.is_empty() {
            return;
        }
        let Some(root_dir) = self.location().path() else {
            self.expand_clear();
            return;
        };
        let root_dirs: HashSet<String> = self
            .entries
            .iter()
            .filter(|e| e.is_dir())
            .map(|e| norm_key(&root_dir.join(&*e.name)))
            .collect();
        let drop_keys: Vec<String> = self
            .expand
            .branches
            .keys()
            .filter(|k| !root_dirs.iter().any(|rd| k.as_str() == rd.as_str() || is_descendant_key(k, rd)))
            .cloned()
            .collect();
        for k in drop_keys {
            if let Some(Branch::Loading { cancel, .. }) = self.expand.branches.remove(&k) {
                cancel.store(true, Ordering::Relaxed);
            }
            self.expand.watchers.remove(&k);
        }
    }

    /// Splices all loaded expanded branches into `self.entries`, `self.parents`, `self.visible`, and `self.rows`.
    /// Called at the end of `install_view` while `self.entries` contains root entries only.
    pub(super) fn expand_materialize(&mut self) {
        if self.view_mode != ViewMode::Details || !self.expandable_location() || self.expand.is_empty() {
            return;
        }
        let Some(root_dir) = self.location().path().map(Path::to_path_buf) else { return };
        let on_disk = false;
        let sizes = &self.folder_sizes;
        let dir_size_of = |p: &Path| -> Option<u64> {
            match sizes.get(p) {
                Some(DirSize::Done(s)) => Some(DirSize::bytes(*s, on_disk)),
                _ => None,
            }
        };
        let out = materialize_branches(&root_dir, &self.entries, &self.visible, &self.rows, &self.expand.branches, &self.filter, self.sort, &dir_size_of);
        if out.extra_entries.is_empty() {
            return;
        }
        let root_len = self.entries.len();
        let root_arc: Arc<Path> = Arc::from(root_dir.as_path());
        self.parents = vec![root_arc; root_len];
        self.parents.extend(out.extra_parents);
        Arc::make_mut(&mut self.entries).extend(out.extra_entries);
        self.expand.depths = out.depths;
        self.expand.root_len = Some(root_len);
        self.visible = out.visible;
        self.rows = out.rows;
        self.row_of_vi = out.row_of_vi;
        self.entries_gen += 1;
    }

    /// Re-expands folders remembered across a manual F5 refresh once the root listing completes.
    pub(super) fn expand_resume_reopen(&mut self, cx: &mut Context<Self>) {
        if self.expand.reopen.is_empty() {
            return;
        }
        let dirs = std::mem::take(&mut self.expand.reopen);
        if !self.expand_enabled(cx) {
            return;
        }
        for d in dirs {
            if d.is_dir() {
                self.expand_folder(d, cx);
            }
        }
    }

    /// Toggles expansion for the folder at entry index `ei`.
    pub(super) fn toggle_expand(&mut self, ei: u32, cx: &mut Context<Self>) {
        if !self.expand_enabled(cx) {
            return;
        }
        let Some(e) = self.entries.get(ei as usize) else { return };
        if !e.is_dir() {
            return;
        }
        let Some(path) = self.path_of(ei) else { return };
        self.toggle_expand_path(path, cx);
    }

    /// Toggles expansion for the folder at `path`.
    pub(crate) fn toggle_expand_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.expand_enabled(cx) {
            return;
        }
        if self.expand.is_expanded(&path) {
            self.collapse_folder(&path, cx);
        } else {
            self.expand_folder(path, cx);
        }
    }

    /// Expands `dir` inline by loading its entries in the background.
    pub(super) fn expand_folder(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if !self.expand_enabled(cx) {
            return;
        }
        let key = norm_key(&dir);
        if self.expand.branches.contains_key(&key) {
            return;
        }
        self.load_branch(dir, false, cx);
        cx.notify();
    }

    /// Collapses `dir` and any nested expanded branches inside it.
    pub(super) fn collapse_folder(&mut self, dir: &Path, cx: &mut Context<Self>) {
        let key = norm_key(dir);
        let to_remove: Vec<String> = self
            .expand
            .branches
            .keys()
            .filter(|k| k.as_str() == key.as_str() || is_descendant_key(k, &key))
            .cloned()
            .collect();
        if to_remove.is_empty() {
            return;
        }
        let snap = self.expand_snapshot_focus();
        for k in to_remove {
            if let Some(Branch::Loading { cancel, .. }) = self.expand.branches.remove(&k) {
                cancel.store(true, Ordering::Relaxed);
            }
            self.expand.watchers.remove(&k);
        }
        self.rebuild_visible_preserving(snap, Some(dir));
        cx.notify();
    }

    /// Collapses every expanded folder in this pane.
    pub(crate) fn collapse_all_folders(&mut self, cx: &mut Context<Self>) {
        if self.expand.is_empty() {
            return;
        }
        let snap = self.expand_snapshot_focus();
        self.expand.cancel_all();
        self.rebuild_visible_preserving(snap, None);
        cx.notify();
    }

    /// Expands all visible top-level folders (up to `MAX_EXPAND_ALL`), or collapses all if any are already expanded.
    pub(crate) fn toggle_expand_all_folders(&mut self, cx: &mut Context<Self>) {
        if !self.expand_enabled(cx) {
            return;
        }
        if !self.expand.is_empty() {
            self.collapse_all_folders(cx);
            return;
        }
        let dirs: Vec<PathBuf> = self
            .visible
            .iter()
            .filter(|&&ei| self.expand.depth_of(ei) == 0 && self.entries.get(ei as usize).is_some_and(Entry::is_dir))
            .filter_map(|&ei| self.path_of(ei))
            .take(MAX_EXPAND_ALL)
            .collect();
        for d in dirs {
            self.expand_folder(d, cx);
        }
    }

    /// Right arrow in Details view: expand a collapsed folder, or step into its first visible child if already expanded.
    pub(super) fn expand_key_right(&mut self, cx: &mut Context<Self>) {
        if !self.expand_enabled(cx) {
            return;
        }
        let Some(vi) = self.cursor else { return };
        let Some(&ei) = self.visible.get(vi) else { return };
        if !self.entries.get(ei as usize).is_some_and(Entry::is_dir) {
            return;
        }
        let Some(path) = self.path_of(ei) else { return };
        if self.expand.is_expanded(&path) {
            let depth = self.expand.depth_of(ei);
            if vi + 1 < self.visible.len() && self.expand.depth_of(self.visible[vi + 1]) > depth {
                self.select_only(vi + 1);
                let row = self.list_row(vi + 1);
                self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                cx.notify();
            }
        } else {
            self.expand_folder(path, cx);
        }
    }

    /// Left arrow in Details view: collapse an expanded folder, or jump up to the parent folder of a nested item.
    pub(super) fn expand_key_left(&mut self, cx: &mut Context<Self>) {
        if !self.expand_enabled(cx) {
            return;
        }
        let Some(vi) = self.cursor else { return };
        let Some(&ei) = self.visible.get(vi) else { return };
        if self.entries.get(ei as usize).is_some_and(Entry::is_dir)
            && let Some(path) = self.path_of(ei)
            && self.expand.is_expanded(&path)
        {
            self.collapse_folder(&path, cx);
            return;
        }
        let depth = self.expand.depth_of(ei);
        if depth > 0 {
            for pvi in (0..vi).rev() {
                if self.expand.depth_of(self.visible[pvi]) == depth - 1 {
                    self.select_only(pvi);
                    let row = self.list_row(pvi);
                    self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                    cx.notify();
                    break;
                }
            }
        }
    }

    /// Rebuilds visible rows while preserving selection/cursor/rename across expanded tree changes.
    fn rebuild_visible_preserving(&mut self, snap: FocusSnapshot, fallback_cursor: Option<&Path>) {
        self.rebuild_visible();
        self.expand_restore_focus(snap, fallback_cursor);
    }

    /// Loads (or reloads) a single expanded folder off the UI thread.
    fn load_branch(&mut self, dir: PathBuf, reload: bool, cx: &mut Context<Self>) {
        let key = norm_key(&dir);
        self.expand.serial += 1;
        let serial = self.expand.serial;
        let cancel = Arc::new(AtomicBool::new(false));
        let dir_arc: Arc<Path> = Arc::from(dir.as_path());
        if !reload {
            self.expand.branches.insert(key.clone(), Branch::Loading { dir: dir_arc.clone(), serial, cancel: cancel.clone() });
        }
        let view_gen = self.generation;
        let work_dir = dir.clone();
        let work = cx.background_spawn(async move {
            let mut entries = Vec::new();
            let res = rf_win::list_dir(&work_dir, 1024, &|| cancel.load(Ordering::Relaxed), &mut |b| entries.extend(b));
            res.map(|_| entries)
        });
        cx.spawn(async move |this, cx| {
            let res = work.await;
            let _ = this.update(cx, |v, cx| {
                if v.generation != view_gen || !v.expand.branches.contains_key(&key) {
                    return;
                }
                if !reload
                    && !matches!(v.expand.branches.get(&key), Some(Branch::Loading { serial: s, .. }) if *s == serial)
                {
                    return;
                }
                match res {
                    Ok(entries) => {
                        let snap = v.expand_snapshot_focus();
                        v.expand.branches.insert(key.clone(), Branch::Loaded { dir: dir_arc, entries });
                        v.start_branch_watch(key, dir, cx);
                        v.rebuild_visible_preserving(snap, None);
                        v.refresh_overlays_soon(cx);
                        cx.notify();
                    }
                    Err(_) => {
                        // Folder became inaccessible or was removed: collapse cleanly.
                        let snap = v.expand_snapshot_focus();
                        v.expand.branches.remove(&key);
                        v.expand.watchers.remove(&key);
                        v.rebuild_visible_preserving(snap, None);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn start_branch_watch(&mut self, key: String, dir: PathBuf, cx: &mut Context<Self>) {
        if self.expand.watchers.contains_key(&key) || self.expand.watchers.len() >= MAX_BRANCH_WATCHERS {
            return;
        }
        let (tx, mut rx) = mpsc::unbounded::<()>();
        let watch_dir = dir.clone();
        let setup = cx.background_spawn(async move {
            rf_win::watch::watch_dir_changes(&watch_dir, std::time::Duration::from_millis(200), move |_| {
                let _ = tx.unbounded_send(());
            })
            .ok()
        });
        let view_gen = self.generation;
        let k2 = key.clone();
        let task = cx.spawn(async move |this, cx| {
            let Some(w) = setup.await else { return };
            let keep = this
                .update(cx, |v, _| {
                    if v.generation == view_gen && v.expand.branches.contains_key(&k2) {
                        if let Some(slot) = v.expand.watchers.get_mut(&k2) {
                            slot._watch = Some(w);
                            return true;
                        }
                    }
                    false
                })
                .unwrap_or(false);
            if !keep {
                return;
            }
            while rx.next().await.is_some() {
                let ok = this
                    .update(cx, |v, cx| {
                        if v.generation == view_gen && v.expand.branches.contains_key(&k2) {
                            v.load_branch(dir.clone(), true, cx);
                        }
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        });
        self.expand.watchers.insert(key, BranchWatch { _watch: None, _task: task });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use rf_core::entry::{Entry, EntryKind, Filter};
    use rf_core::{SortDir, SortKey, SortSpec};

    use super::{Branch, Row, is_descendant_key, materialize_branches, norm_key};

    fn entry(name: &str, dir: bool, size: u64) -> Entry {
        let kind = if dir { EntryKind::Dir } else { EntryKind::File };
        let attrs = if dir { rf_core::attrs::DIRECTORY } else { 0 };
        Entry::new(name, kind, size, 0, 0, attrs)
    }

    fn loaded(dir: &str, entries: Vec<Entry>) -> (String, Branch) {
        let p = PathBuf::from(dir);
        (norm_key(&p), Branch::Loaded { dir: Arc::from(p.as_path()), entries })
    }

    #[test]
    fn norm_key_and_descendant_handle_windows_case_and_roots() {
        assert_eq!(norm_key(Path::new(r"D:\Code\Graphy\")), r"d:\code\graphy");
        assert_eq!(norm_key(Path::new(r"C:\")), r"c:\");
        assert!(is_descendant_key(r"d:\code\graphy\textures", r"d:\code\graphy"));
        assert!(!is_descendant_key(r"d:\code\graphy2", r"d:\code\graphy"));
        assert!(is_descendant_key(r"c:\users", r"c:\"));
    }

    #[test]
    fn materialize_splices_nested_branches_in_sorted_order_with_depths() {
        let root = Path::new(r"D:\Code");
        let root_entries = vec![entry("alpha", true, 0), entry("graphy", true, 0), entry("notes.txt", false, 10)];
        let root_visible = vec![0, 1, 2];
        let mut branches = HashMap::new();
        let (k1, b1) = loaded(r"D:\Code\graphy", vec![entry("README.md", false, 20), entry("Textures", true, 0), entry("Editor", true, 0)]);
        let (k2, b2) = loaded(r"D:\Code\graphy\Textures", vec![entry("logo.png", false, 500)]);
        branches.insert(k1, b1);
        branches.insert(k2, b2);

        let sort = SortSpec { key: SortKey::Name, dir: SortDir::Asc, dirs_first: true, files_first: false };
        let filter = Filter::default();
        let out = materialize_branches(root, &root_entries, &root_visible, &[], &branches, &filter, sort, &|_| None);

        let all_entries: Vec<&Entry> = root_entries.iter().chain(out.extra_entries.iter()).collect();
        let names_and_depths: Vec<(&str, u8)> = out.visible.iter().map(|&ei| (&*all_entries[ei as usize].name, out.depths[ei as usize])).collect();
        assert_eq!(
            names_and_depths,
            vec![
                ("alpha", 0),
                ("graphy", 0),
                ("Editor", 1),
                ("Textures", 1),
                ("logo.png", 2),
                ("README.md", 1),
                ("notes.txt", 0),
            ]
        );
        // Check parents of extra entries
        assert_eq!(out.extra_parents[0].as_ref(), Path::new(r"D:\Code\graphy")); // Editor
        assert_eq!(out.extra_parents[1].as_ref(), Path::new(r"D:\Code\graphy")); // Textures
        assert_eq!(out.extra_parents[2].as_ref(), Path::new(r"D:\Code\graphy\Textures")); // logo.png
        assert_eq!(out.extra_parents[3].as_ref(), Path::new(r"D:\Code\graphy")); // README.md
    }

    #[test]
    fn materialize_works_with_grouped_rows() {
        let root = Path::new(r"D:\Code");
        let root_entries = vec![entry("graphy", true, 0), entry("a.txt", false, 5)];
        let root_visible = vec![0, 1];
        let root_rows = vec![Row::Header("Folders".into(), 1), Row::Item(0), Row::Header("Files".into(), 1), Row::Item(1)];
        let mut branches = HashMap::new();
        let (k, b) = loaded(r"D:\Code\graphy", vec![entry("README.md", false, 20)]);
        branches.insert(k, b);

        let out = materialize_branches(root, &root_entries, &root_visible, &root_rows, &branches, &Filter::default(), SortSpec::default(), &|_| None);
        assert_eq!(out.visible.len(), 3);
        assert_eq!(out.rows.len(), 5);
        assert_eq!(out.row_of_vi, vec![1, 2, 4]);
    }

    #[test]
    fn materialize_respects_filter_and_prevents_cycles() {
        let root = Path::new(r"D:\Code");
        let root_entries = vec![entry("sub", true, 0)];
        let root_visible = vec![0];
        let mut hidden = entry(".secret", false, 1);
        hidden.attrs = rf_core::attrs::HIDDEN;
        let visible_file = entry("ok.txt", false, 2);
        let mut branches = HashMap::new();
        let (k, b) = loaded(r"D:\Code\sub", vec![hidden, visible_file]);
        branches.insert(k, b);

        let filter = Filter { show_hidden: false, ..Filter::default() };
        let out = materialize_branches(root, &root_entries, &root_visible, &[], &branches, &filter, SortSpec::default(), &|_| None);
        assert_eq!(out.extra_entries.len(), 1);
        assert_eq!(&*out.extra_entries[0].name, "ok.txt");
    }
}
