//! DOpus 13 style File Utilities toolkit:
//! 1. Select Same Extension (`select_same_extension`)
//! 2. Select by Pattern (`open_select_by_pattern` — wildcards & `regex:`)
//! 3. Paste Clipboard Image or Text as File (`paste_clipboard_as_file`)
//! 4. Export File List (`open_export_file_list` — Names / Paths / TXT / CSV to Clipboard or File)
//! 5. Batch Edit Timestamps (`open_edit_timestamps` — Now / Specific / Relative offset)

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
use gpui_kit::*;
use rf_core::format;
use rf_core::pattern::PatternMatcher;
use rf_win::clipboard::ClipboardPayload;
use rf_win::timestamps::{TimeMode, TimestampEdit};
use windows::Win32::Foundation::HWND;

use crate::folder_view::FolderView;
use crate::prompt::{self, Button, Choice, Kind};
use crate::t;

/// Selects every visible item sharing an extension (or folder kind) with the current selection or cursor.
pub fn select_same_extension(view: &mut FolderView, cx: &mut Context<FolderView>) {
    let mut seeds: Vec<u32> = view.selected.iter().copied().collect();
    if seeds.is_empty()
        && let Some(ei) = view.cursor_entry()
    {
        seeds.push(ei);
    }
    if seeds.is_empty() {
        return;
    }
    let mut want_dirs = false;
    let mut want_exts: HashSet<String> = HashSet::new();
    for ei in seeds {
        let Some(e) = view.entries.get(ei as usize) else { continue };
        if e.is_dir() {
            want_dirs = true;
        } else {
            want_exts.insert(e.ext.to_ascii_lowercase());
        }
    }
    view.selected.clear();
    for &ei in &view.visible {
        let Some(e) = view.entries.get(ei as usize) else { continue };
        let matched = if e.is_dir() { want_dirs } else { want_exts.contains(&e.ext.to_ascii_lowercase()) };
        if matched {
            view.selected.insert(ei);
        }
    }
    cx.notify();
}

