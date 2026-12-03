//! Dynamic file format conversion orchestrator (inspired by Filee).
//!
//! Submodules by concern:
//! - [`formats`]: format registry, compound extension detection, multi-file target intersection
//! - [`tools`]: external tool auto-detection (`ffmpeg`, `magick`, `soffice`) and process execution
//! - [`image`]: raster/SVG decoding, encoding, Image-to-PDF writer, and WinRT PDF-to-Images renderer
//! - [`data`]: JSON / JSONL / YAML / TOML / XML / CSV / TSV converters
//! - [`text`]: text encoding detection and Markdown / HTML / TXT converters
//! - [`subtitle`]: SRT / WebVTT / ASS / LRC / TXT converters
//! - [`archive`]: archive-to-archive repacking via `rf-archive`

mod archive;
mod data;
mod formats;
mod image;
mod subtitle;
mod text;
mod tools;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Result, bail};
use gpui_kit::App;

pub use formats::{FormatCategory, TargetFormat, detect_format, stem_of, targets_for_paths};
use formats::EngineKind;
use crate::t;

/// Allocates a collision-free output path next to `source`, never overwriting `source` or any existing file.
pub fn unique_output_path(dir: &Path, stem: &str, ext: &str, source: &Path) -> PathBuf {
    let clean_ext = ext.trim_start_matches('.');
    let make = |base: &str| {
        if clean_ext.is_empty() {
            dir.join(base)
        } else {
            dir.join(format!("{base}.{clean_ext}"))
        }
    };
    let same_as_source = |p: &Path| p.to_string_lossy().eq_ignore_ascii_case(&source.to_string_lossy());
    let first = make(stem);
    if !first.exists() && !same_as_source(&first) {
        return first;
    }
    for n in 2u32..100_000 {
        let cand = make(&format!("{stem} ({n})"));
        if !cand.exists() && !same_as_source(&cand) {
            return cand;
        }
    }
    make(&format!("{stem}_{}", std::process::id()))
}

pub(crate) struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub(crate) fn new(prefix: &str) -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Starts a background conversion job tracked in the Status Center.
/// `on_done` receives `(succeeded, created_output_paths, cx)`.
pub fn start_conversion(
    cx: &mut App,
    sources: Vec<PathBuf>,
    target: TargetFormat,
    on_done: Option<Box<dyn FnOnce(bool, Vec<PathBuf>, &mut App)>>,
) {
    if sources.is_empty() {
        return;
    }
    let first_name = rf_core::history::display_name(&sources[0]);
    let summary = if sources.len() == 1 {
        first_name
    } else {
        format!("{first_name} + {}", sources.len() - 1)
    };
    let title = format!("{} {summary} → {}", t!("Dönüştürülüyor:"), target.label);
    let open_dest = sources[0].parent().map(Path::to_path_buf);
    let listed = sources.clone();
    let created = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<PathBuf>::new()));
    let created_work = created.clone();
    let wrapped_done: Option<Box<dyn FnOnce(bool, &mut App)>> = on_done.map(|cb| {
        Box::new(move |ok: bool, cx: &mut App| {
            let outputs = std::mem::take(&mut *created.lock());
            cb(ok, outputs, cx);
        }) as Box<dyn FnOnce(bool, &mut App)>
    });

    let id = crate::status_center::start_with_id(
        cx,
        title.clone(),
        move |tracker| {
            let total = sources.len().max(1) as u32;
            let mut errors: Vec<String> = Vec::new();
            for (idx, src) in sources.iter().enumerate() {
                if tracker.cancel.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                let name = src.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                (tracker.on_progress)(total, idx as u32, Some(name.clone()));

                let Some(src_fmt) = detect_format(src) else {
                    errors.push(format!("{name}: {}", t!("Desteklenmeyen dosya biçimi")));
                    continue;
                };
                if src_fmt == target.id && sources.len() > 1 {
                    continue;
                }
                match convert_file(src, src_fmt, target, &tracker.cancel) {
                    Ok(paths) => created_work.lock().extend(paths),
                    Err(e) => {
                        if tracker.cancel.load(Ordering::Relaxed) {
                            return Ok(false);
                        }
                        errors.push(format!("{name}: {e:#}"));
                    }
                }
                (tracker.on_progress)(total, (idx + 1) as u32, Some(name));
            }
            if !errors.is_empty() {
                bail!("{}", errors.join("\n"));
            }
            Ok(true)
        },
        wrapped_done,
    );
    if id != 0 {
        crate::status_center::set_extras(cx, id, Some(title), open_dest, None);
        crate::status_center::set_names(cx, id, &listed);
    }
}

