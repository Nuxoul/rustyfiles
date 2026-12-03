//! Archive-to-archive repacking via `rf-archive`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};

use super::TempDirGuard;
use crate::t;

pub(crate) fn convert_archive(src: &Path, target_id: &str, dest: &Path, cancel: &AtomicBool) -> Result<()> {
    let format = match target_id {
        "zip" => rf_archive::Format::Zip,
        "7z" => rf_archive::Format::SevenZ,
        "tar.gz" => rf_archive::Format::TarGz,
        "tar.zst" => rf_archive::Format::TarZst,
        "tar" => rf_archive::Format::Tar,
        _ => bail!("unsupported archive target: {target_id}"),
    };
    let tmp = TempDirGuard::new("rf-arc-conv")?;
    let opts = crate::archive_view::options(src);
    let mut noop = |_: rf_archive::Progress| {};
    rf_archive::extract_with(src, tmp.path(), &opts, &mut noop, &|| cancel.load(Ordering::Relaxed))?;

    let mut top_entries: Vec<PathBuf> = fs::read_dir(tmp.path())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    top_entries.sort();
    if top_entries.is_empty() {
        bail!("{}", t!("Arşiv boş"));
    }
    rf_archive::compress_with(
        &top_entries,
        dest,
        format,
        5,
        &rf_archive::CompressOptions::default(),
        &mut noop,
        &|| cancel.load(Ordering::Relaxed),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::formats::*;
    use super::super::{TempDirGuard, convert_file};
    use super::*;

    #[test]
    fn repacks_zip_archive_to_7z_and_tar_gz() {
        let dir = TempDirGuard::new("rf-conv-test-arc").unwrap();
        let src_file = dir.path().join("hello.txt");
        fs::write(&src_file, b"rustyfiles archive convert test").unwrap();
        let zip_path = dir.path().join("bundle.zip");
        let mut noop = |_: rf_archive::Progress| {};
        rf_archive::compress(&[src_file], &zip_path, rf_archive::Format::Zip, 5, &mut noop, &|| false).unwrap();

        let cancel = AtomicBool::new(false);
        let z7 = convert_file(&zip_path, "zip", T_7Z, &cancel).unwrap();
        assert!(z7[0].is_file());
        let entries = rf_archive::list(&z7[0]).unwrap();
        assert!(entries.iter().any(|e| e.path.ends_with("hello.txt")));

        let tgz = convert_file(&z7[0], "7z", T_TAR_GZ, &cancel).unwrap();
        assert!(tgz[0].is_file());
        let tgz_entries = rf_archive::list(&tgz[0]).unwrap();
        assert!(tgz_entries.iter().any(|e| e.path.ends_with("hello.txt")));
    }
}