/// Opens the DOpus-style "Select by Pattern" dialog (supports `;`-separated globs and `regex:...`).
pub fn open_select_by_pattern(view: WeakEntity<FolderView>, window: &mut Window, cx: &mut App) {
    let mode = Rc::new(Cell::new(0usize));
    let mode_run = mode.clone();
    prompt::show_with(
        t!("Desene göre seç"),
        Some(t!("Joker karakter (*, ?, noktalı virgülle ayırın) veya regex: öneki kullanın.").to_string()),
        Some((String::new(), "*.png;*.jpg  /  regex:^IMG_\\d+".to_string())),
        vec![Choice {
            label: t!("İşlem").into(),
            options: vec![t!("Seç").into(), t!("Mevcut seçime ekle").into(), t!("Seçimden çıkar").into()],
            selected: mode,
        }],
        vec![
            Button::new(t!("Uygula"), Kind::Primary, move |text, _, cx| {
                let raw = text.unwrap_or_default();
                let matcher = PatternMatcher::compile(&raw).map_err(|e| {
                    if e == "empty" {
                        t!("Bir desen yazın.").to_string()
                    } else {
                        format!("{}: {e}", t!("Geçersiz desen"))
                    }
                })?;
                let action = mode_run.get();
                let _ = view.update(cx, |v, cx| {
                    if action == 0 {
                        v.selected.clear();
                    }
                    for &ei in &v.visible {
                        let Some(e) = v.entries.get(ei as usize) else { continue };
                        if matcher.is_match(&e.name) {
                            if action == 2 {
                                v.selected.remove(&ei);
                            } else {
                                v.selected.insert(ei);
                            }
                        }
                    }
                    cx.notify();
                });
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

/// Picks a non-colliding filename in `dir` like `clipboard_20261201_211500.png` (or `_2.png`, ...).
pub fn unique_clipboard_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999 {
        let candidate = dir.join(format!("{stem}_{n}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}_{}.{ext}", std::process::id()))
}

/// Pastes an image (PNG/DIB) or plain text from the Windows clipboard directly into a new file in `dir`.
pub fn paste_clipboard_as_file(view: WeakEntity<FolderView>, dir: PathBuf, window: &mut Window, cx: &mut App) {
    let hwnd_raw = crate::look::window::hwnd_of(window);
    let win_handle = window.window_handle();
    let task = cx.background_spawn(async move {
        let hwnd = HWND(hwnd_raw as *mut _);
        let payload = rf_win::clipboard::get_image_or_text(hwnd)?;
        let Some(payload) = payload else {
            return Ok::<Option<String>, anyhow::Error>(None);
        };
        let stamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
        let (path, bytes) = match payload {
            ClipboardPayload::Png(data) => (unique_clipboard_path(&dir, &format!("clipboard_{stamp}"), "png"), data),
            ClipboardPayload::Text(text) => (unique_clipboard_path(&dir, &format!("clipboard_{stamp}"), "txt"), text.into_bytes()),
        };
        std::fs::write(&path, bytes)?;
        Ok(path.file_name().map(|n| n.to_string_lossy().into_owned()))
    });
    cx.spawn(async move |cx| {
        let res = task.await;
        let _ = win_handle.update(cx, |_, window, cx| match res {
            Ok(Some(name)) => {
                let _ = view.update(cx, |v, cx| v.expect_new_item(Some(name), false, cx));
            }
            Ok(None) => {
                prompt::notice(
                    t!("Panoyu dosya olarak yapıştır"),
                    t!("Panoda yapıştırılabilecek bir resim veya metin yok.").to_string(),
                    window,
                    cx,
                );
            }
            Err(e) => {
                prompt::notice(t!("Panoyu dosya olarak yapıştır"), format!("{e}"), window, cx);
            }
        });
    })
    .detach();
}

/// Row snapshot for exporting file lists.
#[derive(Clone, Debug)]
pub struct ExportRow {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ms: i64,
    pub kind: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Names,
    Paths,
    DetailedTxt,
    Csv,
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Formats `rows` into Names / Paths / Tab-separated TXT / RFC-4180 CSV.
pub fn format_file_list(rows: &[ExportRow], fmt: ExportFormat) -> String {
    match fmt {
        ExportFormat::Names => rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join("\r\n"),
        ExportFormat::Paths => rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>().join("\r\n"),
        ExportFormat::DetailedTxt => {
            let mut out = String::new();
            for r in rows {
                let sz = if r.is_dir { "<DIR>".to_string() } else { format::size(r.size) };
                let dt = format::datetime(r.modified_ms);
                out.push_str(&format!("{}\t{}\t{}\t{}\t{}\r\n", r.name, sz, dt, r.kind, r.path));
            }
            out
        }
        ExportFormat::Csv => {
            let mut out = String::from("Name,Path,Type,Size,Modified\r\n");
            for r in rows {
                let sz = if r.is_dir { String::new() } else { r.size.to_string() };
                let dt = format::datetime(r.modified_ms);
                out.push_str(&format!(
                    "{},{},{},{},{}\r\n",
                    csv_escape(&r.name),
                    csv_escape(&r.path),
                    csv_escape(&r.kind),
                    sz,
                    csv_escape(&dt)
                ));
            }
            out
        }
    }
}

fn snapshot_export_rows(view: &FolderView, selected_only: bool) -> Vec<ExportRow> {
    let mut out = Vec::new();
    for &ei in &view.visible {
        if selected_only && !view.selected.contains(&ei) {
            continue;
        }
        let Some(e) = view.entries.get(ei as usize) else { continue };
        let path = view.path_of(ei).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| e.name.to_string());
        out.push(ExportRow {
            name: e.name.to_string(),
            path,
            is_dir: e.is_dir(),
            size: e.size,
            modified_ms: e.modified_ms,
            kind: crate::icons::type_label(e).to_string(),
        });
    }
    out
}

/// Opens the "Export File List" dialog (Copy to Clipboard or Save to TXT/CSV).
pub fn open_export_file_list(view: &FolderView, window: &mut Window, cx: &mut App) {
    let sel_rows = Rc::new(snapshot_export_rows(view, true));
    let all_rows = Rc::new(snapshot_export_rows(view, false));
    if all_rows.is_empty() {
        prompt::notice(t!("Dosya listesini dışa aktar"), t!("Dışa aktarılacak öğe yok.").to_string(), window, cx);
        return;
    }
    let has_sel = !sel_rows.is_empty();
    let scope = Rc::new(Cell::new(if has_sel { 0usize } else { 1usize }));
    let fmt_cell = Rc::new(Cell::new(1usize)); // default: Full paths

    let build = {
        let (sel_rows, all_rows, scope, fmt_cell) = (sel_rows.clone(), all_rows.clone(), scope.clone(), fmt_cell.clone());
        Rc::new(move || -> (String, ExportFormat) {
            let rows = if scope.get() == 0 && !sel_rows.is_empty() { &sel_rows } else { &all_rows };
            let fmt = match fmt_cell.get() {
                0 => ExportFormat::Names,
                1 => ExportFormat::Paths,
                2 => ExportFormat::DetailedTxt,
                _ => ExportFormat::Csv,
            };
            (format_file_list(rows, fmt), fmt)
        })
    };

    let build_clip = build.clone();
    let build_save = build.clone();
    let hwnd_raw = crate::look::window::hwnd_of(window);

    let mut choices = Vec::new();
    if has_sel {
        choices.push(Choice {
            label: t!("Kapsam").into(),
            options: vec![
                format!("{} ({})", t!("Seçili öğeler"), sel_rows.len()).into(),
                format!("{} ({})", t!("Tüm öğeler"), all_rows.len()).into(),
            ],
            selected: scope,
        });
    }
    choices.push(Choice {
        label: t!("Biçim").into(),
        options: vec![
            t!("Yalnızca adlar").into(),
            t!("Tam yollar").into(),
            t!("Detaylı TXT").into(),
            "CSV".into(),
        ],
        selected: fmt_cell,
    });

    prompt::show_with(
        t!("Dosya listesini dışa aktar"),
        Some(t!("Listeyi panoya kopyalayın veya TXT/CSV dosyası olarak kaydedin.").to_string()),
        None,
        choices,
        vec![
            Button::new(t!("Panoya kopyala"), Kind::Primary, move |_, _, cx| {
                let (text, _) = build_clip();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                Ok(())
            }),
            Button::new(t!("Dosyaya kaydet…"), Kind::Normal, move |_, _, _| {
                let (text, fmt) = build_save();
                let is_csv = fmt == ExportFormat::Csv;
                let default_name = if is_csv { "file_list.csv" } else { "file_list.txt" };
                let title = t!("Dosya listesini dışa aktar").to_string();
                std::thread::spawn(move || {
                    let picked = rf_win::sta::call(std::time::Duration::from_secs(300), move || {
                        let filters: &[(&str, &str)] = if is_csv {
                            &[("CSV (*.csv)", "*.csv"), ("TXT (*.txt)", "*.txt")]
                        } else {
                            &[("TXT (*.txt)", "*.txt"), ("CSV (*.csv)", "*.csv")]
                        };
                        rf_win::dialogs::pick(HWND(hwnd_raw as *mut _), &title, rf_win::dialogs::Pick::Save { filters, default_name })
                    })
                    .flatten();
                    if let Some(dest) = picked {
                        let mut bytes = Vec::with_capacity(text.len() + 3);
                        if is_csv {
                            // UTF-8 BOM so Excel opens Chinese / Unicode filenames cleanly.
                            bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
                        }
                        bytes.extend_from_slice(text.as_bytes());
                        if let Err(e) = std::fs::write(&dest, bytes) {
                            log::warn!("export file list: {e}");
                        }
                    }
                });
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

/// Parses a relative time shift string such as `+2h`, `-30m`, `+1d 4h`, `-15s`, or `+10` (minutes).
pub fn parse_relative_offset_secs(raw: &str) -> Result<i64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty".into());
    }
    let (sign, rest) = if let Some(r) = s.strip_prefix('+') {
        (1i64, r.trim())
    } else if let Some(r) = s.strip_prefix('-') {
        (-1i64, r.trim())
    } else {
        (1i64, s)
    };
    if rest.is_empty() {
        return Err("empty".into());
    }
    let mut total_secs = 0i64;
    let mut any = false;
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            return Err("invalid".into());
        }
        let val: i64 = rest[num_start..i].parse().map_err(|_| "invalid".to_string())?;
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = rest[unit_start..i].to_ascii_lowercase();
        let mult = match unit.as_str() {
            "d" | "day" | "days" | "g" => 86_400,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "" | "m" | "min" | "mins" | "dk" => 60,
            "s" | "sec" | "secs" | "sn" => 1,
            _ => return Err("invalid".into()),
        };
        total_secs = total_secs.saturating_add(val.saturating_mul(mult));
        any = true;
    }
    if !any {
        return Err("invalid".into());
    }
    Ok(sign.saturating_mul(total_secs))
}

/// Parses local date/time input (`YYYY-MM-DD HH:MM:SS`, `YYYY-MM-DD HH:MM`, or `YYYY-MM-DD`) into UTC unix ms.
pub fn parse_local_datetime_ms(raw: &str) -> Result<i64, String> {
    let s = raw.trim();
    let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M"))
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y-%m-%d").map(|d| d.and_hms_opt(0, 0, 0).unwrap()))
        .map_err(|_| "invalid".to_string())?;
    let local = Local
        .from_local_datetime(&naive)
        .earliest()
        .ok_or_else(|| "invalid".to_string())?;
    Ok(local.timestamp_millis())
}

/// Parses timestamp dialog inputs into `rf_win::timestamps::TimeMode`.
pub fn parse_timestamp_mode(mode_idx: usize, text: &str) -> Result<TimeMode, String> {
    match mode_idx {
        0 => Ok(TimeMode::Now),
        1 => parse_local_datetime_ms(text).map(TimeMode::FixedUnixMs),
        _ => parse_relative_offset_secs(text).map(TimeMode::ShiftSeconds),
    }
}

/// Opens the batch "Edit Timestamps" dialog for `paths` (files and/or folders).
pub fn open_edit_timestamps(view: WeakEntity<FolderView>, paths: Vec<PathBuf>, window: &mut Window, cx: &mut App) {
    if paths.is_empty() {
        return;
    }
    let target = Rc::new(Cell::new(0usize)); // 0=Modified, 1=Created, 2=Both
    let mode = Rc::new(Cell::new(1usize)); // 0=Now, 1=Specific, 2=Shift
    let target_run = target.clone();
    let mode_run = mode.clone();
    let now_str = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let msg = format!(
        "{} ({} {})",
        t!("Belirli tarih için YYYY-AA-GG SS:DD:SN, kaydırma için +2h / -30m / +1d yazın."),
        paths.len(),
        t!("öğe")
    );
    prompt::show_with(
        t!("Tarih ve saat düzenle"),
        Some(msg),
        Some((now_str, "2026-01-01 12:00:00  /  +2h  /  -30m".to_string())),
        vec![
            Choice {
                label: t!("Hedef").into(),
                options: vec![t!("Değiştirme tarihi").into(), t!("Oluşturma tarihi").into(), t!("Her ikisi").into()],
                selected: target,
            },
            Choice {
                label: t!("Mod").into(),
                options: vec![t!("Şimdi").into(), t!("Belirli tarih").into(), t!("Göreceli kaydır").into()],
                selected: mode,
            },
        ],
        vec![
            Button::new(t!("Uygula"), Kind::Primary, move |text, window, cx| {
                let mode_idx = mode_run.get();
                let parsed = parse_timestamp_mode(mode_idx, &text.unwrap_or_default()).map_err(|_| {
                    if mode_idx == 1 {
                        t!("Tarih biçimi geçersiz (ör. 2026-05-01 14:30:00).").to_string()
                    } else {
                        t!("Kaydırma biçimi geçersiz (ör. +2h, -30m, +1d).").to_string()
                    }
                })?;
                let tgt = target_run.get();
                let edit = TimestampEdit {
                    set_modified: tgt == 0 || tgt == 2,
                    set_created: tgt == 1 || tgt == 2,
                    mode: parsed,
                };
                let paths = paths.clone();
                let view = view.clone();
                let win_handle = window.window_handle();
                let work = cx.background_spawn(async move { rf_win::timestamps::apply_timestamps(&paths, &edit) });
                cx.spawn(async move |cx| {
                    let (_ok, errs) = work.await;
                    let _ = win_handle.update(cx, |_, window, cx| {
                        let _ = view.update(cx, |v, cx| v.soft_reload(cx));
                        if !errs.is_empty() {
                            let sample = errs
                                .iter()
                                .take(3)
                                .map(|(p, e)| format!("{}: {e}", p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()))
                                .collect::<Vec<_>>()
                                .join("\n");
                            prompt::notice(t!("Tarih ve saat düzenle"), sample, window, cx);
                        }
                    });
                })
                .detach();
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::{
        ExportFormat, ExportRow, format_file_list, parse_local_datetime_ms, parse_relative_offset_secs,
    };

    #[test]
    fn csv_and_txt_export_escape_properly() {
        let rows = vec![
            ExportRow {
                name: "hello, \"world\".txt".into(),
                path: r#"C:\tmp\hello, "world".txt"#.into(),
                is_dir: false,
                size: 1234,
                modified_ms: 0,
                kind: "TXT".into(),
            },
            ExportRow {
                name: "docs".into(),
                path: r"C:\tmp\docs".into(),
                is_dir: true,
                size: 0,
                modified_ms: 0,
                kind: "Folder".into(),
            },
        ];
        let names = format_file_list(&rows, ExportFormat::Names);
        assert_eq!(names, "hello, \"world\".txt\r\ndocs");
        let csv = format_file_list(&rows, ExportFormat::Csv);
        assert!(csv.starts_with("Name,Path,Type,Size,Modified\r\n"));
        assert!(csv.contains("\"hello, \"\"world\"\".txt\""));
        assert!(csv.contains(",1234,"));
        let txt = format_file_list(&rows, ExportFormat::DetailedTxt);
        assert!(txt.contains("<DIR>"));
    }

    #[test]
    fn timestamp_parsers_handle_fixed_and_relative() {
        assert_eq!(parse_relative_offset_secs("+2h").unwrap(), 7200);
        assert_eq!(parse_relative_offset_secs("-30m").unwrap(), -1800);
        assert_eq!(parse_relative_offset_secs("+1d 2h 30s").unwrap(), 86_400 + 7_200 + 30);
        assert_eq!(parse_relative_offset_secs("-15").unwrap(), -900);
        assert!(parse_relative_offset_secs("abc").is_err());

        assert!(parse_local_datetime_ms("2026-05-01 14:30:00").is_ok());
        assert!(parse_local_datetime_ms("2026-05-01 14:30").is_ok());
        assert!(parse_local_datetime_ms("2026-05-01").is_ok());
        assert!(parse_local_datetime_ms("not-a-date").is_err());
    }
}
