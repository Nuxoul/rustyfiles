//! DOpus 13 style Folder Compare & Synchronize overlay tool (`SyncTool`).
//!
//! Compares a Source and Destination folder off the UI thread (by Date+Size, Size only, or
//! SHA-256 content hash), previews every difference with per-row checkboxes and filters, and
//! executes One-way Update / One-way Mirror (deleting extras to Recycle Bin) / Two-way Sync
//! through the Status Center.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::format;
use sha2::{Digest, Sha256};
use windows::Win32::Foundation::HWND;

use crate::t;
use crate::theme::{self, Palette};

/// Timestamp tolerance in milliseconds (2 seconds, accommodating FAT/SMB rounding).
const TIME_TOLERANCE_MS: i64 = 2_000;
const ATTR_REPARSE: u32 = 0x0400;
const MAX_SCAN_DEPTH: u8 = 32;

pub enum SyncToolEvent {
    Close,
    Synced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncDirection {
    /// Copy new/newer files from Source -> Destination; never delete extras in Destination.
    OneWayUpdate,
    /// Mirror Source -> Destination: copy new/newer files AND move Destination-only files to Recycle Bin.
    OneWayMirror,
    /// Copy newer/missing files in both directions.
    TwoWay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareBy {
    DateAndSize,
    SizeOnly,
    ContentHash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    OnlySource,
    SourceNewer,
    DestNewer,
    OnlyDest,
    Different,
    Identical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncAction {
    CopyToDest,
    CopyToSource,
    RecycleDest,
    Skip,
}

#[derive(Clone, Debug)]
pub struct DiffRow {
    pub rel_path: PathBuf,
    pub rel_display: String,
    pub src_size: Option<u64>,
    pub dst_size: Option<u64>,
    pub src_ms: Option<i64>,
    pub dst_ms: Option<i64>,
    pub kind: DiffKind,
    pub action: SyncAction,
    pub checked: bool,
}

#[derive(Clone, Copy, Debug)]
struct FileMeta {
    size: u64,
    modified_ms: i64,
}

fn collect_files(root: &Path, include_subdirs: bool, cancel: &AtomicBool, scanned: &AtomicUsize) -> Result<HashMap<String, (PathBuf, FileMeta)>, String> {
    let mut map = HashMap::new();
    let mut queue = VecDeque::new();
    queue.push_back((PathBuf::new(), 0u8));

    while let Some((rel_dir, depth)) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            return Err("İptal edildi".into());
        }
        let abs_dir = if rel_dir.as_os_str().is_empty() { root.to_path_buf() } else { root.join(&rel_dir) };
        let res = rf_win::list_dir(&abs_dir, 512, &|| cancel.load(Ordering::Relaxed), &mut |batch| {
            for e in batch {
                let child_rel = if rel_dir.as_os_str().is_empty() {
                    PathBuf::from(&*e.name)
                } else {
                    rel_dir.join(&*e.name)
                };
                if e.is_dir() {
                    if include_subdirs && depth < MAX_SCAN_DEPTH && (e.attrs & ATTR_REPARSE == 0) {
                        queue.push_back((child_rel, depth + 1));
                    }
                } else {
                    let key = child_rel.to_string_lossy().to_lowercase();
                    map.insert(key, (child_rel, FileMeta { size: e.size, modified_ms: e.modified_ms }));
                    scanned.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        if let Err(e) = res && depth == 0 {
            return Err(e.to_string());
        }
    }
    Ok(map)
}

fn sha256_file(path: &Path, cancel: &AtomicBool) -> std::io::Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

pub fn default_action(kind: DiffKind, dir: SyncDirection) -> SyncAction {
    match (kind, dir) {
        (DiffKind::Identical, _) => SyncAction::Skip,
        (DiffKind::OnlySource | DiffKind::SourceNewer | DiffKind::Different, _) => SyncAction::CopyToDest,
        (DiffKind::DestNewer, SyncDirection::TwoWay) => SyncAction::CopyToSource,
        (DiffKind::DestNewer, SyncDirection::OneWayMirror) => SyncAction::CopyToDest,
        (DiffKind::DestNewer, SyncDirection::OneWayUpdate) => SyncAction::Skip,
        (DiffKind::OnlyDest, SyncDirection::OneWayMirror) => SyncAction::RecycleDest,
        (DiffKind::OnlyDest, SyncDirection::TwoWay) => SyncAction::CopyToSource,
        (DiffKind::OnlyDest, SyncDirection::OneWayUpdate) => SyncAction::Skip,
    }
}

/// Scans `src` and `dst` and returns sorted diff rows.
pub fn scan_and_compare(
    src: &Path,
    dst: &Path,
    include_subdirs: bool,
    compare_by: CompareBy,
    direction: SyncDirection,
    cancel: &AtomicBool,
    scanned: &AtomicUsize,
) -> Result<Vec<DiffRow>, String> {
    if !src.is_dir() || !dst.is_dir() {
        return Err("Geçerli kaynak ve hedef klasör seçin.".into());
    }
    let src_map = collect_files(src, include_subdirs, cancel, scanned)?;
    let dst_map = collect_files(dst, include_subdirs, cancel, scanned)?;

    let mut rows = Vec::with_capacity(src_map.len() + dst_map.len() / 2);
    for (key, (rel, sm)) in &src_map {
        if cancel.load(Ordering::Relaxed) {
            return Err("İptal edildi".into());
        }
        let (kind, dm) = match dst_map.get(key) {
            None => (DiffKind::OnlySource, None),
            Some((_, dm)) => {
                let kind = match compare_by {
                    CompareBy::SizeOnly => {
                        if sm.size == dm.size {
                            DiffKind::Identical
                        } else if sm.modified_ms > dm.modified_ms + TIME_TOLERANCE_MS {
                            DiffKind::SourceNewer
                        } else if dm.modified_ms > sm.modified_ms + TIME_TOLERANCE_MS {
                            DiffKind::DestNewer
                        } else {
                            DiffKind::Different
                        }
                    }
                    CompareBy::DateAndSize => {
                        let dt = sm.modified_ms - dm.modified_ms;
                        if sm.size == dm.size && dt.abs() <= TIME_TOLERANCE_MS {
                            DiffKind::Identical
                        } else if dt > TIME_TOLERANCE_MS {
                            DiffKind::SourceNewer
                        } else if dt < -TIME_TOLERANCE_MS {
                            DiffKind::DestNewer
                        } else {
                            DiffKind::Different
                        }
                    }
                    CompareBy::ContentHash => {
                        if sm.size != dm.size {
                            if sm.modified_ms > dm.modified_ms + TIME_TOLERANCE_MS {
                                DiffKind::SourceNewer
                            } else if dm.modified_ms > sm.modified_ms + TIME_TOLERANCE_MS {
                                DiffKind::DestNewer
                            } else {
                                DiffKind::Different
                            }
                        } else {
                            let h1 = sha256_file(&src.join(rel), cancel).map_err(|e| e.to_string())?;
                            let h2 = sha256_file(&dst.join(rel), cancel).map_err(|e| e.to_string())?;
                            if h1 == h2 {
                                DiffKind::Identical
                            } else if sm.modified_ms > dm.modified_ms + TIME_TOLERANCE_MS {
                                DiffKind::SourceNewer
                            } else if dm.modified_ms > sm.modified_ms + TIME_TOLERANCE_MS {
                                DiffKind::DestNewer
                            } else {
                                DiffKind::Different
                            }
                        }
                    }
                };
                (kind, Some(*dm))
            }
        };
        let action = default_action(kind, direction);
        rows.push(DiffRow {
            rel_display: rel.to_string_lossy().into_owned(),
            rel_path: rel.clone(),
            src_size: Some(sm.size),
            dst_size: dm.map(|m| m.size),
            src_ms: Some(sm.modified_ms),
            dst_ms: dm.map(|m| m.modified_ms),
            kind,
            action,
            checked: action != SyncAction::Skip,
        });
    }
    for (key, (rel, dm)) in &dst_map {
        if !src_map.contains_key(key) {
            let action = default_action(DiffKind::OnlyDest, direction);
            rows.push(DiffRow {
                rel_display: rel.to_string_lossy().into_owned(),
                rel_path: rel.clone(),
                src_size: None,
                dst_size: Some(dm.size),
                src_ms: None,
                dst_ms: Some(dm.modified_ms),
                kind: DiffKind::OnlyDest,
                action,
                checked: action != SyncAction::Skip,
            });
        }
    }
    rows.sort_by(|a, b| {
        let rank = |k: DiffKind| match k {
            DiffKind::OnlySource => 0,
            DiffKind::SourceNewer => 1,
            DiffKind::Different => 2,
            DiffKind::DestNewer => 3,
            DiffKind::OnlyDest => 4,
            DiffKind::Identical => 5,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| rf_core::sort::natural_cmp(&a.rel_display, &b.rel_display))
    });
    Ok(rows)
}

/// Applies all checked `DiffRow` actions (copies preserve modified timestamp; deletes go to Recycle Bin).
/// Returns `Ok(true)` if cancelled by the user, `Ok(false)` when finished.
pub fn execute_sync(src: &Path, dst: &Path, plan: &[DiffRow], tracker: &Arc<rf_win::fileops::Tracker>) -> anyhow::Result<bool> {
    let active: Vec<&DiffRow> = plan.iter().filter(|r| r.checked && r.action != SyncAction::Skip).collect();
    let total = active.len().max(1) as u32;
    let total_bytes: u64 = active
        .iter()
        .map(|r| match r.action {
            SyncAction::CopyToDest => r.src_size.unwrap_or(0),
            SyncAction::CopyToSource => r.dst_size.unwrap_or(0),
            _ => 0,
        })
        .sum();
    tracker.bytes.set(0, total_bytes);

    let mut to_recycle: Vec<PathBuf> = Vec::new();
    let mut done_items = 0u32;
    let mut done_bytes = 0u64;

    for row in &active {
        while tracker.paused.load(Ordering::Relaxed) && !tracker.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if tracker.cancel.load(Ordering::Relaxed) {
            return Ok(true);
        }
        (tracker.on_progress)(total, done_items, Some(row.rel_display.clone()));
        match row.action {
            SyncAction::CopyToDest => {
                let from = src.join(&row.rel_path);
                let to = dst.join(&row.rel_path);
                if let Some(p) = to.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::copy(&from, &to)?;
                if let Some(ms) = row.src_ms {
                    let _ = rf_win::timestamps::apply_one(
                        &to,
                        &rf_win::timestamps::TimestampEdit {
                            set_modified: true,
                            set_created: false,
                            mode: rf_win::timestamps::TimeMode::FixedUnixMs(ms),
                        },
                    );
                }
                done_bytes += row.src_size.unwrap_or(0);
                done_items += 1;
                tracker.bytes.set(done_bytes, total_bytes);
                (tracker.on_progress)(total, done_items, Some(row.rel_display.clone()));
            }
            SyncAction::CopyToSource => {
                let from = dst.join(&row.rel_path);
                let to = src.join(&row.rel_path);
                if let Some(p) = to.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::copy(&from, &to)?;
                if let Some(ms) = row.dst_ms {
                    let _ = rf_win::timestamps::apply_one(
                        &to,
                        &rf_win::timestamps::TimestampEdit {
                            set_modified: true,
                            set_created: false,
                            mode: rf_win::timestamps::TimeMode::FixedUnixMs(ms),
                        },
                    );
                }
                done_bytes += row.dst_size.unwrap_or(0);
                done_items += 1;
                tracker.bytes.set(done_bytes, total_bytes);
                (tracker.on_progress)(total, done_items, Some(row.rel_display.clone()));
            }
            SyncAction::RecycleDest => {
                to_recycle.push(dst.join(&row.rel_path));
            }
            SyncAction::Skip => {}
        }
    }

    if !to_recycle.is_empty() && !tracker.cancel.load(Ordering::Relaxed) {
        let failed = rf_win::fastrecycle::recycle(&to_recycle, tracker);
        if !failed.is_empty() {
            anyhow::bail!("{} öğe geri dönüşüm kutusuna taşınamadı", failed.len());
        }
    }
    Ok(tracker.cancel.load(Ordering::Relaxed))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffFilter {
    All,
    OnlySource,
    SourceNewer,
    DestNewer,
    OnlyDest,
    Identical,
}

pub struct SyncTool {
    src: Option<PathBuf>,
    dst: Option<PathBuf>,
    direction: SyncDirection,
    compare_by: CompareBy,
    include_subdirs: bool,
    hide_identical: bool,
    filter: DiffFilter,
    rows: Vec<DiffRow>,
    visible: Vec<usize>,
    scanning: bool,
    scanned: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    error: Option<String>,
    status_note: Option<String>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    _task: Option<Task<()>>,
}

impl EventEmitter<SyncToolEvent> for SyncTool {}

impl SyncTool {
    pub fn new(src: Option<PathBuf>, dst: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut this = Self {
            src,
            dst,
            direction: SyncDirection::OneWayUpdate,
            compare_by: CompareBy::DateAndSize,
            include_subdirs: true,
            hide_identical: true,
            filter: DiffFilter::All,
            rows: Vec::new(),
            visible: Vec::new(),
            scanning: false,
            scanned: Arc::new(AtomicUsize::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
            error: None,
            status_note: None,
            scroll: UniformListScrollHandle::new(),
            focus,
            _task: None,
        };
        if this.src.is_some() && this.dst.is_some() {
            this.start_compare(cx);
        }
        this
    }

    fn pick_folder(&mut self, is_src: bool, window: &mut Window, cx: &mut Context<Self>) {
        let hwnd_raw = crate::look::window::hwnd_of(window);
        let title = if is_src { t!("Kaynak klasör seç") } else { t!("Hedef klasör seç") }.to_string();
        let work = cx.background_spawn(async move {
            rf_win::sta::call(std::time::Duration::from_secs(300), move || {
                rf_win::dialogs::pick(HWND(hwnd_raw as *mut _), &title, rf_win::dialogs::Pick::Folder)
            })
            .flatten()
        });
        cx.spawn(async move |this, cx| {
            let picked = work.await;
            if let Some(dir) = picked {
                let _ = this.update(cx, |s, cx| {
                    if is_src {
                        s.src = Some(dir);
                    } else {
                        s.dst = Some(dir);
                    }
                    s.error = None;
                    if s.src.is_some() && s.dst.is_some() {
                        s.start_compare(cx);
                    } else {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn swap_folders(&mut self, cx: &mut Context<Self>) {
        std::mem::swap(&mut self.src, &mut self.dst);
        if self.src.is_some() && self.dst.is_some() {
            self.start_compare(cx);
        } else {
            cx.notify();
        }
    }

    fn set_direction(&mut self, dir: SyncDirection, cx: &mut Context<Self>) {
        self.direction = dir;
        for r in &mut self.rows {
            r.action = default_action(r.kind, dir);
            r.checked = r.action != SyncAction::Skip;
        }
        self.rebuild_visible();
        cx.notify();
    }

    fn start_compare(&mut self, cx: &mut Context<Self>) {
        let (Some(src), Some(dst)) = (self.src.clone(), self.dst.clone()) else {
            self.error = Some(t!("Kaynak ve hedef klasörlerin ikisini de seçin.").to_string());
            cx.notify();
            return;
        };
        if crate::tab_extras::same_path_ci(&src, &dst) {
            self.error = Some(t!("Kaynak ve hedef klasör aynı olamaz.").to_string());
            cx.notify();
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.scanned = Arc::new(AtomicUsize::new(0));
        self.scanning = true;
        self.error = None;
        self.status_note = None;
        self.rows.clear();
        self.visible.clear();

        let cancel = self.cancel.clone();
        let scanned = self.scanned.clone();
        let subdirs = self.include_subdirs;
        let cmp = self.compare_by;
        let dir = self.direction;

        let work = cx.background_spawn(async move { scan_and_compare(&src, &dst, subdirs, cmp, dir, &cancel, &scanned) });
        self._task = Some(cx.spawn(async move |this, cx| {
            let res = work.await;
            let _ = this.update(cx, |s, cx| {
                s.scanning = false;
                match res {
                    Ok(rows) => {
                        s.rows = rows;
                        s.rebuild_visible();
                    }
                    Err(e) if e != "İptal edildi" => s.error = Some(e),
                    Err(_) => {}
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn stop_compare(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.scanning = false;
        self._task = None;
        cx.notify();
    }

    fn rebuild_visible(&mut self) {
        self.visible.clear();
        for (i, r) in self.rows.iter().enumerate() {
            if self.hide_identical && r.kind == DiffKind::Identical && self.filter != DiffFilter::Identical {
                continue;
            }
            let keep = match self.filter {
                DiffFilter::All => true,
                DiffFilter::OnlySource => r.kind == DiffKind::OnlySource,
                DiffFilter::SourceNewer => matches!(r.kind, DiffKind::SourceNewer | DiffKind::Different),
                DiffFilter::DestNewer => r.kind == DiffKind::DestNewer,
                DiffFilter::OnlyDest => r.kind == DiffKind::OnlyDest,
                DiffFilter::Identical => r.kind == DiffKind::Identical,
            };
            if keep {
                self.visible.push(i);
            }
        }
    }

    fn apply_sync(&mut self, cx: &mut Context<Self>) {
        let (Some(src), Some(dst)) = (self.src.clone(), self.dst.clone()) else { return };
        let plan: Vec<DiffRow> = self.rows.iter().filter(|r| r.checked && r.action != SyncAction::Skip).cloned().collect();
        if plan.is_empty() {
            return;
        }
        let title = format!("{} ({})", t!("Eşitleniyor"), plan.len());
        crate::status_center::start(cx, title, move |tracker| execute_sync(&src, &dst, &plan, &tracker));
        self.status_note = Some(t!("Eşitleme arka planda başlatıldı (Durum Merkezi'nden izleyin).").to_string());
        cx.emit(SyncToolEvent::Synced);
        cx.notify();
    }
}

impl Drop for SyncTool {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Render for SyncTool {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let (mut copies, mut deletes) = (0usize, 0usize);
        let (mut n_only_src, mut n_src_new, mut n_dst_new, mut n_only_dst, mut n_same) = (0usize, 0usize, 0usize, 0usize, 0usize);
        for r in &self.rows {
            match r.kind {
                DiffKind::OnlySource => n_only_src += 1,
                DiffKind::SourceNewer | DiffKind::Different => n_src_new += 1,
                DiffKind::DestNewer => n_dst_new += 1,
                DiffKind::OnlyDest => n_only_dst += 1,
                DiffKind::Identical => n_same += 1,
            }
            if r.checked {
                match r.action {
                    SyncAction::CopyToDest | SyncAction::CopyToSource => copies += 1,
                    SyncAction::RecycleDest => deletes += 1,
                    SyncAction::Skip => {}
                }
            }
        }
        let can_apply = !self.scanning && (copies + deletes) > 0;
        let chip = |id: &'static str, label: String, on: bool, p: &Palette| {
            div()
                .id(id)
                .px_2p5()
                .py_1()
                .rounded(theme::RADIUS_SM)
                .text_xs()
                .cursor_pointer()
                .when(on, |d| d.bg(p.selection).text_color(p.accent).font_weight(FontWeight::MEDIUM))
                .when(!on, |d| d.text_color(p.text_secondary).hover(|s| s.bg(p.hover).text_color(p.text)))
                .child(label)
        };
        let path_box = |id: &'static str, label: &'static str, path: Option<&PathBuf>, is_src: bool, cx: &mut Context<Self>| {
            let text = path
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_else(|| t!("Klasör seçilmedi…").to_string());
            h_flex()
                .flex_1()
                .min_w_0()
                .h(px(30.))
                .px_2()
                .gap_2()
                .items_center()
                .rounded(theme::RADIUS_SM)
                .bg(p.hover)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .child(div().flex_shrink_0().font_weight(FontWeight::SEMIBOLD).text_color(p.text_secondary).child(label))
                .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(text))
                .child(
                    div()
                        .id(id)
                        .flex_shrink_0()
                        .px_2()
                        .py_0p5()
                        .rounded(px(4.))
                        .bg(p.card_bg)
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.selection).text_color(p.accent))
                        .child(t!("Seç…"))
                        .on_click(cx.listener(move |this, _, window, cx| this.pick_folder(is_src, window, cx))),
                )
        };

        let visible_len = self.visible.len();
        let list_body: AnyElement = if let Some(err) = &self.error {
            div().flex_1().flex().items_center().justify_center().text_sm().text_color(gpui_kit::rgb(0xE04F5F)).child(err.clone()).into_any_element()
        } else if self.scanning {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .text_sm()
                .text_color(p.text_secondary)
                .child(Icon::new(L::LoaderCircle).size(px(16.)).text_color(p.accent))
                .child(format!("{} ({})…", t!("Karşılaştırılıyor"), self.scanned.load(Ordering::Relaxed)))
                .into_any_element()
        } else if visible_len == 0 {
            let msg = if self.rows.is_empty() { t!("Karşılaştırmak için kaynak ve hedef klasör seçin.") } else { t!("Fark bulunamadı.") };
            div().flex_1().flex().items_center().justify_center().text_sm().text_color(p.text_secondary).child(msg).into_any_element()
        } else {
            uniform_list("sync-rows", visible_len, cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                let p = Palette::for_window(window);
                let mut out = Vec::with_capacity(range.len());
                for vi in range {
                    let Some(&ri) = this.visible.get(vi) else { break };
                    let r = &this.rows[ri];
                    let checked = r.checked;
                    let can_check = r.action != SyncAction::Skip;
                    let (badge, badge_color): (&str, Hsla) = match r.action {
                        SyncAction::CopyToDest => ("→", gpui_kit::rgb(0x2EA043).into()),
                        SyncAction::CopyToSource => ("←", gpui_kit::rgb(0x2D8CFF).into()),
                        SyncAction::RecycleDest => ("✕", gpui_kit::rgb(0xE04F5F).into()),
                        SyncAction::Skip => ("=", p.text_tertiary),
                    };
                    let kind_label = match r.kind {
                        DiffKind::OnlySource => t!("Yalnızca kaynak"),
                        DiffKind::SourceNewer => t!("Kaynak daha yeni"),
                        DiffKind::DestNewer => t!("Hedef daha yeni"),
                        DiffKind::OnlyDest => t!("Yalnızca hedef"),
                        DiffKind::Different => t!("Farklı"),
                        DiffKind::Identical => t!("Aynı"),
                    };
                    let src_info = r.src_size.map(format::size).unwrap_or_else(|| "—".into());
                    let dst_info = r.dst_size.map(format::size).unwrap_or_else(|| "—".into());
                    out.push(
                        h_flex()
                            .id(("sync-row", ri))
                            .w_full()
                            .h(px(28.))
                            .px_3()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .when(vi % 2 == 1, |d| d.bg(p.stripe()))
                            .hover(|s| s.bg(p.hover))
                            .child(
                                div()
                                    .id(("sync-chk", ri))
                                    .size(px(15.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(3.))
                                    .border_1()
                                    .border_color(if checked { p.accent } else { p.text_tertiary })
                                    .when(checked, |d| d.bg(p.accent).child(Icon::new(L::Check).size(px(10.)).text_color(p.accent_text)))
                                    .when(!can_check, |d| d.opacity(0.35))
                                    .when(can_check, |d| {
                                        d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(row) = this.rows.get_mut(ri) {
                                                row.checked = !row.checked;
                                                cx.notify();
                                            }
                                        }))
                                    }),
                            )
                            .child(
                                div()
                                    .w(px(20.))
                                    .flex_shrink_0()
                                    .text_center()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(badge_color)
                                    .child(badge),
                            )
                            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(r.rel_display.clone()))
                            .child(div().w(px(110.)).flex_shrink_0().text_color(badge_color).whitespace_nowrap().overflow_hidden().text_ellipsis().child(kind_label))
                            .child(div().w(px(76.)).flex_shrink_0().text_right().text_color(p.text_secondary).child(src_info))
                            .child(div().w(px(76.)).flex_shrink_0().text_right().text_color(p.text_secondary).child(dst_info))
                            .into_any_element(),
                    );
                }
                out
            }))
            .track_scroll(&self.scroll)
            .flex_1()
            .into_any_element()
        };

        v_flex()
            .id("sync-tool")
            .track_focus(&self.focus)
            .w(px(880.))
            .h(px(600.))
            .max_w(relative(0.92))
            .max_h(relative(0.88))
            .rounded(theme::RADIUS)
            .bg(p.card_bg)
            .border_1()
            .border_color(p.border)
            .shadow_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(|_, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.emit(SyncToolEvent::Close);
                }
            }))
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(p.divider)
                    .child(Icon::new(L::RefreshCw).size(px(16.)).text_color(p.accent))
                    .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Klasör karşılaştır ve eşitle")))
                    .child(
                        div()
                            .id("sync-close")
                            .size(px(26.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme::RADIUS_SM)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .child(Icon::new(L::X).size(px(14.)))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SyncToolEvent::Close))),
                    ),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(p.divider)
                    .child(path_box("sync-pick-src", t!("Kaynak"), self.src.as_ref(), true, cx))
                    .child(
                        div()
                            .id("sync-swap")
                            .size(px(30.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme::RADIUS_SM)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .child(Icon::new(L::ArrowLeftRight).size(px(14.)).text_color(p.text_secondary))
                            .on_click(cx.listener(|this, _, _, cx| this.swap_folders(cx))),
                    )
                    .child(path_box("sync-pick-dst", t!("Hedef"), self.dst.as_ref(), false, cx)),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .border_b_1()
                    .border_color(p.divider)
                    .child(
                        chip("dir-upd", t!("Tek yönlü güncelle").into(), self.direction == SyncDirection::OneWayUpdate, &p)
                            .on_click(cx.listener(|this, _, _, cx| this.set_direction(SyncDirection::OneWayUpdate, cx))),
                    )
                    .child(
                        chip("dir-mir", t!("Tek yönlü yansıt").into(), self.direction == SyncDirection::OneWayMirror, &p)
                            .on_click(cx.listener(|this, _, _, cx| this.set_direction(SyncDirection::OneWayMirror, cx))),
                    )
                    .child(
                        chip("dir-two", t!("İki yönlü eşitle").into(), self.direction == SyncDirection::TwoWay, &p)
                            .on_click(cx.listener(|this, _, _, cx| this.set_direction(SyncDirection::TwoWay, cx))),
                    )
                    .child(div().w(px(1.)).h(px(16.)).bg(p.divider))
                    .child(
                        chip("cmp-dt", t!("Tarih + boyut").into(), self.compare_by == CompareBy::DateAndSize, &p)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.compare_by = CompareBy::DateAndSize;
                                this.start_compare(cx);
                            })),
                    )
                    .child(
                        chip("cmp-sz", t!("Yalnızca boyut").into(), self.compare_by == CompareBy::SizeOnly, &p)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.compare_by = CompareBy::SizeOnly;
                                this.start_compare(cx);
                            })),
                    )
                    .child(
                        chip("cmp-hash", t!("İçerik (SHA-256)").into(), self.compare_by == CompareBy::ContentHash, &p)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.compare_by = CompareBy::ContentHash;
                                this.start_compare(cx);
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        chip("opt-sub", t!("Alt klasörler").into(), self.include_subdirs, &p)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.include_subdirs = !this.include_subdirs;
                                this.start_compare(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("sync-scan")
                            .h(px(28.))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded(theme::RADIUS_SM)
                            .bg(p.accent)
                            .text_color(p.accent_text)
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.88))
                            .child(if self.scanning { t!("Durdur") } else { t!("Karşılaştır") })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.scanning {
                                    this.stop_compare(cx);
                                } else {
                                    this.start_compare(cx);
                                }
                            })),
                    ),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_1p5()
                    .gap_1()
                    .items_center()
                    .border_b_1()
                    .border_color(p.divider)
                    .child(chip("f-all", format!("{} ({})", t!("Farklar"), self.rows.len() - n_same), self.filter == DiffFilter::All, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.filter = DiffFilter::All;
                        this.hide_identical = true;
                        this.rebuild_visible();
                        cx.notify();
                    })))
                    .child(chip("f-src", format!("{} ({n_only_src})", t!("Yalnızca kaynak")), self.filter == DiffFilter::OnlySource, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.filter = DiffFilter::OnlySource;
                        this.rebuild_visible();
                        cx.notify();
                    })))
                    .child(chip("f-snew", format!("{} ({n_src_new})", t!("Kaynak daha yeni")), self.filter == DiffFilter::SourceNewer, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.filter = DiffFilter::SourceNewer;
                        this.rebuild_visible();
                        cx.notify();
                    })))
                    .child(chip("f-dnew", format!("{} ({n_dst_new})", t!("Hedef daha yeni")), self.filter == DiffFilter::DestNewer, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.filter = DiffFilter::DestNewer;
                        this.rebuild_visible();
                        cx.notify();
                    })))
                    .child(chip("f-dst", format!("{} ({n_only_dst})", t!("Yalnızca hedef")), self.filter == DiffFilter::OnlyDest, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.filter = DiffFilter::OnlyDest;
                        this.rebuild_visible();
                        cx.notify();
                    })))
                    .child(chip("f-same", format!("{} ({n_same})", t!("Aynı")), self.filter == DiffFilter::Identical, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.filter = DiffFilter::Identical;
                        this.rebuild_visible();
                        cx.notify();
                    }))),
            )
            .child(
                h_flex()
                    .px_3()
                    .h(px(26.))
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(p.divider)
                    .text_xs()
                    .text_color(p.text_tertiary)
                    .child(div().w(px(15.)).flex_shrink_0())
                    .child(div().w(px(20.)).flex_shrink_0())
                    .child(div().flex_1().child(t!("Dosya")))
                    .child(div().w(px(110.)).flex_shrink_0().child(t!("Durum")))
                    .child(div().w(px(76.)).flex_shrink_0().text_right().child(t!("Kaynak")))
                    .child(div().w(px(76.)).flex_shrink_0().text_right().child(t!("Hedef"))),
            )
            .child(list_body)
            .when_some(self.status_note.clone(), |d, note| {
                d.child(
                    h_flex()
                        .px_4()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .bg(p.selection)
                        .text_xs()
                        .text_color(p.accent)
                        .child(Icon::new(L::CircleCheck).size(px(13.)))
                        .child(note),
                )
            })
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .items_center()
                    .border_t_1()
                    .border_color(p.divider)
                    .child(
                        div().flex_1().text_xs().text_color(p.text_secondary).child(format!(
                            "{copies} {}, {deletes} {}",
                            t!("kopyalanacak"),
                            t!("geri dönüşüme taşınacak")
                        )),
                    )
                    .child(
                        div()
                            .id("sync-sel-all")
                            .px_2p5()
                            .py_1()
                            .rounded(theme::RADIUS_SM)
                            .text_xs()
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .child(t!("Tümünü seç"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                for &ri in &this.visible {
                                    if let Some(r) = this.rows.get_mut(ri) && r.action != SyncAction::Skip {
                                        r.checked = true;
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("sync-sel-none")
                            .px_2p5()
                            .py_1()
                            .rounded(theme::RADIUS_SM)
                            .text_xs()
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .child(t!("Hiçbirini seçme"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                for r in &mut this.rows {
                                    r.checked = false;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("sync-apply")
                            .h(px(30.))
                            .px_4()
                            .flex()
                            .items_center()
                            .rounded(theme::RADIUS_SM)
                            .text_sm()
                            .bg(p.accent)
                            .text_color(p.accent_text)
                            .when(can_apply, |d| d.cursor_pointer().hover(|s| s.opacity(0.88)))
                            .when(!can_apply, |d| d.opacity(0.45))
                            .child(t!("Eşitlemeyi uygula"))
                            .when(can_apply, |d| d.on_click(cx.listener(|this, _, _, cx| this.apply_sync(cx)))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::{CompareBy, DiffKind, SyncAction, SyncDirection, execute_sync, scan_and_compare};

    #[test]
    fn compare_and_sync_preserves_timestamps_and_converges() {
        let base = std::env::temp_dir().join(format!("rf-sync-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        std::fs::write(src.join("only_src.txt"), b"hello").unwrap();
        std::fs::write(src.join("sub\\nested.txt"), b"nested-data").unwrap();
        std::fs::write(dst.join("only_dst.txt"), b"extra").unwrap();

        let cancel = AtomicBool::new(false);
        let scanned = AtomicUsize::new(0);
        let rows = scan_and_compare(&src, &dst, true, CompareBy::DateAndSize, SyncDirection::OneWayUpdate, &cancel, &scanned).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.iter().filter(|r| r.kind == DiffKind::OnlySource && r.action == SyncAction::CopyToDest).count(), 2);
        assert_eq!(rows.iter().filter(|r| r.kind == DiffKind::OnlyDest && r.action == SyncAction::Skip).count(), 1);

        // Execute OneWayUpdate (copies 2 files, leaves only_dst untouched).
        let tracker = Arc::new(rf_win::fileops::Tracker::new(Box::new(|_, _, _| {}), Arc::new(AtomicBool::new(false))));
        assert!(!execute_sync(&src, &dst, &rows, &tracker).unwrap());
        assert_eq!(std::fs::read(dst.join("only_src.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(dst.join("sub\\nested.txt")).unwrap(), b"nested-data");
        assert!(dst.join("only_dst.txt").exists());

        // Re-compare by ContentHash -> the 2 synced files are now Identical!
        let rows2 = scan_and_compare(&src, &dst, true, CompareBy::ContentHash, SyncDirection::TwoWay, &cancel, &scanned).unwrap();
        assert_eq!(rows2.iter().filter(|r| r.kind == DiffKind::Identical).count(), 2);
        assert_eq!(rows2.iter().filter(|r| r.kind == DiffKind::OnlyDest && r.action == SyncAction::CopyToSource).count(), 1);

        let _ = std::fs::remove_dir_all(&base);
    }
}
