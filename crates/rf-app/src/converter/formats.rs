//! Format registry, compound extension parsing, and dynamic target discovery (Filee-inspired).

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as L;

use super::tools::{find_ffmpeg, find_magick, find_soffice};

/// High-level format family used for icons and submenu grouping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormatCategory {
    Image,
    Pdf,
    Data,
    Text,
    Subtitle,
    Archive,
    Video,
    Audio,
    Document,
}

/// Which backend performs the conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineKind {
    BuiltIn,
    ImageMagick,
    Ffmpeg,
    LibreOffice,
}

/// A selectable target format shown in the right-click "Convert" submenu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetFormat {
    pub id: &'static str,
    pub label: &'static str,
    pub ext: &'static str,
    pub category: FormatCategory,
    pub engine: EngineKind,
}

impl TargetFormat {
    pub fn icon(self) -> L {
        match self.category {
            FormatCategory::Image => L::FileImage,
            FormatCategory::Pdf | FormatCategory::Text | FormatCategory::Subtitle => L::FileText,
            FormatCategory::Data => match self.id {
                "csv" | "tsv" => L::FileSpreadsheet,
                _ => L::FileCode,
            },
            FormatCategory::Archive => L::FileArchive,
            FormatCategory::Video => L::FileVideoCamera,
            FormatCategory::Audio => L::FileMusic,
            FormatCategory::Document => match self.id {
                "xlsx" | "ods" | "csv" => L::FileSpreadsheet,
                _ => L::FileText,
            },
        }
    }

    /// Subtle right-side hint shown only when an optional external engine is not yet installed.
    pub fn missing_engine_hint(self) -> Option<&'static str> {
        match self.engine {
            EngineKind::BuiltIn => None,
            EngineKind::ImageMagick => find_magick().is_none().then_some("ImageMagick"),
            EngineKind::Ffmpeg => find_ffmpeg().is_none().then_some("FFmpeg"),
            EngineKind::LibreOffice => find_soffice().is_none().then_some("LibreOffice"),
        }
    }
}

/// Known compound extensions checked before the final extension segment.
const COMPOUND_EXTS: &[&str] = &["tar.gz", "tar.zst", "tar.xz", "tar.bz2"];