/// Converts a single file on disk to `target` in the same directory, returning created output path(s).
pub fn convert_file(src: &Path, src_fmt: &str, target: TargetFormat, cancel: &AtomicBool) -> Result<Vec<PathBuf>> {
    let dir = src.parent().unwrap_or_else(|| Path::new("."));
    let stem = stem_of(src);
    convert_file_into(src, src_fmt, target, dir, &stem, cancel)
}

/// Converts a single file into `dest_dir` with base filename `stem`.
pub fn convert_file_into(
    src: &Path,
    src_fmt: &str,
    target: TargetFormat,
    dest_dir: &Path,
    stem: &str,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>> {
    if cancel.load(Ordering::Relaxed) {
        bail!("{}", t!("İptal edildi"));
    }
    match target.engine {
        EngineKind::Ffmpeg => {
            let dest = unique_output_path(dest_dir, stem, target.ext, src);
            tools::convert_with_ffmpeg(src, target, &dest, cancel)?;
            return Ok(vec![dest]);
        }
        EngineKind::LibreOffice => {
            return tools::convert_with_soffice(src, target, dest_dir, stem, cancel);
        }
        EngineKind::ImageMagick => {
            let dest = unique_output_path(dest_dir, stem, target.ext, src);
            tools::convert_with_magick(src, &dest, cancel)?;
            return Ok(vec![dest]);
        }
        EngineKind::BuiltIn => {}
    }

    match src_fmt {
        "png" | "jpg" | "webp" | "bmp" | "gif" | "tiff" | "ico" | "tga" | "qoi" | "ppm" | "dds" | "hdr" | "exr" | "psd" | "heic" | "avif"
        | "jxr" | "raw" | "magick_img" | "svg" => {
            let dest = unique_output_path(dest_dir, stem, target.ext, src);
            image::convert_image(src, src_fmt, target.id, &dest, cancel)?;
            Ok(vec![dest])
        }
        "pdf" => image::convert_pdf_to_images(src, target, dest_dir, stem, cancel),
        "json" | "jsonl" | "yaml" | "toml" | "xml" | "csv" | "tsv" => {
            let dest = unique_output_path(dest_dir, stem, target.ext, src);
            data::convert_data(src, src_fmt, target.id, &dest)?;
            Ok(vec![dest])
        }
        "md" | "html" | "txt" => {
            let dest = unique_output_path(dest_dir, stem, target.ext, src);
            text::convert_text_markup(src, src_fmt, target.id, &dest)?;
            Ok(vec![dest])
        }
        "srt" | "vtt" | "ass" | "lrc" => {
            let dest = unique_output_path(dest_dir, stem, target.ext, src);
            subtitle::convert_subtitle(src, src_fmt, target.id, &dest)?;
            Ok(vec![dest])
        }
        "zip" | "7z" | "rar" | "tar" | "tar.gz" | "tar.zst" | "tar.xz" | "tar.bz2" | "iso" => {
            let dest = unique_output_path(dest_dir, stem, target.ext, src);
            archive::convert_archive(src, target.id, &dest, cancel)?;
            Ok(vec![dest])
        }
        _ => bail!("{}: {src_fmt} → {}", t!("Desteklenmeyen dönüştürme"), target.label),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_output_path_never_overwrites_existing_or_source() {
        let dir = TempDirGuard::new("rf-conv-test-unique").unwrap();
        let src = dir.path().join("photo.png");
        fs::write(&src, b"src").unwrap();
        let first = unique_output_path(dir.path(), "photo", "jpg", &src);
        assert_eq!(first, dir.path().join("photo.jpg"));
        fs::write(&first, b"existing").unwrap();
        let second = unique_output_path(dir.path(), "photo", "jpg", &src);
        assert_eq!(second, dir.path().join("photo (2).jpg"));

        let same_ext = unique_output_path(dir.path(), "photo", "png", &src);
        assert_eq!(same_ext, dir.path().join("photo (2).png"));
    }
}
