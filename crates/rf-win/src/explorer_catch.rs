//! Explorer windows that other programs open, taken over: the window is suppressed before it paints,
//! read (its folder and the selected item), closed, and the same place is opened in rustyfiles.
//!
//! WHY (issue 37: download managers, browsers, chat apps, etc. open File Explorer for "Open file location"
//! via `SHOpenFolderAndSelectItems` or `explorer.exe /select,"<file>"` by name, bypassing registry handlers).
//!
//! HOW. A WinEvent hook (`EVENT_OBJECT_CREATE..=EVENT_OBJECT_SHOW`, out-of-context, no code injected into
//! Explorer) intercepts brand-new top-level `CabinetWClass` frames before they become visible, sets layered
//! alpha = 0 (without altering Explorer's saved window geometry), and polls `IShellWindows` every 25 ms:
//! - As soon as a file-system folder + selected item appear, the invisible Explorer window is closed immediately
//!   and handed straight to rustyfiles with zero visible flash.
//! - If a file-system folder appears without a selection yet, a brief grace window (`SELECT_GRACE`) allows
//!   `/select` selection to populate before taking over the folder.
//! - Non-file-system shell pages (This PC, Control Panel, Recycle Bin, Network) are restored to full opacity
//!   immediately (~50 ms) with their exact original style and position.
//! - Every window opened while rustyfiles itself is launching Explorer ([`quiet_for`]) is never touched.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_SHOW, GA_ROOT, GWL_EXSTYLE, GetAncestor,
    GetMessageW, GetWindowLongPtrW, IsWindow, KillTimer, LWA_ALPHA, MSG, OBJID_WINDOW, PostMessageW,
    SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, TranslateMessage, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_CLOSE, WM_TIMER, WS_EX_LAYERED,
};

/// Where an Explorer window was: its folder, and the item selected in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caught {
    pub folder: PathBuf,
    pub selected: Option<PathBuf>,
}

/// Result of probing an Explorer window via `IShellWindows`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerProbe {
    /// Explorer hasn't registered its shell view yet; keep polling.
    Pending,
    /// Explorer is showing a virtual shell namespace (This PC, Control Panel, etc.) — leave it alone.
    NonFileSystem,
    /// Explorer is showing a real file-system folder (with optional selected item).
    FileSystem(Caught),
}

static ON: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
/// Until when (milliseconds since 1970) a new Explorer window is left alone: rustyfiles is opening one itself.
static QUIET_UNTIL: AtomicU64 = AtomicU64::new(0);
static HANDLER: Mutex<Option<Box<dyn Fn(Caught) + Send>>> = Mutex::new(None);

/// Polling interval while one or more Explorer windows are being inspected (0 idle wakeups when empty).
const POLL_MS: u32 = 25;
/// Brief grace window after a file-system folder appears without a selection so `/select,<file>` can finish selecting.
const SELECT_GRACE: Duration = Duration::from_millis(160);
/// Hard cap before restoring visibility on an Explorer window whose view never resolved.
const GIVE_UP: Duration = Duration::from_millis(1500);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Leaves the Explorer windows that appear in the next `d` alone: rustyfiles is opening Explorer itself (a place it hands back,
/// "Open in File Explorer").
pub fn quiet_for(d: Duration) {
    QUIET_UNTIL.store(now_ms() + d.as_millis() as u64, Ordering::Relaxed);
}

/// Switches the taking over on or off. The first switch on starts the watching thread; `found` is called (on that thread) for
/// every window taken over, after it was closed.
pub fn set(on: bool, found: impl Fn(Caught) + Send + 'static) {
    ON.store(on, Ordering::Relaxed);
    if !on {
        return;
    }
    if let Ok(mut h) = HANDLER.lock() {
        *h = Some(Box::new(found));
    }
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::Builder::new().name("explorer-catch".into()).spawn(run).ok();
}

#[derive(Clone, Debug)]
struct PendingWindow {
    hwnd: isize,
    first_seen: Instant,
    folder_seen_at: Option<Instant>,
    last_caught: Option<Caught>,
    saved_ex_style: Option<isize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingDecision {
    KeepWaiting,
    TakeOver(Caught),
    Restore,
}

/// Pure state transition for a pending Explorer window given the latest [`ExplorerProbe`].
fn decide_pending(
    probe: ExplorerProbe,
    elapsed_total: Duration,
    folder_seen_elapsed: Option<Duration>,
    last_caught: Option<&Caught>,
) -> PendingDecision {
    match probe {
        ExplorerProbe::FileSystem(c) if c.selected.is_some() => PendingDecision::TakeOver(c),
        ExplorerProbe::FileSystem(c) => {
            if folder_seen_elapsed.is_some_and(|d| d >= SELECT_GRACE) {
                PendingDecision::TakeOver(c)
            } else {
                PendingDecision::KeepWaiting
            }
        }
        ExplorerProbe::NonFileSystem => PendingDecision::Restore,
        ExplorerProbe::Pending => {
            if elapsed_total >= GIVE_UP {
                if let Some(c) = last_caught {
                    PendingDecision::TakeOver(c.clone())
                } else {
                    PendingDecision::Restore
                }
            } else {
                PendingDecision::KeepWaiting
            }
        }
    }
}

thread_local! {
    /// Live top-level `CabinetWClass` windows already seen (removed on `EVENT_OBJECT_DESTROY`).
    static SEEN: std::cell::RefCell<HashSet<isize>> = std::cell::RefCell::new(HashSet::new());
    /// Windows currently suppressed and awaiting `IShellWindows` resolution.
    static WAITING: std::cell::RefCell<Vec<PendingWindow>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Active Win32 timer ID while `WAITING` is non-empty (`0` when idle).
    static TIMER_ID: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn ensure_timer() {
    TIMER_ID.with(|t| {
        if t.get() == 0 {
            let id = unsafe { SetTimer(None, 0, POLL_MS, None) };
            t.set(id);
        }
    });
}

fn stop_timer_if_idle() {
    let empty = WAITING.with(|w| w.borrow().is_empty());
    if empty {
        TIMER_ID.with(|t| {
            let id = t.replace(0);
            if id != 0 {
                let _ = unsafe { KillTimer(None, id) };
            }
        });
    }
}

/// Makes a newly created Explorer window transparent (alpha = 0) without moving or hiding it,
/// so Explorer still initializes its view & `/select` selection while showing zero flash on screen.
fn suppress_window(hwnd: HWND) -> Option<isize> {
    let old_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let layered = WS_EX_LAYERED.0 as isize;
    if (old_ex & layered) == 0 {
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, old_ex | layered) };
    }
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) };
    Some(old_ex)
}

