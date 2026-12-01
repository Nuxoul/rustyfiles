//! DOpus 13 style Duplicate File Finder overlay tool (`DupFinder`).
//!
//! Fast 3-stage off-UI-thread pipeline for exact content duplicates:
//!   1. Walk directory & group files by exact byte size (skip unique sizes immediately).
//!   2. Partial SHA-256 hash of first 8 KB + last 8 KB (eliminates almost all false positives).
//!   3. Full SHA-256 hash only for remaining candidates.
//!
//! Supports Content Hash, Name + Size, and Name Only modes, smart auto-selection rules
//! (Keep Newest / Keep Oldest / Keep Shortest Path), Reveal in Folder, and safe deletion
//! to the Windows Recycle Bin.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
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

const ATTR_REPARSE: u32 = 0x0400;
const MAX_SCAN_DEPTH: u8 = 32;
const PARTIAL_CHUNK: usize = 8 * 1024;

pub enum DupFinderEvent {
    Close,
    Reveal(PathBuf),
    Deleted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DupMode {
    ContentHash,
    NameAndSize,
    NameOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepRule {
    Newest,
    Oldest,
    ShortestPath,
    ClearAll,
}

#[derive(Clone, Debug)]
pub struct DupFile {
    pub path: PathBuf,
    pub name: String,
    pub parent_display: String,
    pub size: u64,
    pub modified_ms: i64,
    pub checked: bool,
}

#[derive(Clone, Debug)]
pub struct DupGroup {
    pub label: String,
    pub size: u64,
    pub files: Vec<DupFile>,
}

impl DupGroup {
    pub fn wasted_bytes(&self) -> u64 {
        if self.files.len() <= 1 {
            return 0;
        }
        let sum: u64 = self.files.iter().map(|f| f.size).sum();
        let max = self.files.iter().map(|f| f.size).max().unwrap_or(0);
        sum.saturating_sub(max)
    }
}

/// Applies a smart selection rule across all duplicate groups, always preserving at least 1 keeper per group.
pub fn apply_keep_rule(groups: &mut [DupGroup], rule: KeepRule) {
    for g in groups {
        if rule == KeepRule::ClearAll || g.files.len() <= 1 {
            for f in &mut g.files {
                f.checked = false;
            }
            continue;
        }
        let keep_idx = match rule {
            KeepRule::Newest => g
                .files
                .iter()
                .enumerate()
                .max_by_key(|(_, f)| f.modified_ms)
                .map(|(i, _)| i)
                .unwrap_or(0),
            KeepRule::Oldest => g
                .files
                .iter()
                .enumerate()
                .min_by_key(|(_, f)| f.modified_ms)
                .map(|(i, _)| i)
                .unwrap_or(0),
            KeepRule::ShortestPath => g
                .files
                .iter()
                .enumerate()
                .min_by_key(|(_, f)| (f.path.as_os_str().len(), f.path.to_string_lossy().to_lowercase()))
                .map(|(i, _)| i)
                .unwrap_or(0),
            KeepRule::ClearAll => 0,
        };
        for (i, f) in g.files.iter_mut().enumerate() {
            f.checked = i != keep_idx;
        }
    }
}

fn partial_sha256(path: &Path, size: u64) -> std::io::Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; PARTIAL_CHUNK];
    let n = f.read(&mut buf)?;
    hasher.update(&buf[..n]);
    if size > (PARTIAL_CHUNK as u64) * 2 {
        f.seek(SeekFrom::End(-(PARTIAL_CHUNK as i64)))?;
        let n2 = f.read(&mut buf)?;
        hasher.update(&buf[..n2]);
    } else if size > PARTIAL_CHUNK as u64 {
        let n2 = f.read(&mut buf)?;
        hasher.update(&buf[..n2]);
    }
    Ok(hasher.finalize().into())
}

