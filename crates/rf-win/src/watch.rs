//! Directory change notifications (ReadDirectoryChangesW via `notify`), debounced.
//!
//! All active [`DirWatch`] and [`crate::tree_watch::TreeWatch`] instances register in a
//! process-wide weak table so file operations (`rename`, `move`, `delete`, `recycle`) can
//! synchronously release any `ReadDirectoryChangesW` directory handle under the target paths
//! via [`suspend_under`] and automatically re-arm watchers whose directories still exist afterward.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

struct SlotState {
    watcher: Option<RecommendedWatcher>,
    watching: bool,
}

pub(crate) struct WatchSlot {
    /// Normalized lowercase path (no `\\?\` prefix, no trailing `\`) used for ancestor matching.
    norm_path: String,
    /// Exact path passed to `notify::Watcher::watch` / `unwatch`.
    watch_target: PathBuf,
    mode: RecursiveMode,
    state: Mutex<SlotState>,
}

impl WatchSlot {
    fn suspend(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.watching
            && let Some(w) = st.watcher.as_mut()
        {
            let _ = w.unwatch(&self.watch_target);
            // `ReadDirectoryChangesWatcher::unwatch` posts `Action::Unwatch` without waiting;
            // `configure()` posts behind it on the same FIFO server thread and blocks until
            // `remove_watch` -> `CancelIo` -> `CloseHandle(dir_handle)` has finished.
            let _ = w.configure(notify::Config::default());
            st.watching = false;
        }
    }

    fn resume_if_exists(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.watching
            && self.watch_target.is_dir()
            && let Some(w) = st.watcher.as_mut()
            && w.watch(&self.watch_target, self.mode).is_ok()
        {
            st.watching = true;
        }
    }

    pub(crate) fn stop_and_drop(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.watching
            && let Some(w) = st.watcher.as_mut()
        {
            let _ = w.unwatch(&self.watch_target);
            st.watching = false;
        }
        st.watcher = None;
    }
}

#[derive(Default)]
struct WatchRegistry {
    slots: Vec<Weak<WatchSlot>>,
    suspended: Vec<(u64, Vec<String>)>,
    next_id: u64,
}

fn registry() -> &'static Mutex<WatchRegistry> {
    static REG: OnceLock<Mutex<WatchRegistry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(WatchRegistry::default()))
}

pub(crate) fn norm_watch_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    let s = if let Some(unc) = s.strip_prefix(r"\\?\UNC\").or_else(|| s.strip_prefix(r"\\?\unc\")) {
        format!(r"\\{unc}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    };
    let s = s.replace('/', "\\");
    let trimmed = s.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\").to_ascii_lowercase()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// True when `watched` equals `target` or lies inside `target` (both normalized by [`norm_watch_path`]).
fn is_same_or_under(watched: &str, target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    if watched == target {
        return true;
    }
    if target.ends_with('\\') {
        watched.starts_with(target)
    } else {
        watched.strip_prefix(target).is_some_and(|rest| rest.starts_with('\\'))
    }
}

/// Registers a newly created `RecommendedWatcher` in the global registry and starts watching its target
/// unless an active [`SuspendGuard`] currently protects that path (in which case it starts automatically
/// when the guard drops, if the directory still exists).
pub(crate) fn register_watcher(
    dir: &Path,
    watch_target: PathBuf,
    mode: RecursiveMode,
    mut watcher: RecommendedWatcher,
) -> anyhow::Result<Arc<WatchSlot>> {
    let norm_path = norm_watch_path(dir);
    let blocked = {
        let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.suspended.iter().any(|(_, ps)| ps.iter().any(|p| is_same_or_under(&norm_path, p)))
    };
    let watching = if blocked {
        false
    } else {
        watcher.watch(&watch_target, mode)?;
        true
    };
    let slot = Arc::new(WatchSlot {
        norm_path,
        watch_target,
        mode,
        state: Mutex::new(SlotState { watcher: Some(watcher), watching }),
    });
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.slots.retain(|w| w.strong_count() > 0);
    // Re-check under the registry lock in case a `suspend_under` entered while `watcher.watch` ran.
    let now_blocked = reg.suspended.iter().any(|(_, ps)| ps.iter().any(|p| is_same_or_under(&slot.norm_path, p)));
    reg.slots.push(Arc::downgrade(&slot));
    drop(reg);
    if now_blocked {
        slot.suspend();
    }
    Ok(slot)
}

/// RAII guard returned by [`suspend_under`]: while alive, every `DirWatch` / `TreeWatch` on or inside
/// `paths` has closed its OS directory handle; on drop, surviving directories automatically resume watching.
pub struct SuspendGuard {
    id: Option<u64>,
}

impl Drop for SuspendGuard {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else { return };
        let to_resume: Vec<Arc<WatchSlot>> = {
            let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
            reg.suspended.retain(|(gid, _)| *gid != id);
            reg.slots.retain(|w| w.strong_count() > 0);
            reg.slots
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|slot| !reg.suspended.iter().any(|(_, ps)| ps.iter().any(|p| is_same_or_under(&slot.norm_path, p))))
                .collect()
        };
        for slot in to_resume {
            slot.resume_if_exists();
        }
    }
}