fn reassert_suppressed(hwnd: HWND) {
    let cur_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let layered = WS_EX_LAYERED.0 as isize;
    if (cur_ex & layered) == 0 {
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cur_ex | layered) };
    }
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) };
}

/// Restores a suppressed Explorer window (e.g., Control Panel or This PC) to its exact original style & opacity.
fn restore_window(hwnd: HWND, saved_ex_style: Option<isize>) {
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) };
    if let Some(old_ex) = saved_ex_style
        && (old_ex & WS_EX_LAYERED.0 as isize) == 0
    {
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, old_ex) };
    }
    let _ = unsafe { RedrawWindow(Some(hwnd), None, None, RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN) };
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, id_object: i32, id_child: i32, _: u32, _: u32) {
    if id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd.is_invalid() {
        return;
    }
    let key = hwnd.0 as isize;
    if event == EVENT_OBJECT_DESTROY {
        SEEN.with(|s| {
            s.borrow_mut().remove(&key);
        });
        WAITING.with(|w| w.borrow_mut().retain(|p| p.hwnd != key));
        stop_timer_if_idle();
        return;
    }
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    // top-level Explorer frames only
    if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd || crate::look::target::class_of(hwnd) != "CabinetWClass" {
        return;
    }

    // If this window is already pending and Explorer just fired SHOW, re-assert alpha=0 so it never flashes.
    let already_pending = WAITING.with(|w| w.borrow().iter().any(|p| p.hwnd == key));
    if already_pending {
        if event == EVENT_OBJECT_SHOW {
            reassert_suppressed(hwnd);
        }
        return;
    }

    if !SEEN.with(|s| s.borrow_mut().insert(key)) {
        return;
    }
    if now_ms() < QUIET_UNTIL.load(Ordering::Relaxed) {
        return;
    }

    let saved_ex_style = suppress_window(hwnd);
    WAITING.with(|w| {
        w.borrow_mut().push(PendingWindow {
            hwnd: key,
            first_seen: Instant::now(),
            folder_seen_at: None,
            last_caught: None,
            saved_ex_style,
        });
    });
    ensure_timer();
}

