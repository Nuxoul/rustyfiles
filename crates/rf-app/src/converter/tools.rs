//! External conversion engine discovery (FFmpeg, ImageMagick, LibreOffice) and cancellable process execution.

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use super::formats::TargetFormat;
use super::{TempDirGuard, unique_output_path};
use crate::t;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct ToolCache {
    checked_at: Instant,
    path: Option<PathBuf>,
}

fn cached_probe(slot: &Mutex<Option<ToolCache>>, probe: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = guard.as_ref() {
        if c.path.is_some() || c.checked_at.elapsed() < Duration::from_secs(30) {
            return c.path.clone();
        }
    }
    let found = probe();
    *guard = Some(ToolCache { checked_at: Instant::now(), path: found.clone() });
    found
}

fn find_in_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    static CACHE: Mutex<Option<ToolCache>> = Mutex::new(None);
    cached_probe(&CACHE, || {
        if let Some(p) = find_in_path("ffmpeg.exe") {
            return Some(p);
        }
        let mut candidates = vec![
            PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"),
            PathBuf::from(r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"),
            PathBuf::from(r"C:\ProgramData\chocolatey\bin\ffmpeg.exe"),
        ];
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            candidates.push(PathBuf::from(&profile).join(r"scoop\shims\ffmpeg.exe"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(&local).join(r"Filee\engines\ffmpeg\ffmpeg.exe"));
            candidates.push(PathBuf::from(&local).join(r"Microsoft\WinGet\Links\ffmpeg.exe"));
        }
        if let Some(roaming) = std::env::var_os("APPDATA") {
            candidates.push(PathBuf::from(&roaming).join(r"Filee\engines\ffmpeg\ffmpeg.exe"));
        }
        candidates.into_iter().find(|p| p.is_file())
    })
}

pub fn find_magick() -> Option<PathBuf> {
    static CACHE: Mutex<Option<ToolCache>> = Mutex::new(None);
    cached_probe(&CACHE, || {
        if let Some(p) = find_in_path("magick.exe") {
            return Some(p);
        }
        for root in [r"C:\Program Files", r"D:\Program Files"] {
            if let Ok(entries) = fs::read_dir(root) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().to_ascii_lowercase().starts_with("imagemagick") {
                        let cand = entry.path().join("magick.exe");
                        if cand.is_file() {
                            return Some(cand);
                        }
                    }
                }
            }
        }
        None
    })
}

pub fn find_soffice() -> Option<PathBuf> {
    static CACHE: Mutex<Option<ToolCache>> = Mutex::new(None);
    cached_probe(&CACHE, || {
        if let Some(p) = find_in_path("soffice.exe") {
            return Some(p);
        }
        let candidates = [
            PathBuf::from(r"C:\Program Files\LibreOffice\program\soffice.exe"),
            PathBuf::from(r"C:\Program Files (x86)\LibreOffice\program\soffice.exe"),
            PathBuf::from(r"D:\Program Files\LibreOffice\program\soffice.exe"),
        ];
        candidates.into_iter().find(|p| p.is_file())
    })
}

fn run_command_cancellable(cmd: &mut Command, cancel: &AtomicBool) -> Result<()> {
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("start converter tool")?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{}", t!("İptal edildi"));
        }
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            let out = child.wait_with_output()?;
            let err = String::from_utf8_lossy(&out.stderr);
            let msg = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("conversion failed").trim();
            bail!("{msg}");
        }
        std::thread::sleep(Duration::from_millis(60));
    }
}

pub(crate) fn convert_with_magick(src: &Path, dest: &Path, cancel: &AtomicBool) -> Result<()> {
    let Some(exe) = find_magick() else {
        bail!("{}", t!("ImageMagick bulunamadı. Bu biçim için ImageMagick yükleyin."));
    };
    let mut cmd = Command::new(exe);
    cmd.arg(src).arg(dest);
    run_command_cancellable(&mut cmd, cancel)
}