fn full_sha256(path: &Path, cancel: &AtomicBool) -> std::io::Result<[u8; 32]> {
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

/// Scans `root` for duplicate files according to `mode` and `min_size` bytes.
pub fn find_duplicates(
    root: &Path,
    mode: DupMode,
    include_subdirs: bool,
    min_size: u64,
    cancel: &AtomicBool,
    scanned: &AtomicUsize,
) -> Result<Vec<DupGroup>, String> {
    if !root.is_dir() {
        return Err("Geçerli bir klasör seçin.".into());
    }
    let mut all_files: Vec<DupFile> = Vec::new();
    let mut queue: VecDeque<(PathBuf, u8)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0));

    while let Some((dir, depth)) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            return Err("İptal edildi".into());
        }
        let parent_display = crate::folder_view::flat::relative_location(root, &dir);
        let res = rf_win::list_dir(&dir, 512, &|| cancel.load(Ordering::Relaxed), &mut |batch| {
            for e in batch {
                if e.is_dir() {
                    if include_subdirs && depth < MAX_SCAN_DEPTH && (e.attrs & ATTR_REPARSE == 0) {
                        queue.push_back((dir.join(&*e.name), depth + 1));
                    }
                } else {
                    scanned.fetch_add(1, Ordering::Relaxed);
                    if e.size < min_size {
                        continue;
                    }
                    all_files.push(DupFile {
                        path: dir.join(&*e.name),
                        name: e.name.to_string(),
                        parent_display: parent_display.clone(),
                        size: e.size,
                        modified_ms: e.modified_ms,
                        checked: false,
                    });
                }
            }
        });
        if let Err(e) = res && depth == 0 {
            return Err(e.to_string());
        }
    }

    let mut groups: Vec<DupGroup> = Vec::new();
    match mode {
        DupMode::NameOnly => {
            let mut by_name: HashMap<String, Vec<DupFile>> = HashMap::new();
            for f in all_files {
                by_name.entry(f.name.to_lowercase()).or_default().push(f);
            }
            for (_, files) in by_name {
                if files.len() > 1 {
                    let label = files[0].name.clone();
                    let size = files.iter().map(|f| f.size).max().unwrap_or(0);
                    groups.push(DupGroup { label, size, files });
                }
            }
        }
        DupMode::NameAndSize => {
            let mut by_key: HashMap<(String, u64), Vec<DupFile>> = HashMap::new();
            for f in all_files {
                by_key.entry((f.name.to_lowercase(), f.size)).or_default().push(f);
            }
            for ((_, size), files) in by_key {
                if files.len() > 1 {
                    let label = files[0].name.clone();
                    groups.push(DupGroup { label, size, files });
                }
            }
        }
        DupMode::ContentHash => {
            // Stage 1: Group by exact file size.
            let mut by_size: HashMap<u64, Vec<DupFile>> = HashMap::new();
            for f in all_files {
                by_size.entry(f.size).or_default().push(f);
            }
            for (size, candidates) in by_size {
                if candidates.len() <= 1 {
                    continue;
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err("İptal edildi".into());
                }
                // Stage 2: Quick partial hash (first + last 8 KB).
                let mut by_partial: HashMap<[u8; 32], Vec<DupFile>> = HashMap::new();
                for f in candidates {
                    if let Ok(h) = partial_sha256(&f.path, size) {
                        by_partial.entry(h).or_default().push(f);
                    }
                }
                for (partial_h, part_group) in by_partial {
                    if part_group.len() <= 1 {
                        continue;
                    }
                    // For files <= 16 KB, the partial hash already covered the entire file!
                    if size <= (PARTIAL_CHUNK as u64) * 2 {
                        let label = part_group[0].name.clone();
                        groups.push(DupGroup { label, size, files: part_group });
                        let _ = partial_h;
                        continue;
                    }
                    // Stage 3: Full SHA-256 hash.
                    let mut by_full: HashMap<[u8; 32], Vec<DupFile>> = HashMap::new();
                    for f in part_group {
                        if cancel.load(Ordering::Relaxed) {
                            return Err("İptal edildi".into());
                        }
                        if let Ok(h) = full_sha256(&f.path, cancel) {
                            by_full.entry(h).or_default().push(f);
                        }
                    }
                    for (_, files) in by_full {
                        if files.len() > 1 {
                            let label = files[0].name.clone();
                            groups.push(DupGroup { label, size, files });
                        }
                    }
                }
            }
        }
    }

    // Sort groups by wasted space descending so the biggest savings stand at the top.
    groups.sort_by(|a, b| {
        b.wasted_bytes()
            .cmp(&a.wasted_bytes())
            .then_with(|| rf_core::sort::natural_cmp(&a.label, &b.label))
    });
    for g in &mut groups {
        g.files.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| a.path.cmp(&b.path)));
    }
    Ok(groups)
}