/// Extracts the normalized lowercase extension without a leading dot, preserving known two-part extensions.
pub fn extension_of(path: &Path) -> String {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let lower = name.to_ascii_lowercase();
    for compound in COMPOUND_EXTS {
        if lower.len() > compound.len() + 1
            && lower.ends_with(compound)
            && lower.as_bytes()[lower.len() - compound.len() - 1] == b'.'
        {
            return (*compound).to_string();
        }
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

/// File stem removing a compound extension when present (`backup.tar.gz` -> `backup`).
pub fn stem_of(path: &Path) -> String {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("converted");
    let ext = extension_of(path);
    if ext.is_empty() || name.len() <= ext.len() + 1 {
        return name.to_string();
    }
    name[..name.len() - ext.len() - 1].to_string()
}

/// Maps a file path's extension to its canonical format id, or `None` if unsupported.
pub fn detect_format(path: &Path) -> Option<&'static str> {
    detect_format_ext(&extension_of(path))
}

/// Maps a lowercase extension (without dot) to its canonical format id.
pub fn detect_format_ext(ext: &str) -> Option<&'static str> {
    let e = ext.trim_start_matches('.').to_ascii_lowercase();
    Some(match e.as_str() {
        // Raster images
        "png" => "png",
        "jpg" | "jpeg" | "jpe" | "jfif" | "jif" => "jpg",
        "webp" => "webp",
        "bmp" | "dib" => "bmp",
        "gif" => "gif",
        "tif" | "tiff" => "tiff",
        "ico" => "ico",
        "tga" => "tga",
        "qoi" => "qoi",
        "pnm" | "ppm" | "pgm" | "pbm" => "ppm",
        "dds" => "dds",
        "hdr" => "hdr",
        "exr" => "exr",
        "psd" | "psb" => "psd",
        "heic" | "heif" | "hif" => "heic",
        "avif" => "avif",
        "jxr" | "wdp" | "hdp" => "jxr",
        "dng" | "cr2" | "cr3" | "nef" | "arw" | "orf" | "rw2" | "raf" | "pef" | "raw" => "raw",
        "jp2" | "j2k" | "xcf" | "pcx" if find_magick().is_some() => "magick_img",

        // Vector
        "svg" | "svgz" => "svg",

        // PDF
        "pdf" => "pdf",

        // Structured data
        "json" => "json",
        "jsonl" | "ndjson" => "jsonl",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" => "xml",
        "csv" => "csv",
        "tsv" | "tab" => "tsv",

        // Text & markup
        "md" | "markdown" => "md",
        "html" | "htm" | "xhtml" => "html",
        "txt" | "log" => "txt",

        // Subtitles
        "srt" => "srt",
        "vtt" => "vtt",
        "ass" | "ssa" => "ass",
        "lrc" => "lrc",

        // Archives
        "zip" => "zip",
        "7z" => "7z",
        "rar" => "rar",
        "tar" => "tar",
        "tar.gz" | "tgz" => "tar.gz",
        "tar.zst" | "tzst" => "tar.zst",
        "tar.xz" | "txz" => "tar.xz",
        "tar.bz2" | "tbz2" => "tar.bz2",
        "iso" => "iso",

        // Video
        "mp4" | "m4v" => "mp4",
        "mkv" => "mkv",
        "mov" | "qt" => "mov",
        "webm" => "webm",
        "avi" => "avi",
        "wmv" | "asf" => "wmv",
        "flv" | "f4v" => "flv",
        "ts" | "m2ts" | "mts" => "ts",
        "3gp" | "3gpp" => "3gp",
        "mpg" | "mpeg" | "vob" => "mpg",
        "ogv" => "ogv",
        "rm" | "rmvb" => "rm",

        // Audio
        "mp3" => "mp3",
        "wav" | "wave" => "wav",
        "flac" => "flac",
        "m4a" | "m4b" => "m4a",
        "aac" => "aac",
        "ogg" | "oga" => "ogg",
        "opus" => "opus",
        "wma" => "wma",
        "aiff" | "aif" => "aiff",
        "amr" => "amr",
        "ape" => "ape",
        "wv" => "wv",
        "m4r" => "m4r",
        "mka" => "mka",
        "ac3" => "ac3",

        // Office documents
        "docx" => "docx",
        "doc" => "doc",
        "odt" => "odt",
        "rtf" => "rtf",
        "xlsx" => "xlsx",
        "xls" => "xls",
        "ods" => "ods",
        "pptx" => "pptx",
        "ppt" => "ppt",
        "odp" => "odp",

        _ => return None,
    })
}

const fn target(id: &'static str, label: &'static str, ext: &'static str, category: FormatCategory, engine: EngineKind) -> TargetFormat {
    TargetFormat { id, label, ext, category, engine }
}