pub(crate) fn convert_with_ffmpeg(src: &Path, target: TargetFormat, dest: &Path, cancel: &AtomicBool) -> Result<()> {
    let Some(exe) = find_ffmpeg() else {
        bail!("{}", t!("FFmpeg bulunamadı. Ses ve video dönüştürmek için FFmpeg yükleyin (winget install Gyan.FFmpeg)."));
    };
    let mut cmd = Command::new(exe);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"]).arg(src);
    match target.id {
        "mp4" | "mov" => {
            cmd.args(["-c:v", "libx264", "-crf", "22", "-preset", "medium", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"]);
        }
        "mkv" => {
            cmd.args(["-c:v", "libx264", "-crf", "22", "-preset", "medium", "-c:a", "aac", "-b:a", "192k"]);
        }
        "webm" => {
            cmd.args(["-c:v", "libvpx-vp9", "-crf", "32", "-b:v", "0", "-c:a", "libopus", "-b:a", "128k"]);
        }
        "avi" => {
            cmd.args(["-c:v", "mpeg4", "-q:v", "4", "-c:a", "libmp3lame", "-b:a", "192k"]);
        }
        "gif" => {
            cmd.args([
                "-vf",
                "fps=12,scale='min(480,iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse",
                "-loop",
                "0",
            ]);
        }
        "mp3" => {
            cmd.args(["-vn", "-c:a", "libmp3lame", "-b:a", "192k"]);
        }
        "m4a" | "m4r" => {
            cmd.args(["-vn", "-c:a", "aac", "-b:a", "192k"]);
            if target.id == "m4r" {
                cmd.args(["-f", "ipod"]);
            }
        }
        "aac" => {
            cmd.args(["-vn", "-c:a", "aac", "-b:a", "192k"]);
        }
        "wav" => {
            cmd.args(["-vn", "-c:a", "pcm_s16le"]);
        }
        "flac" => {
            cmd.args(["-vn", "-c:a", "flac"]);
        }
        "ogg" => {
            cmd.args(["-vn", "-c:a", "libvorbis", "-q:a", "5"]);
        }
        "opus" => {
            cmd.args(["-vn", "-c:a", "libopus", "-b:a", "128k"]);
        }
        _ => bail!("unsupported ffmpeg target: {}", target.id),
    }
    cmd.arg(dest);
    run_command_cancellable(&mut cmd, cancel)
}

pub(crate) fn convert_with_soffice(
    src: &Path,
    target: TargetFormat,
    dest_dir: &Path,
    stem: &str,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>> {
    let Some(exe) = find_soffice() else {
        bail!("{}", t!("LibreOffice bulunamadı. Ofis belgelerini dönüştürmek için LibreOffice yükleyin."));
    };
    let tmp = TempDirGuard::new("rf-office")?;
    let profile = tmp.path().join("profile");
    let out_dir = tmp.path().join("out");
    fs::create_dir_all(&profile)?;
    fs::create_dir_all(&out_dir)?;
    let profile_url = format!("file:///{}", profile.to_string_lossy().replace('\\', "/"));

    let mut cmd = Command::new(exe);
    cmd.arg("--headless")
        .arg("--nologo")
        .arg("--nodefault")
        .arg("--nofirststartwizard")
        .arg(format!("-env:UserInstallation={profile_url}"))
        .arg("--convert-to")
        .arg(target.ext)
        .arg("--outdir")
        .arg(&out_dir)
        .arg(src);
    run_command_cancellable(&mut cmd, cancel)?;

    let produced = fs::read_dir(&out_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.is_file())
        .ok_or_else(|| anyhow!("LibreOffice produced no output file"))?;
    let dest = unique_output_path(dest_dir, stem, target.ext, src);
    if fs::rename(&produced, &dest).is_err() {
        fs::copy(&produced, &dest)?;
        let _ = fs::remove_file(&produced);
    }
    Ok(vec![dest])
}
