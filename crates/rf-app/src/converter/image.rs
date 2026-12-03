//! Raster / SVG image conversion, pure-Rust Image-to-PDF writer, and WinRT PDF-to-Images renderer.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, RgbaImage};

use super::formats::TargetFormat;
use super::tools::{convert_with_magick, find_magick};
use super::{TempDirGuard, unique_output_path};
use crate::t;

fn decode_to_rgba(src: &Path, src_fmt: &str, cancel: &AtomicBool) -> Result<RgbaImage> {
    if src_fmt != "magick_img" {
        if let Ok(decoded) = rf_win::look::decode::decode_picture(src, 16384) {
            if let Some((bgra, _)) = decoded.frames.into_iter().next() {
                let mut data = bgra.data;
                for px in data.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                if let Some(rgba) = RgbaImage::from_raw(bgra.width, bgra.height, data) {
                    return Ok(rgba);
                }
            }
        }
    }
    if find_magick().is_some() {
        let tmp = TempDirGuard::new("rf-imgdec")?;
        let png = tmp.path().join("decoded.png");
        convert_with_magick(src, &png, cancel)?;
        let img = image::open(&png).context("read decoded PNG")?;
        return Ok(img.into_rgba8());
    }
    Err(anyhow!("{}: {}", t!("Görüntü çözümlenemedi"), src.display()))
}

fn flatten_on_white(rgba: &RgbaImage) -> RgbImage {
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        if a == 255 {
            rgb.put_pixel(x, y, Rgb([r, g, b]));
        } else if a == 0 {
            rgb.put_pixel(x, y, Rgb([255, 255, 255]));
        } else {
            let alpha = u16::from(a);
            let inv = 255 - alpha;
            let blend = |c: u8| ((u16::from(c) * alpha + 255 * inv + 127) / 255) as u8;
            rgb.put_pixel(x, y, Rgb([blend(r), blend(g), blend(b)]));
        }
    }
    rgb
}

fn fit_within(rgba: &RgbaImage, max_side: u32) -> RgbaImage {
    let (w, h) = rgba.dimensions();
    if w <= max_side && h <= max_side {
        return rgba.clone();
    }
    let scale = max_side as f64 / w.max(h) as f64;
    let nw = ((w as f64 * scale).round() as u32).clamp(1, max_side);
    let nh = ((h as f64 * scale).round() as u32).clamp(1, max_side);
    image::imageops::resize(rgba, nw, nh, image::imageops::FilterType::Lanczos3)
}

fn save_rgba(rgba: &RgbaImage, target_id: &str, dest: &Path) -> Result<()> {
    match target_id {
        "png" => {
            DynamicImage::ImageRgba8(rgba.clone()).save_with_format(dest, ImageFormat::Png)?;
        }
        "jpg" => {
            let rgb = flatten_on_white(rgba);
            let file = File::create(dest)?;
            let mut w = BufWriter::new(file);
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut w, 92);
            enc.encode_image(&DynamicImage::ImageRgb8(rgb))?;
            w.flush()?;
        }
        "webp" => {
            DynamicImage::ImageRgba8(rgba.clone()).save_with_format(dest, ImageFormat::WebP)?;
        }
        "bmp" => {
            let rgb = flatten_on_white(rgba);
            DynamicImage::ImageRgb8(rgb).save_with_format(dest, ImageFormat::Bmp)?;
        }
        "gif" => {
            DynamicImage::ImageRgba8(rgba.clone()).save_with_format(dest, ImageFormat::Gif)?;
        }
        "tiff" => {
            DynamicImage::ImageRgba8(rgba.clone()).save_with_format(dest, ImageFormat::Tiff)?;
        }
        "ico" => {
            let fitted = fit_within(rgba, 256);
            DynamicImage::ImageRgba8(fitted).save_with_format(dest, ImageFormat::Ico)?;
        }
        "tga" => {
            DynamicImage::ImageRgba8(rgba.clone()).save_with_format(dest, ImageFormat::Tga)?;
        }
        "qoi" => {
            DynamicImage::ImageRgba8(rgba.clone()).save_with_format(dest, ImageFormat::Qoi)?;
        }
        "pdf" => {
            write_image_pdf(rgba, dest)?;
        }
        other => bail!("unsupported image target: {other}"),
    }
    Ok(())
}

pub(crate) fn convert_image(src: &Path, src_fmt: &str, target_id: &str, dest: &Path, cancel: &AtomicBool) -> Result<()> {
    let rgba = decode_to_rgba(src, src_fmt, cancel)?;
    if cancel.load(Ordering::Relaxed) {
        bail!("{}", t!("İptal edildi"));
    }
    save_rgba(&rgba, target_id, dest)
}