pub(crate) const T_PNG: TargetFormat = target("png", "PNG", "png", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_JPG: TargetFormat = target("jpg", "JPG", "jpg", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_WEBP: TargetFormat = target("webp", "WEBP", "webp", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_BMP: TargetFormat = target("bmp", "BMP", "bmp", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_GIF: TargetFormat = target("gif", "GIF", "gif", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_TIFF: TargetFormat = target("tiff", "TIFF", "tiff", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_ICO: TargetFormat = target("ico", "ICO", "ico", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_TGA: TargetFormat = target("tga", "TGA", "tga", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_QOI: TargetFormat = target("qoi", "QOI", "qoi", FormatCategory::Image, EngineKind::BuiltIn);
pub(crate) const T_AVIF: TargetFormat = target("avif", "AVIF", "avif", FormatCategory::Image, EngineKind::ImageMagick);
pub(crate) const T_PDF: TargetFormat = target("pdf", "PDF", "pdf", FormatCategory::Pdf, EngineKind::BuiltIn);

pub(crate) const T_JSON: TargetFormat = target("json", "JSON", "json", FormatCategory::Data, EngineKind::BuiltIn);
pub(crate) const T_JSONL: TargetFormat = target("jsonl", "JSONL", "jsonl", FormatCategory::Data, EngineKind::BuiltIn);
pub(crate) const T_YAML: TargetFormat = target("yaml", "YAML", "yaml", FormatCategory::Data, EngineKind::BuiltIn);
pub(crate) const T_TOML: TargetFormat = target("toml", "TOML", "toml", FormatCategory::Data, EngineKind::BuiltIn);
pub(crate) const T_XML: TargetFormat = target("xml", "XML", "xml", FormatCategory::Data, EngineKind::BuiltIn);
pub(crate) const T_CSV: TargetFormat = target("csv", "CSV", "csv", FormatCategory::Data, EngineKind::BuiltIn);
pub(crate) const T_TSV: TargetFormat = target("tsv", "TSV", "tsv", FormatCategory::Data, EngineKind::BuiltIn);

pub(crate) const T_HTML: TargetFormat = target("html", "HTML", "html", FormatCategory::Text, EngineKind::BuiltIn);
pub(crate) const T_MD: TargetFormat = target("md", "Markdown", "md", FormatCategory::Text, EngineKind::BuiltIn);
pub(crate) const T_TXT: TargetFormat = target("txt", "TXT", "txt", FormatCategory::Text, EngineKind::BuiltIn);

pub(crate) const T_SRT: TargetFormat = target("srt", "SRT", "srt", FormatCategory::Subtitle, EngineKind::BuiltIn);
pub(crate) const T_VTT: TargetFormat = target("vtt", "WebVTT", "vtt", FormatCategory::Subtitle, EngineKind::BuiltIn);
pub(crate) const T_ASS: TargetFormat = target("ass", "ASS", "ass", FormatCategory::Subtitle, EngineKind::BuiltIn);
pub(crate) const T_LRC: TargetFormat = target("lrc", "LRC", "lrc", FormatCategory::Subtitle, EngineKind::BuiltIn);

pub(crate) const T_ZIP: TargetFormat = target("zip", "ZIP", "zip", FormatCategory::Archive, EngineKind::BuiltIn);
pub(crate) const T_7Z: TargetFormat = target("7z", "7Z", "7z", FormatCategory::Archive, EngineKind::BuiltIn);
pub(crate) const T_TAR_GZ: TargetFormat = target("tar.gz", "TAR.GZ", "tar.gz", FormatCategory::Archive, EngineKind::BuiltIn);
pub(crate) const T_TAR_ZST: TargetFormat = target("tar.zst", "TAR.ZST", "tar.zst", FormatCategory::Archive, EngineKind::BuiltIn);
pub(crate) const T_TAR: TargetFormat = target("tar", "TAR", "tar", FormatCategory::Archive, EngineKind::BuiltIn);

const T_MP4: TargetFormat = target("mp4", "MP4", "mp4", FormatCategory::Video, EngineKind::Ffmpeg);
const T_MKV: TargetFormat = target("mkv", "MKV", "mkv", FormatCategory::Video, EngineKind::Ffmpeg);
const T_MOV: TargetFormat = target("mov", "MOV", "mov", FormatCategory::Video, EngineKind::Ffmpeg);
const T_WEBM: TargetFormat = target("webm", "WEBM", "webm", FormatCategory::Video, EngineKind::Ffmpeg);
const T_AVI: TargetFormat = target("avi", "AVI", "avi", FormatCategory::Video, EngineKind::Ffmpeg);
const T_VIDEO_GIF: TargetFormat = target("gif", "GIF", "gif", FormatCategory::Image, EngineKind::Ffmpeg);

const T_MP3: TargetFormat = target("mp3", "MP3", "mp3", FormatCategory::Audio, EngineKind::Ffmpeg);
const T_M4A: TargetFormat = target("m4a", "M4A", "m4a", FormatCategory::Audio, EngineKind::Ffmpeg);
const T_WAV: TargetFormat = target("wav", "WAV", "wav", FormatCategory::Audio, EngineKind::Ffmpeg);
const T_FLAC: TargetFormat = target("flac", "FLAC", "flac", FormatCategory::Audio, EngineKind::Ffmpeg);
const T_OGG: TargetFormat = target("ogg", "OGG", "ogg", FormatCategory::Audio, EngineKind::Ffmpeg);
const T_OPUS: TargetFormat = target("opus", "OPUS", "opus", FormatCategory::Audio, EngineKind::Ffmpeg);
const T_AAC: TargetFormat = target("aac", "AAC", "aac", FormatCategory::Audio, EngineKind::Ffmpeg);
const T_M4R: TargetFormat = target("m4r", "M4R", "m4r", FormatCategory::Audio, EngineKind::Ffmpeg);

const T_OFFICE_PDF: TargetFormat = target("pdf", "PDF", "pdf", FormatCategory::Pdf, EngineKind::LibreOffice);
const T_DOCX: TargetFormat = target("docx", "DOCX", "docx", FormatCategory::Document, EngineKind::LibreOffice);
const T_ODT: TargetFormat = target("odt", "ODT", "odt", FormatCategory::Document, EngineKind::LibreOffice);
const T_RTF: TargetFormat = target("rtf", "RTF", "rtf", FormatCategory::Document, EngineKind::LibreOffice);
const T_OFFICE_HTML: TargetFormat = target("html", "HTML", "html", FormatCategory::Text, EngineKind::LibreOffice);
const T_OFFICE_TXT: TargetFormat = target("txt", "TXT", "txt", FormatCategory::Text, EngineKind::LibreOffice);
const T_XLSX: TargetFormat = target("xlsx", "XLSX", "xlsx", FormatCategory::Document, EngineKind::LibreOffice);
const T_ODS: TargetFormat = target("ods", "ODS", "ods", FormatCategory::Document, EngineKind::LibreOffice);
const T_OFFICE_CSV: TargetFormat = target("csv", "CSV", "csv", FormatCategory::Data, EngineKind::LibreOffice);
const T_PPTX: TargetFormat = target("pptx", "PPTX", "pptx", FormatCategory::Document, EngineKind::LibreOffice);
const T_ODP: TargetFormat = target("odp", "ODP", "odp", FormatCategory::Document, EngineKind::LibreOffice);

fn raw_targets_for_source(src: &str, has_magick: bool, has_soffice: bool) -> Vec<TargetFormat> {
    match src {
        "png" | "jpg" | "webp" | "bmp" | "gif" | "tiff" | "ico" | "tga" | "qoi" | "ppm" | "dds" | "hdr" | "exr" | "psd" | "heic" | "avif"
        | "jxr" | "raw" | "magick_img" => {
            let mut out = vec![T_PNG, T_JPG, T_WEBP, T_BMP, T_GIF, T_TIFF, T_ICO, T_TGA, T_QOI];
            if has_magick {
                out.push(T_AVIF);
            }
            out.push(T_PDF);
            out
        }
        "svg" => {
            let mut out = vec![T_PNG, T_JPG, T_WEBP, T_BMP, T_ICO, T_TIFF];
            if has_magick {
                out.push(T_AVIF);
            }
            out.push(T_PDF);
            out
        }
        "pdf" => vec![T_PNG, T_JPG, T_WEBP, T_BMP, T_TIFF],
        "json" | "jsonl" | "yaml" | "toml" | "xml" | "csv" | "tsv" => {
            vec![T_JSON, T_JSONL, T_YAML, T_TOML, T_XML, T_CSV, T_TSV]
        }
        "md" => {
            let mut out = vec![T_HTML, T_TXT];
            if has_soffice {
                out.push(T_OFFICE_PDF);
                out.push(T_DOCX);
            }
            out
        }
        "html" => {
            let mut out = vec![T_TXT, T_MD];
            if has_soffice {
                out.push(T_OFFICE_PDF);
                out.push(T_DOCX);
            }
            out
        }
        "txt" => {
            let mut out = vec![T_HTML, T_MD];
            if has_soffice {
                out.push(T_OFFICE_PDF);
            }
            out
        }
        "srt" | "vtt" | "ass" | "lrc" => vec![T_SRT, T_VTT, T_ASS, T_LRC, T_TXT],
        "zip" | "7z" | "rar" | "tar" | "tar.gz" | "tar.zst" | "tar.xz" | "tar.bz2" | "iso" => {
            vec![T_ZIP, T_7Z, T_TAR_GZ, T_TAR_ZST, T_TAR]
        }
        "mp4" | "mkv" | "mov" | "webm" | "avi" | "wmv" | "flv" | "ts" | "3gp" | "mpg" | "ogv" | "rm" => {
            vec![T_MP4, T_MKV, T_MOV, T_WEBM, T_AVI, T_VIDEO_GIF, T_MP3, T_M4A, T_WAV, T_FLAC]
        }
        "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" | "opus" | "wma" | "aiff" | "amr" | "ape" | "wv" | "m4r" | "mka" | "ac3" => {
            vec![T_MP3, T_WAV, T_FLAC, T_M4A, T_OGG, T_OPUS, T_AAC, T_M4R]
        }
        "docx" | "doc" | "odt" | "rtf" => vec![T_OFFICE_PDF, T_DOCX, T_OFFICE_HTML, T_OFFICE_TXT, T_ODT, T_RTF],
        "xlsx" | "xls" | "ods" => vec![T_OFFICE_PDF, T_XLSX, T_OFFICE_CSV, T_OFFICE_HTML, T_ODS],
        "pptx" | "ppt" | "odp" => vec![T_OFFICE_PDF, T_PPTX, T_ODP],
        _ => Vec::new(),
    }
}

/// Computes the common convertible target formats for a list of canonical source format ids.
pub fn targets_for_formats(formats: &[&str]) -> Vec<TargetFormat> {
    targets_for_formats_with(formats, find_magick().is_some(), find_soffice().is_some())
}

pub(crate) fn targets_for_formats_with(formats: &[&str], has_magick: bool, has_soffice: bool) -> Vec<TargetFormat> {
    let Some(&first) = formats.first() else { return Vec::new() };
    let mut common = raw_targets_for_source(first, has_magick, has_soffice);
    if common.is_empty() {
        return Vec::new();
    }
    for &src in &formats[1..] {
        let next = raw_targets_for_source(src, has_magick, has_soffice);
        if next.is_empty() {
            return Vec::new();
        }
        common.retain(|t| next.iter().any(|n| n.id == t.id));
        if common.is_empty() {
            return Vec::new();
        }
    }
    common.retain(|t| !formats.iter().all(|&f| f == t.id));
    common
}

/// Computes the dynamic conversion targets for the currently selected paths in a folder view.
pub fn targets_for_paths(paths: &[PathBuf]) -> Vec<TargetFormat> {
    if paths.is_empty() {
        return Vec::new();
    }
    let mut formats = Vec::with_capacity(paths.len());
    for p in paths {
        if rf_win::ftp::is_ftp(p) {
            return Vec::new();
        }
        if crate::archive_view::split(p).is_some() && !p.is_file() {
            return Vec::new();
        }
        if p.is_dir() {
            return Vec::new();
        }
        let Some(fmt) = detect_format(p) else {
            return Vec::new();
        };
        formats.push(fmt);
    }
    targets_for_formats(&formats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_single_and_compound_extensions() {
        assert_eq!(extension_of(Path::new("photo.JPG")), "jpg");
        assert_eq!(extension_of(Path::new("backup.tar.gz")), "tar.gz");
        assert_eq!(extension_of(Path::new("archive.TAR.ZST")), "tar.zst");
        assert_eq!(stem_of(Path::new("backup.tar.gz")), "backup");
        assert_eq!(stem_of(Path::new("photo.jpeg")), "photo");
        assert_eq!(detect_format(Path::new("photo.JPEG")), Some("jpg"));
        assert_eq!(detect_format(Path::new("backup.tar.gz")), Some("tar.gz"));
        assert_eq!(detect_format(Path::new("library.dll")), None);
    }

    #[test]
    fn dynamic_targets_exclude_self_and_intersect_multi_selection() {
        let png_targets = targets_for_formats_with(&["png"], false, false);
        let ids: Vec<&str> = png_targets.iter().map(|t| t.id).collect();
        assert!(!ids.contains(&"png"), "single PNG must not offer PNG");
        assert!(ids.contains(&"jpg") && ids.contains(&"webp") && ids.contains(&"ico") && ids.contains(&"pdf"));

        let mixed = targets_for_formats_with(&["png", "jpg"], false, false);
        let mixed_ids: Vec<&str> = mixed.iter().map(|t| t.id).collect();
        assert!(mixed_ids.contains(&"png") && mixed_ids.contains(&"jpg") && mixed_ids.contains(&"webp") && mixed_ids.contains(&"pdf"));

        assert!(targets_for_formats_with(&["png", "mp3"], false, false).is_empty());

        let img_pdf = targets_for_formats_with(&["png", "pdf"], false, false);
        let ip_ids: Vec<&str> = img_pdf.iter().map(|t| t.id).collect();
        assert!(ip_ids.contains(&"png") && ip_ids.contains(&"jpg") && ip_ids.contains(&"webp"));
        assert!(!ip_ids.contains(&"pdf"));
    }
}