fn run() {
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    // EVENT_OBJECT_CREATE (0x8000), EVENT_OBJECT_DESTROY (0x8001), EVENT_OBJECT_SHOW (0x8002)
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_SHOW,
            None,
            Some(on_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        log::warn!("explorer catch: the window hook could not be set");
        return;
    }
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.message == WM_TIMER {
            look_at_waiting();
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    TIMER_ID.with(|t| {
        let id = t.replace(0);
        if id != 0 {
            let _ = unsafe { KillTimer(None, id) };
        }
    });
}

fn look_at_waiting() {
    if !ON.load(Ordering::Relaxed) {
        WAITING.with(|w| {
            for p in w.borrow_mut().drain(..) {
                restore_window(HWND(p.hwnd as *mut _), p.saved_ex_style);
            }
        });
        stop_timer_if_idle();
        return;
    }

    let mut list = WAITING.with(|w| std::mem::take(&mut *w.borrow_mut()));
    let mut keep = Vec::with_capacity(list.len());
    let mut caught_batch: Vec<Caught> = Vec::new();

    for mut p in list.drain(..) {
        let hwnd = HWND(p.hwnd as *mut _);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            continue;
        }
        let probe = crate::look::target::explorer_probe(p.hwnd);
        if let ExplorerProbe::FileSystem(ref c) = probe {
            if p.folder_seen_at.is_none() {
                p.folder_seen_at = Some(Instant::now());
            }
            p.last_caught = Some(c.clone());
        }
        let decision = decide_pending(
            probe,
            p.first_seen.elapsed(),
            p.folder_seen_at.map(|t| t.elapsed()),
            p.last_caught.as_ref(),
        );
        match decision {
            PendingDecision::KeepWaiting => {
                // Keep transparent while waiting so Explorer can't flash if it re-styled itself.
                reassert_suppressed(hwnd);
                keep.push(p);
            }
            PendingDecision::TakeOver(c) => {
                let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                log::info!("explorer catch: took over {:?} (selected: {:?}) in {:?}", c.folder, c.selected, p.first_seen.elapsed());
                caught_batch.push(c);
            }
            PendingDecision::Restore => {
                restore_window(hwnd, p.saved_ex_style);
            }
        }
    }

    WAITING.with(|w| w.borrow_mut().extend(keep));
    stop_timer_if_idle();

    if !caught_batch.is_empty()
        && let Ok(h) = HANDLER.lock()
        && let Some(f) = h.as_ref()
    {
        for c in caught_batch {
            f(c);
        }
    }
}

/// The command line that shows a caught place in rustyfiles: the selected item in its folder, or the folder.
pub fn args_for(c: &Caught) -> Vec<std::ffi::OsString> {
    match &c.selected {
        Some(item) if item.parent() == Some(c.folder.as_path()) => {
            let mut a = std::ffi::OsString::from("/select,");
            a.push(item.as_os_str());
            vec![a]
        }
        _ => vec![c.folder.clone().into_os_string()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selected_item_of_the_folder_is_selected_and_anything_else_opens_the_folder() {
        let c = |f: &str, s: Option<&str>| Caught { folder: PathBuf::from(f), selected: s.map(PathBuf::from) };
        assert_eq!(args_for(&c(r"C:\Downloads", Some(r"C:\Downloads\a.zip"))), vec![std::ffi::OsString::from(r"/select,C:\Downloads\a.zip")]);
        assert_eq!(args_for(&c(r"C:\Downloads", None)), vec![std::ffi::OsString::from(r"C:\Downloads")]);
        // (a selection outside the folder, as a search's would be: the folder)
        assert_eq!(args_for(&c(r"C:\Downloads", Some(r"D:\x\a.zip"))), vec![std::ffi::OsString::from(r"C:\Downloads")]);
    }

    #[test]
    fn pending_state_machine_takes_over_immediately_with_selection_and_restores_non_fs() {
        let with_sel = Caught {
            folder: PathBuf::from(r"D:\Docs"),
            selected: Some(PathBuf::from(r"D:\Docs\report.pdf")),
        };
        let folder_only = Caught { folder: PathBuf::from(r"D:\Docs"), selected: None };

        // Selection ready -> instant takeover at 0 ms.
        assert_eq!(
            decide_pending(ExplorerProbe::FileSystem(with_sel.clone()), Duration::from_millis(30), None, None),
            PendingDecision::TakeOver(with_sel.clone())
        );

        // Folder ready without selection -> wait during SELECT_GRACE for /select to settle.
        assert_eq!(
            decide_pending(
                ExplorerProbe::FileSystem(folder_only.clone()),
                Duration::from_millis(60),
                Some(Duration::from_millis(50)),
                Some(&folder_only)
            ),
            PendingDecision::KeepWaiting
        );

        // Once SELECT_GRACE elapses without selection -> take over the folder.
        assert_eq!(
            decide_pending(
                ExplorerProbe::FileSystem(folder_only.clone()),
                Duration::from_millis(250),
                Some(SELECT_GRACE),
                Some(&folder_only)
            ),
            PendingDecision::TakeOver(folder_only.clone())
        );

        // Virtual shell folder (This PC / Control Panel) -> restore visibility immediately.
        assert_eq!(
            decide_pending(ExplorerProbe::NonFileSystem, Duration::from_millis(40), None, None),
            PendingDecision::Restore
        );

        // Still pending before GIVE_UP -> keep waiting; at GIVE_UP -> restore so no window is ever stuck invisible.
        assert_eq!(
            decide_pending(ExplorerProbe::Pending, Duration::from_millis(300), None, None),
            PendingDecision::KeepWaiting
        );
        assert_eq!(
            decide_pending(ExplorerProbe::Pending, GIVE_UP, None, None),
            PendingDecision::Restore
        );
    }
}