#[derive(Clone, Copy)]
enum FlatRow {
    Header(usize),
    File(usize, usize),
}

pub struct DupFinder {
    root: Option<PathBuf>,
    mode: DupMode,
    include_subdirs: bool,
    min_size: u64,
    groups: Vec<DupGroup>,
    flat: Vec<FlatRow>,
    scanning: bool,
    scanned: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    error: Option<String>,
    status_note: Option<String>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    _task: Option<Task<()>>,
}

impl EventEmitter<DupFinderEvent> for DupFinder {}

impl DupFinder {
    pub fn new(root: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut this = Self {
            root,
            mode: DupMode::ContentHash,
            include_subdirs: true,
            min_size: 1,
            groups: Vec::new(),
            flat: Vec::new(),
            scanning: false,
            scanned: Arc::new(AtomicUsize::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
            error: None,
            status_note: None,
            scroll: UniformListScrollHandle::new(),
            focus,
            _task: None,
        };
        if this.root.is_some() {
            this.start_scan(cx);
        }
        this
    }

    fn rebuild_flat(&mut self) {
        self.flat.clear();
        for (gi, g) in self.groups.iter().enumerate() {
            self.flat.push(FlatRow::Header(gi));
            for fi in 0..g.files.len() {
                self.flat.push(FlatRow::File(gi, fi));
            }
        }
    }

    fn pick_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hwnd_raw = crate::look::window::hwnd_of(window);
        let title = t!("Taranacak klasörü seç").to_string();
        let work = cx.background_spawn(async move {
            rf_win::sta::call(std::time::Duration::from_secs(300), move || {
                rf_win::dialogs::pick(HWND(hwnd_raw as *mut _), &title, rf_win::dialogs::Pick::Folder)
            })
            .flatten()
        });
        cx.spawn(async move |this, cx| {
            let picked = work.await;
            if let Some(dir) = picked {
                let _ = this.update(cx, |d, cx| {
                    d.root = Some(dir);
                    d.start_scan(cx);
                });
            }
        })
        .detach();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.root.clone() else {
            self.error = Some(t!("Taranacak bir klasör seçin.").to_string());
            cx.notify();
            return;
        };
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.scanned = Arc::new(AtomicUsize::new(0));
        self.scanning = true;
        self.error = None;
        self.status_note = None;
        self.groups.clear();
        self.flat.clear();

        let cancel = self.cancel.clone();
        let scanned = self.scanned.clone();
        let mode = self.mode;
        let subdirs = self.include_subdirs;
        let min_size = self.min_size;

        let work = cx.background_spawn(async move { find_duplicates(&root, mode, subdirs, min_size, &cancel, &scanned) });
        self._task = Some(cx.spawn(async move |this, cx| {
            let res = work.await;
            let _ = this.update(cx, |d, cx| {
                d.scanning = false;
                match res {
                    Ok(groups) => {
                        d.groups = groups;
                        d.rebuild_flat();
                    }
                    Err(e) if e != "İptal edildi" => d.error = Some(e),
                    Err(_) => {}
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn stop_scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.scanning = false;
        self._task = None;
        cx.notify();
    }

    fn select_rule(&mut self, rule: KeepRule, cx: &mut Context<Self>) {
        apply_keep_rule(&mut self.groups, rule);
        cx.notify();
    }

    fn recycle_selected(&mut self, cx: &mut Context<Self>) {
        let mut paths: Vec<PathBuf> = Vec::new();
        for g in &self.groups {
            for f in &g.files {
                if f.checked {
                    paths.push(f.path.clone());
                }
            }
        }
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        crate::status_center::delete(cx, paths, false);
        for g in &mut self.groups {
            g.files.retain(|f| !f.checked);
        }
        self.groups.retain(|g| g.files.len() > 1);
        self.rebuild_flat();
        self.status_note = Some(format!("{count} {}", t!("dosya geri dönüşüm kutusuna taşındı.")));
        cx.emit(DupFinderEvent::Deleted);
        cx.notify();
    }
}

impl Drop for DupFinder {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Render for DupFinder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let total_wasted: u64 = self.groups.iter().map(DupGroup::wasted_bytes).sum();
        let mut checked_count = 0usize;
        let mut checked_bytes = 0u64;
        for g in &self.groups {
            for f in &g.files {
                if f.checked {
                    checked_count += 1;
                    checked_bytes += f.size;
                }
            }
        }
        let can_delete = !self.scanning && checked_count > 0;
        let chip = |id: &'static str, label: &'static str, on: bool, p: &Palette| {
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

        let root_text = self
            .root
            .as_ref()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_else(|| t!("Klasör seçilmedi…").to_string());

        let flat_len = self.flat.len();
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
                .child(format!("{} ({})…", t!("Yinelenenler aranıyor"), self.scanned.load(Ordering::Relaxed)))
                .into_any_element()
        } else if flat_len == 0 {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(p.text_secondary)
                .child(t!("Yinelenen dosya bulunamadı."))
                .into_any_element()
        } else {
            uniform_list("dup-rows", flat_len, cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                let p = Palette::for_window(window);
                let mut out = Vec::with_capacity(range.len());
                for idx in range {
                    let Some(&row) = this.flat.get(idx) else { break };
                    match row {
                        FlatRow::Header(gi) => {
                            let g = &this.groups[gi];
                            let info = format!(
                                "{} {} · {} · {} {}",
                                g.files.len(),
                                t!("kopya"),
                                format::size(g.size),
                                format::size(g.wasted_bytes()),
                                t!("fazla")
                            );
                            out.push(
                                h_flex()
                                    .id(("dup-grp", gi))
                                    .w_full()
                                    .h(px(28.))
                                    .px_3()
                                    .gap_2()
                                    .items_center()
                                    .bg(p.hover)
                                    .border_t_1()
                                    .border_color(p.divider)
                                    .text_xs()
                                    .child(Icon::new(L::Copy).size(px(12.)).text_color(p.accent))
                                    .child(div().flex_1().min_w_0().font_weight(FontWeight::SEMIBOLD).overflow_hidden().whitespace_nowrap().text_ellipsis().child(g.label.clone()))
                                    .child(div().flex_shrink_0().text_color(p.text_secondary).child(info))
                                    .into_any_element(),
                            );
                        }
                        FlatRow::File(gi, fi) => {
                            let f = &this.groups[gi].files[fi];
                            let checked = f.checked;
                            let path_reveal = f.path.clone();
                            out.push(
                                h_flex()
                                    .id(("dup-file", idx))
                                    .w_full()
                                    .h(px(28.))
                                    .pl_6()
                                    .pr_3()
                                    .gap_2()
                                    .items_center()
                                    .text_xs()
                                    .hover(|s| s.bg(p.hover))
                                    .child(
                                        div()
                                            .id(("dup-chk", idx))
                                            .size(px(15.))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(3.))
                                            .border_1()
                                            .border_color(if checked { p.accent } else { p.text_tertiary })
                                            .when(checked, |d| d.bg(p.accent).child(Icon::new(L::Check).size(px(10.)).text_color(p.accent_text)))
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(file) = this.groups.get_mut(gi).and_then(|g| g.files.get_mut(fi)) {
                                                    file.checked = !file.checked;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(div().w(px(190.)).flex_shrink_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(f.name.clone()))
                                    .child(div().flex_1().min_w_0().text_color(p.text_secondary).overflow_hidden().whitespace_nowrap().text_ellipsis().child(f.parent_display.clone()))
                                    .child(div().w(px(120.)).flex_shrink_0().text_color(p.text_tertiary).whitespace_nowrap().child(format::datetime(f.modified_ms)))
                                    .child(div().w(px(72.)).flex_shrink_0().text_right().text_color(p.text_secondary).child(format::size(f.size)))
                                    .child(
                                        div()
                                            .id(("dup-rev", idx))
                                            .size(px(22.))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(4.))
                                            .cursor_pointer()
                                            .text_color(p.text_secondary)
                                            .hover(|s| s.bg(p.selection).text_color(p.accent))
                                            .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Dosya konumunu aç")).build(w, cx))
                                            .child(Icon::new(L::FolderOpen).size(px(12.)))
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                cx.emit(DupFinderEvent::Reveal(path_reveal.clone()));
                                            })),
                                    )
                                    .into_any_element(),
                            );
                        }
                    }
                }
                out
            }))
            .track_scroll(&self.scroll)
            .flex_1()
            .into_any_element()
        };

        v_flex()
            .id("dup-finder")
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
                    cx.emit(DupFinderEvent::Close);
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
                    .child(Icon::new(L::Copy).size(px(16.)).text_color(p.accent))
                    .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Yinelenen dosyaları bul")))
                    .child(
                        div()
                            .id("dup-close")
                            .size(px(26.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme::RADIUS_SM)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .child(Icon::new(L::X).size(px(14.)))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DupFinderEvent::Close))),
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
                    .child(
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
                            .child(Icon::new(L::Folder).size(px(13.)).text_color(p.accent))
                            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(root_text))
                            .child(
                                div()
                                    .id("dup-pick")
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
                                    .on_click(cx.listener(|this, _, window, cx| this.pick_folder(window, cx))),
                            ),
                    )
                    .child(
                        chip("dup-sub", t!("Alt klasörler"), self.include_subdirs, &p).on_click(cx.listener(|this, _, _, cx| {
                            this.include_subdirs = !this.include_subdirs;
                            this.start_scan(cx);
                        })),
                    )
                    .child(
                        div()
                            .id("dup-scan")
                            .h(px(30.))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(theme::RADIUS_SM)
                            .bg(p.accent)
                            .text_color(p.accent_text)
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.88))
                            .child(if self.scanning { t!("Durdur") } else { t!("Tara") })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.scanning {
                                    this.stop_scan(cx);
                                } else {
                                    this.start_scan(cx);
                                }
                            })),
                    ),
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
                    .child(chip("m-hash", t!("İçerik (SHA-256)"), self.mode == DupMode::ContentHash, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.mode = DupMode::ContentHash;
                        this.start_scan(cx);
                    })))
                    .child(chip("m-ns", t!("Ad + boyut"), self.mode == DupMode::NameAndSize, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.mode = DupMode::NameAndSize;
                        this.start_scan(cx);
                    })))
                    .child(chip("m-n", t!("Yalnızca ad"), self.mode == DupMode::NameOnly, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.mode = DupMode::NameOnly;
                        this.start_scan(cx);
                    })))
                    .child(div().w(px(1.)).h(px(16.)).bg(p.divider))
                    .child(chip("sz-1", "> 0 B", self.min_size == 1, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.min_size = 1;
                        this.start_scan(cx);
                    })))
                    .child(chip("sz-10k", "≥ 10 KB", self.min_size == 10 * 1024, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.min_size = 10 * 1024;
                        this.start_scan(cx);
                    })))
                    .child(chip("sz-1m", "≥ 1 MB", self.min_size == 1024 * 1024, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.min_size = 1024 * 1024;
                        this.start_scan(cx);
                    })))
                    .child(chip("sz-10m", "≥ 10 MB", self.min_size == 10 * 1024 * 1024, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.min_size = 10 * 1024 * 1024;
                        this.start_scan(cx);
                    }))),
            )
            .when(!self.groups.is_empty(), |d| {
                d.child(
                    h_flex()
                        .px_4()
                        .py_1p5()
                        .gap_1p5()
                        .items_center()
                        .border_b_1()
                        .border_color(p.divider)
                        .text_xs()
                        .child(div().text_color(p.text_secondary).child(format!(
                            "{} {} · {} {}",
                            self.groups.len(),
                            t!("grup"),
                            format::size(total_wasted),
                            t!("boşa harcanan")
                        )))
                        .child(div().flex_1())
                        .child(chip("k-new", t!("En yeniyi koru"), false, &p).on_click(cx.listener(|this, _, _, cx| this.select_rule(KeepRule::Newest, cx))))
                        .child(chip("k-old", t!("En eskiyi koru"), false, &p).on_click(cx.listener(|this, _, _, cx| this.select_rule(KeepRule::Oldest, cx))))
                        .child(chip("k-short", t!("En kısa yolu koru"), false, &p).on_click(cx.listener(|this, _, _, cx| this.select_rule(KeepRule::ShortestPath, cx))))
                        .child(chip("k-clr", t!("Hiçbirini seçme"), false, &p).on_click(cx.listener(|this, _, _, cx| this.select_rule(KeepRule::ClearAll, cx)))),
                )
            })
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
                    .child(div().flex_1().text_xs().text_color(p.text_secondary).child(format!(
                        "{checked_count} {} ({})",
                        t!("dosya seçildi"),
                        format::size(checked_bytes)
                    )))
                    .child(
                        div()
                            .id("dup-recycle")
                            .h(px(30.))
                            .px_4()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded(theme::RADIUS_SM)
                            .text_sm()
                            .bg(gpui_kit::rgb(0xD93848))
                            .text_color(gpui_kit::white())
                            .when(can_delete, |d| d.cursor_pointer().hover(|s| s.opacity(0.88)))
                            .when(!can_delete, |d| d.opacity(0.45))
                            .child(Icon::new(L::Trash).size(px(13.)))
                            .child(t!("Geri dönüşüm kutusuna taşı"))
                            .when(can_delete, |d| d.on_click(cx.listener(|this, _, _, cx| this.recycle_selected(cx)))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::{DupMode, KeepRule, apply_keep_rule, find_duplicates};

    #[test]
    fn content_hash_separates_same_size_different_bytes_and_keep_rules_preserve_one() {
        let dir = std::env::temp_dir().join(format!("rf-dup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub\\deeper")).unwrap();

        // Two identical files across directories.
        std::fs::write(dir.join("a.bin"), b"duplicate-content-12345").unwrap();
        std::fs::write(dir.join("sub\\deeper\\a_copy.bin"), b"duplicate-content-12345").unwrap();
        // Same byte length (23), DIFFERENT content -> must NOT be flagged under ContentHash!
        std::fs::write(dir.join("other.bin"), b"different-content-99999").unwrap();

        let cancel = AtomicBool::new(false);
        let scanned = AtomicUsize::new(0);
        let mut groups = find_duplicates(&dir, DupMode::ContentHash, true, 1, &cancel, &scanned).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(groups[0].wasted_bytes(), 23);

        // ShortestPath keeps dir\a.bin (unchecked) and checks dir\sub\deeper\a_copy.bin.
        apply_keep_rule(&mut groups, KeepRule::ShortestPath);
        let unchecked: Vec<&str> = groups[0].files.iter().filter(|f| !f.checked).map(|f| f.name.as_str()).collect();
        let checked: Vec<&str> = groups[0].files.iter().filter(|f| f.checked).map(|f| f.name.as_str()).collect();
        assert_eq!(unchecked, vec!["a.bin"]);
        assert_eq!(checked, vec!["a_copy.bin"]);

        // Every keep rule preserves at least 1 unchecked keeper.
        for rule in [KeepRule::Newest, KeepRule::Oldest, KeepRule::ShortestPath] {
            apply_keep_rule(&mut groups, rule);
            assert_eq!(groups[0].files.iter().filter(|f| !f.checked).count(), 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