/// Synchronously closes all `DirWatch` and `TreeWatch` OS handles pointing at any path in `paths`
/// (or any subdirectory inside them), so Windows does not reject rename/move/delete with sharing
/// violations caused by rustyfiles' own directory watchers.
pub fn suspend_under(paths: &[PathBuf]) -> SuspendGuard {
    let targets: Vec<String> = paths.iter().map(|p| norm_watch_path(p)).filter(|s| !s.is_empty()).collect();
    if targets.is_empty() {
        return SuspendGuard { id: None };
    }
    let (id, matching): (u64, Vec<Arc<WatchSlot>>) = {
        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.next_id += 1;
        let id = reg.next_id;
        reg.suspended.push((id, targets.clone()));
        reg.slots.retain(|w| w.strong_count() > 0);
        let matching = reg
            .slots
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|slot| targets.iter().any(|t| is_same_or_under(&slot.norm_path, t)))
            .collect();
        (id, matching)
    };
    for slot in matching {
        slot.suspend();
    }
    SuspendGuard { id: Some(id) }
}

/// Keeps the watch alive; drop to stop.
pub struct DirWatch {
    slot: Arc<WatchSlot>,
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        self.slot.stop_and_drop();
    }
}

/// What changed in a watched folder during one burst.
#[derive(Debug, Default, Clone)]
pub struct Changes {
    /// Names (directly in the folder) that were added, removed, renamed from or to, or changed.
    pub names: Vec<String>,
    /// The names can't be told (the system dropped events, too many changed, the folder itself
    /// changed): list the folder again.
    pub rescan: bool,
}

/// More changed names than this in one burst: listing the folder again is cheaper.
const MAX_NAMES: usize = 256;

/// Calls `on_change` (from a background thread) once changes in `dir` pause for `debounce`, and
/// during a burst that never pauses (files renamed in the background without end) at least every
/// `debounce` × 5, so the view never falls behind for long.
pub fn watch_dir(dir: &Path, debounce: Duration, on_change: impl Fn() + Send + Sync + 'static) -> anyhow::Result<DirWatch> {
    watch_dir_mode(dir, RecursiveMode::NonRecursive, debounce, move |_| on_change())
}

/// Like [`watch_dir`], but watches subdirectories as well (e.g. Start Menu `Programs` folders: issue 2662).
pub fn watch_dir_tree(dir: &Path, debounce: Duration, on_change: impl Fn() + Send + Sync + 'static) -> anyhow::Result<DirWatch> {
    watch_dir_mode(dir, RecursiveMode::Recursive, debounce, move |_| on_change())
}

/// [`watch_dir`] telling what changed: the names, or that the folder must be listed again.
pub fn watch_dir_changes(dir: &Path, debounce: Duration, on_change: impl Fn(Changes) + Send + Sync + 'static) -> anyhow::Result<DirWatch> {
    watch_dir_mode(dir, RecursiveMode::NonRecursive, debounce, on_change)
}