/// Writes a valid single-page PDF 1.4 document embedding `rgba` as a JPEG XObject.
fn write_image_pdf(rgba: &RgbaImage, dest: &Path) -> Result<()> {
    let rgb = flatten_on_white(rgba);
    let (w, h) = rgb.dimensions();
    let mut jpeg_bytes = Vec::new();
    {
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 92);
        enc.encode_image(&DynamicImage::ImageRgb8(rgb))?;
    }
    let pw = (f64::from(w) * 72.0 / 96.0).max(1.0);
    let ph = (f64::from(h) * 72.0 / 96.0).max(1.0);
    let content = format!("q {pw:.2} 0 0 {ph:.2} 0 0 cm /Im0 Do Q");

    let mut out = Vec::with_capacity(jpeg_bytes.len() + 1024);
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets = Vec::with_capacity(5);

    let push_obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, id: usize, body: &[u8]| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };

    push_obj(&mut out, &mut offsets, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    push_obj(&mut out, &mut offsets, 2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    let page_dict = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw:.2} {ph:.2}] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>"
    );
    push_obj(&mut out, &mut offsets, 3, page_dict.as_bytes());

    offsets.push(out.len());
    out.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            jpeg_bytes.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(&jpeg_bytes);
    out.extend_from_slice(b"\nendstream\nendobj\n");

    let content_obj = format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len());
    push_obj(&mut out, &mut offsets, 5, content_obj.as_bytes());

    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );
    fs::write(dest, out)?;
    Ok(())
}

pub(crate) fn convert_pdf_to_images(
    src: &Path,
    target: TargetFormat,
    dest_dir: &Path,
    stem: &str,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>> {
    let pdf = rf_win::look::pdf::Pdf::open(src, None)?;
    let count = pdf.page_count();
    if count == 0 {
        bail!("PDF has no pages");
    }
    let digits = count.to_string().len().max(2);
    let mut outputs = Vec::with_capacity(count as usize);
    for i in 0..count {
        if cancel.load(Ordering::Relaxed) {
            bail!("{}", t!("İptal edildi"));
        }
        let width = pdf
            .page_size(i)
            .map(|(w, _)| ((w * 2.0).round() as u32).clamp(64, rf_win::look::pdf::MAX_WIDTH))
            .unwrap_or(1600);
        let bgra = pdf.render(i, width)?;
        let mut data = bgra.data;
        for px in data.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let rgba = RgbaImage::from_raw(bgra.width, bgra.height, data).ok_or_else(|| anyhow!("invalid PDF page pixels"))?;
        let page_stem = if count == 1 {
            stem.to_string()
        } else {
            format!("{stem}_p{:0digits$}", i + 1)
        };
        let dest = unique_output_path(dest_dir, &page_stem, target.ext, src);
        save_rgba(&rgba, target.id, &dest)?;
        outputs.push(dest);
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::super::convert_file;
    use super::super::formats::*;
    use super::*;

    #[test]
    fn converts_raster_images_and_round_trips_pdf() {
        let dir = TempDirGuard::new("rf-conv-test-img").unwrap();
        let src = dir.path().join("sample.png");
        let mut img = RgbaImage::new(300, 150);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = if x < 150 {
                image::Rgba([220, 40, 60, 255])
            } else if y < 75 {
                image::Rgba([40, 120, 220, 128])
            } else {
                image::Rgba([0, 0, 0, 0])
            };
        }
        img.save(&src).unwrap();

        let cancel = AtomicBool::new(false);
        for t in [T_JPG, T_WEBP, T_BMP, T_GIF, T_TIFF, T_ICO, T_TGA, T_QOI, T_PDF] {
            let outs = convert_file(&src, "png", t, &cancel).unwrap_or_else(|e| panic!("png -> {}: {e:#}", t.id));
            assert_eq!(outs.len(), 1);
            assert!(outs[0].is_file());
            assert!(fs::metadata(&outs[0]).unwrap().len() > 0);
        }

        let ico = image::open(dir.path().join("sample.ico")).unwrap();
        assert!(ico.width() <= 256 && ico.height() <= 256);

        let jpg = image::open(dir.path().join("sample.jpg")).unwrap().into_rgb8();
        let corner = jpg.get_pixel(290, 140).0;
        assert!(corner[0] > 240 && corner[1] > 240 && corner[2] > 240);

        let pdf_path = dir.path().join("sample.pdf");
        let rendered = convert_file(&pdf_path, "pdf", T_PNG, &cancel).unwrap();
        assert_eq!(rendered.len(), 1);
        let page_img = image::open(&rendered[0]).unwrap();
        assert!(page_img.width() >= 64 && page_img.height() >= 32);
    }

    #[test]
    fn converts_svg_to_png_and_ico() {
        let dir = TempDirGuard::new("rf-conv-test-svg").unwrap();
        let svg_path = dir.path().join("icon.svg");
        fs::write(
            &svg_path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 32 32"><rect width="32" height="32" rx="6" fill="#2563eb"/><circle cx="16" cy="16" r="8" fill="#ffffff"/></svg>"##,
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let png = convert_file(&svg_path, "svg", T_PNG, &cancel).unwrap();
        let decoded = image::open(&png[0]).unwrap();
        assert!(decoded.width() >= 32 && decoded.height() >= 32);

        let ico = convert_file(&svg_path, "svg", T_ICO, &cancel).unwrap();
        let ico_img = image::open(&ico[0]).unwrap();
        assert!(ico_img.width() <= 256 && ico_img.height() <= 256);
    }
}
