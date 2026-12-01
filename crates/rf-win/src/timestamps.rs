//! Batch modify file & folder timestamps (Created / Modified) via Win32 `SetFileTime`.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, FILETIME};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, GetFileTime, OPEN_EXISTING, SetFileTime,
};
use windows::core::PCWSTR;

use crate::wide::wide;

/// 100-ns ticks between 1601-01-01 (Win32 FILETIME epoch) and 1970-01-01 (Unix epoch).
const EPOCH_DIFF_100NS: i128 = 116_444_736_000_000_000;

/// How to compute the new timestamp for each item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeMode {
    /// Set to current wall-clock UTC time.
    Now,
    /// Set to a specific UTC timestamp (milliseconds since Unix epoch).
    FixedUnixMs(i64),
    /// Shift each item's existing timestamp by a signed delta in seconds (`+` forward, `-` backward).
    ShiftSeconds(i64),
}

/// Parameters for a batch timestamp update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimestampEdit {
    pub set_modified: bool,
    pub set_created: bool,
    pub mode: TimeMode,
}

pub fn unix_ms_to_filetime(unix_ms: i64) -> FILETIME {
    let ticks = (EPOCH_DIFF_100NS + i128::from(unix_ms) * 10_000).clamp(0, u64::MAX as i128) as u64;
    FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 }
}

pub fn filetime_to_unix_ms(ft: FILETIME) -> i64 {
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    ((i128::from(ticks) - EPOCH_DIFF_100NS) / 10_000) as i64
}

fn shift_filetime(ft: FILETIME, delta_secs: i64) -> FILETIME {
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    let shifted = (i128::from(ticks) + i128::from(delta_secs) * 10_000_000).clamp(0, u64::MAX as i128) as u64;
    FILETIME { dwLowDateTime: shifted as u32, dwHighDateTime: (shifted >> 32) as u32 }
}

fn now_filetime() -> FILETIME {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    unix_ms_to_filetime(ms)
}

/// Applies `edit` to a single file or directory.
pub fn apply_one(path: &Path, edit: &TimestampEdit) -> anyhow::Result<()> {
    if !edit.set_modified && !edit.set_created {
        return Ok(());
    }
    let wpath = wide(path);
    let access = (FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES).0;
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wpath.as_ptr()),
            access,
            share,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )?
    };
    struct HandleGuard(windows::Win32::Foundation::HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let guard = HandleGuard(handle);

    let mut cur_created = FILETIME::default();
    let mut cur_accessed = FILETIME::default();
    let mut cur_written = FILETIME::default();
    if matches!(edit.mode, TimeMode::ShiftSeconds(_)) {
        unsafe {
            GetFileTime(guard.0, Some(&mut cur_created), Some(&mut cur_accessed), Some(&mut cur_written))?;
        }
    }

    let target_ft = match edit.mode {
        TimeMode::Now => Some(now_filetime()),
        TimeMode::FixedUnixMs(ms) => Some(unix_ms_to_filetime(ms)),
        TimeMode::ShiftSeconds(_) => None,
    };

    let new_created = edit.set_created.then(|| match edit.mode {
        TimeMode::ShiftSeconds(s) => shift_filetime(cur_created, s),
        _ => target_ft.unwrap(),
    });
    let new_written = edit.set_modified.then(|| match edit.mode {
        TimeMode::ShiftSeconds(s) => shift_filetime(cur_written, s),
        _ => target_ft.unwrap(),
    });

    unsafe {
        SetFileTime(
            guard.0,
            new_created.as_ref().map(|ft| ft as *const FILETIME),
            None,
            new_written.as_ref().map(|ft| ft as *const FILETIME),
        )?;
    }
    Ok(())
}

/// Applies `edit` across all `paths`, returning `(succeeded_count, errors)`.
pub fn apply_timestamps(paths: &[PathBuf], edit: &TimestampEdit) -> (usize, Vec<(PathBuf, String)>) {
    let mut ok = 0usize;
    let mut errs = Vec::new();
    for p in paths {
        match apply_one(p, edit) {
            Ok(()) => ok += 1,
            Err(e) => errs.push((p.clone(), e.to_string())),
        }
    }
    (ok, errs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::MetadataExt;

    #[test]
    fn set_and_shift_file_and_dir_timestamps() {
        let dir = std::env::temp_dir().join(format!("rf-ts-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.txt");
        std::fs::write(&file, b"hello").unwrap();

        // 2024-06-15 12:30:00 UTC in ms
        let target_ms: i64 = 1_718_454_600_000;
        let (ok, errs) = apply_timestamps(
            &[file.clone(), dir.clone()],
            &TimestampEdit { set_modified: true, set_created: true, mode: TimeMode::FixedUnixMs(target_ms) },
        );
        assert_eq!(ok, 2);
        assert!(errs.is_empty());

        let m = std::fs::metadata(&file).unwrap();
        let read_mod = filetime_to_unix_ms(FILETIME {
            dwLowDateTime: m.last_write_time() as u32,
            dwHighDateTime: (m.last_write_time() >> 32) as u32,
        });
        let read_cre = filetime_to_unix_ms(FILETIME {
            dwLowDateTime: m.creation_time() as u32,
            dwHighDateTime: (m.creation_time() >> 32) as u32,
        });
        assert!((read_mod - target_ms).abs() < 1000);
        assert!((read_cre - target_ms).abs() < 1000);

        // Shift modified forward by +3600s (1 hour), leave created unchanged.
        let (ok, errs) = apply_timestamps(
            std::slice::from_ref(&file),
            &TimestampEdit { set_modified: true, set_created: false, mode: TimeMode::ShiftSeconds(3600) },
        );
        assert_eq!(ok, 1);
        assert!(errs.is_empty());
        let m2 = std::fs::metadata(&file).unwrap();
        let read_mod2 = filetime_to_unix_ms(FILETIME {
            dwLowDateTime: m2.last_write_time() as u32,
            dwHighDateTime: (m2.last_write_time() >> 32) as u32,
        });
        assert!((read_mod2 - (target_ms + 3_600_000)).abs() < 1000);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