fn watch_dir_mode(
    dir: &Path,
    mode: RecursiveMode,
    debounce: Duration,
    on_change: impl Fn(Changes) + Send + Sync + 'static,
) -> anyhow::Result<DirWatch> {
    enum Ev {
        Paths(Vec<std::path::PathBuf>),
        Rescan,
    }
    let (tx, rx) = crossbeam_channel::unbounded::<Ev>();
    let w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
        Ok(ev) => {
            if !matches!(ev.kind, notify::EventKind::Access(_)) {
                let _ = tx.send(if ev.need_rescan() || ev.paths.is_empty() { Ev::Rescan } else { Ev::Paths(ev.paths) });
            }
        }
        Err(_) => {
            let _ = tx.send(Ev::Rescan);
        }
    })?;
    let watched = dir.to_string_lossy().trim_start_matches(r"\\?\").trim_end_matches('\\').to_lowercase();
    let name_of = move |p: &Path| -> Option<String> {
        // a direct child of the folder (anything else, the folder itself included: rescan)
        let parent = p.parent()?.to_string_lossy().trim_start_matches(r"\\?\").trim_end_matches('\\').to_lowercase();
        if parent != watched {
            return None;
        }
        Some(p.file_name()?.to_str()?.to_string())
    };
    // notify opens the directory without the `\\?\` prefix: past MAX_PATH that fails and the
    // view would silently stop updating. Give it the long form there.
    let target = if dir.as_os_str().len() >= 240 {
        use std::os::windows::ffi::OsStringExt;
        let mut long = crate::wide::long_path(dir);
        long.pop(); // NUL
        std::path::PathBuf::from(std::ffi::OsString::from_wide(&long))
    } else {
        dir.to_path_buf()
    };
    let slot = register_watcher(dir, target, mode, w)?;
    let on_change = Arc::new(on_change);
    let max_wait = debounce * 5;
    std::thread::Builder::new().name("rf-watch".into()).spawn(move || {
        while let Ok(first) = rx.recv() {
            let mut ch = Changes::default();
            let mut seen = std::collections::HashSet::new();
            let mut take = |ev: Ev, ch: &mut Changes| match ev {
                Ev::Rescan => ch.rescan = true,
                Ev::Paths(ps) => {
                    for p in ps {
                        match name_of(&p) {
                            Some(n) if !ch.rescan => {
                                if seen.insert(n.clone()) {
                                    ch.names.push(n);
                                }
                                if ch.names.len() > MAX_NAMES {
                                    ch.rescan = true;
                                }
                            }
                            Some(_) => {}
                            None => ch.rescan = true,
                        }
                    }
                }
            };
            take(first, &mut ch);
            // swallow the burst, but not for longer than max_wait
            let burst = std::time::Instant::now();
            loop {
                let left = max_wait.saturating_sub(burst.elapsed());
                if left.is_zero() {
                    break;
                }
                match rx.recv_timeout(debounce.min(left)) {
                    Ok(ev) => take(ev, &mut ch),
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => break,
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                }
            }
            if ch.rescan {
                ch.names.clear();
            }
            on_change(ch);
        }
    })?;
    Ok(DirWatch { slot })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    /// The changed names come with the report: an added, a renamed and a deleted file.
    #[test]
    fn reports_the_changed_names() {
        let dir = std::env::temp_dir().join(format!("rf-watch-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("eski.txt"), b"x").unwrap();
        std::fs::write(dir.join("silinecek.txt"), b"x").unwrap();
        let got = Arc::new(std::sync::Mutex::new(Vec::<Changes>::new()));
        let g2 = got.clone();
        let _w = watch_dir_changes(&dir, Duration::from_millis(100), move |c| g2.lock().unwrap().push(c)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(dir.join("yeni şarkı.txt"), b"x").unwrap();
        std::fs::rename(dir.join("eski.txt"), dir.join("Yeni Ad.txt")).unwrap();
        std::fs::remove_file(dir.join("silinecek.txt")).unwrap();
        let start = Instant::now();
        let mut names = std::collections::BTreeSet::new();
        while start.elapsed() < Duration::from_secs(3) {
            for c in got.lock().unwrap().iter() {
                assert!(!c.rescan, "{c:?}");
                names.extend(c.names.iter().cloned());
            }
            if names.len() >= 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let want: std::collections::BTreeSet<String> = ["yeni şarkı.txt", "eski.txt", "Yeni Ad.txt", "silinecek.txt"].iter().map(|s| s.to_string()).collect();
        assert_eq!(names, want);
        // and each reads back as listed: present or gone
        assert!(crate::stat_entry(&dir, "Yeni Ad.txt").unwrap().is_some());
        assert!(crate::stat_entry(&dir, "silinecek.txt").unwrap().is_none());
        assert_eq!(&*crate::stat_entry(&dir, "yeni ad.txt").unwrap().unwrap().name, "Yeni Ad.txt");
        drop(_w);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_burst_without_pause_still_reports() {
        let dir = std::env::temp_dir().join(format!("rf-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let last_call = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let (c2, l2) = (calls.clone(), last_call.clone());
        let _w = watch_dir(&dir, Duration::from_millis(150), move || {
            c2.fetch_add(1, Ordering::Relaxed);
            *l2.lock().unwrap() = Some(Instant::now());
        })
        .unwrap();
        // a change every 30 ms for 2 s: never 150 ms of quiet
        let start = Instant::now();
        let mut i = 0;
        let mut last_write = start;
        while start.elapsed() < Duration::from_secs(2) {
            std::fs::write(dir.join(format!("f{}.txt", i % 50)), format!("{i}")).unwrap();
            last_write = Instant::now();
            i += 1;
            std::thread::sleep(Duration::from_millis(30));
        }
        let during = calls.load(Ordering::Relaxed);
        assert!(during >= 2, "reported {during} times during a 2 s burst");
        // and the burst's last change is reported once it settles. (Not "one more report after the burst": the report that
        // max_wait forces may fall in the burst's last 30 ms and already hold its last change; then no other comes.)
        std::thread::sleep(Duration::from_millis(400));
        let last = last_call.lock().unwrap().expect("reported");
        assert!(last > last_write, "the burst's last change was not reported");
        drop(_w);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suspend_under_releases_watched_dir_for_rename_and_resumes_surviving_watch() {
        let root = std::env::temp_dir().join(format!("rf-watch-suspend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let parent = root.join("Texture");
        let child = parent.join("textures");
        let keep = root.join("keep");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&keep).unwrap();

        // Watching a child folder blocks renaming its ancestor (`Texture`) on Windows NTFS.
        let _w_child = watch_dir(&child, Duration::from_millis(80), || {}).unwrap();
        let keep_hits = Arc::new(AtomicUsize::new(0));
        let k2 = keep_hits.clone();
        let _w_keep = watch_dir(&keep, Duration::from_millis(80), move || {
            k2.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();

        let renamed = root.join("TextureRenamed");
        assert!(std::fs::rename(&parent, &renamed).is_err(), "expected active child DirWatch to block ancestor rename");

        // Suspending under `parent` synchronously closes the child watcher handle so rename succeeds immediately.
        {
            let _guard = suspend_under(&[parent.clone(), keep.clone()]);
            std::fs::rename(&parent, &renamed).expect("rename should succeed once watcher is suspended");
        }
        assert!(renamed.is_dir());
        assert!(!parent.exists());

        // Surviving watched directory (`keep`) automatically resumed after the guard dropped.
        std::thread::sleep(Duration::from_millis(80));
        std::fs::write(keep.join("ping.txt"), b"ok").unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) && keep_hits.load(Ordering::Relaxed) == 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(keep_hits.load(Ordering::Relaxed) > 0, "surviving watcher did not resume after SuspendGuard drop");

        drop(_w_child);
        drop(_w_keep);
        let _ = std::fs::remove_dir_all(&root);
    }
}
