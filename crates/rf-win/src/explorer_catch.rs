//! Explorer windows (and Windows 11 Explorer tabs) that other programs open, taken over:
//! a new top-level frame is suppressed before it paints, read (its folder and the selected item),
//! closed, and the same place is opened in rustyfiles. A new tab opened inside an already-open
//! Explorer window is probed independently and closed via `IWebBrowserApp::Quit()` without
//! disturbing sibling tabs.
//!
//! WHY (issue 37: download managers, browsers, chat apps such as WeChat, etc. open File Explorer
//! for "Open file location" via `SHOpenFolderAndSelectItems` or hardcoded `explorer.exe /select,"<file>"`,
//! bypassing registry handlers).
//!
//! HOW. Out-of-context WinEvent hooks (`EVENT_OBJECT_CREATE..=EVENT_OBJECT_HIDE` and
//! `EVENT_SYSTEM_FOREGROUND`, zero code injected into Explorer or any other process) intercept:
//! - Brand-new top-level `CabinetWClass`/`ExploreWClass` frames and Windows 11 preloaded/cached
//!   frames when shown (`EVENT_OBJECT_SHOW` / `EVENT_SYSTEM_FOREGROUND`), setting alpha = 0 and
//!   polling `IShellWindows` every 25 ms.
//! - Brand-new Windows 11 `ShellTabWindowClass` tabs created inside an already-open Explorer frame.
//! - Windows 11 often initializes a fresh Explorer frame on Home (`::{F874310E-...}`) or This PC
//!   for 50–300 ms before navigating to `/select,<file>`. Transient non-filesystem pages get a
//!   grace window (`TRANSIENT_NON_FS_GRACE`) before restoring; genuine virtual shell pages (Control
//!   Panel, Recycle Bin, Network) restore promptly (`VIRTUAL_NON_FS_GRACE`) with original opacity.
//! - Every window or tab opened while rustyfiles itself is launching Explorer ([`quiet_for`]) is
//!   never touched.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, TRUE, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_NAMECHANGE,
    EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, EnumWindows, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetMessageW,
    GetWindowLongPtrW, IsWindow, IsWindowVisible, KillTimer, LWA_ALPHA, MSG, OBJID_WINDOW, PostMessageW, SC_CLOSE,
    SW_HIDE, SW_SHOW, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_CLOSE, WM_SYSCOMMAND, WM_TIMER, WS_EX_APPWINDOW,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

/// Where an Explorer window was: its folder, and the item selected in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caught {
    pub folder: PathBuf,
    pub selected: Option<PathBuf>,
}

/// Result of probing an Explorer window or tab via `IShellWindows`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerProbe {
    /// Explorer hasn't registered its shell view yet; keep polling.
    Pending,
    /// Explorer is showing a virtual shell namespace (Win11 Home, This PC, Control Panel, etc.)
    /// with its `SIGDN_DESKTOPABSOLUTEPARSING` name if available.
    NonFileSystem(Option<String>),
    /// Explorer is showing a real file-system folder (with optional selected item).
    FileSystem(Caught),
}

static ON: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
/// Until when (milliseconds since 1970) a new Explorer window is left alone: rustyfiles is opening one itself.
static QUIET_UNTIL: AtomicU64 = AtomicU64::new(0);
static HANDLER: Mutex<Option<Box<dyn Fn(Caught) + Send>>> = Mutex::new(None);

/// Polling interval while one or more Explorer windows/tabs are being inspected or closed (0 idle wakeups when empty).
const POLL_MS: u32 = 25;
/// Brief grace window after a file-system folder appears without a selection so `/select,<file>` can finish selecting.
const SELECT_GRACE: Duration = Duration::from_millis(180);
/// Grace window for transient Windows 11 startup pages (Home / Quick Access / This PC / empty) before restoring.
/// Cold-starting `explorer.exe /factory,... -Embedding` on Win11 23H2/24H2 can sit on Home for 700–1100 ms before navigating.
const TRANSIENT_NON_FS_GRACE: Duration = Duration::from_millis(1200);
/// Brief grace window for explicit virtual shell pages (Control Panel, Recycle Bin, Network) before restoring.
const VIRTUAL_NON_FS_GRACE: Duration = Duration::from_millis(200);
/// Hard cap (from first visible show, or creation) before restoring visibility on an Explorer window whose view never resolved.
const GIVE_UP: Duration = Duration::from_millis(3000);
/// Post-restore rescue watch for newly opened windows restored while still on transient Win11 Home/Pending.
const POST_RESTORE_WATCH: Duration = Duration::from_millis(3500);
/// Interval between close retries when Win11's WinUI3 `CabinetWClass` drops an early `WM_CLOSE`.
const CLOSE_RETRY_INTERVAL: Duration = Duration::from_millis(120);
/// Maximum time to keep retrying teardown on a taken-over Explorer window/tab.
const CLOSE_MAX_WAIT: Duration = Duration::from_millis(3000);
/// Cooldown after closing a taken-over window/tab so late teardown WinEvents cannot double-trigger it.
const RECENT_TAKEOVER_COOLDOWN: Duration = Duration::from_millis(600);
/// Home must survive both the Win11 startup grace and consecutive probes before takeover.
const HOME_CONFIRM_LOOKS: u8 = 4;

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Leaves the Explorer windows that appear in the next `d` alone: rustyfiles is opening Explorer itself (a place it hands back,
/// "Open in File Explorer"). The moment is also written where the resident process can read it. The process that hands a shell
/// place to Explorer ends at once and the window hook lives in the resident process. A signal held only in memory here never
/// reaches that hook and Control Panel is veiled and given back behind the window in front (issue 4557).
pub fn quiet_for(d: Duration) {
    let until = now_ms() + d.as_millis() as u64;
    QUIET_UNTIL.store(until, Ordering::Relaxed);
    let _ = std::fs::write(quiet_log(), until.to_string());
}

/// Where the quiet moment is shared between the short lived process and the resident process.
fn quiet_log() -> PathBuf {
    std::env::temp_dir().join("rustyfiles-explorer-quiet.txt")
}

/// The quiet moment a shared note holds. Anything unreadable is no quiet at all.
fn quiet_until_in(text: &str) -> u64 {
    text.trim().parse().unwrap_or(0)
}

/// True while rustyfiles itself is opening Explorer. The shared note counts beside the memory of this process.
fn quiet_now() -> bool {
    let now = now_ms();
    if now < QUIET_UNTIL.load(Ordering::Relaxed) {
        return true;
    }
    std::fs::read_to_string(quiet_log()).is_ok_and(|text| now < quiet_until_in(&text))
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingTarget {
    /// Whole new (or newly shown preloaded) top-level Explorer window.
    Window(isize),
    /// Newly created Windows 11 `ShellTabWindowClass` inside an already-open Explorer window.
    Tab { cabinet: isize, tab: isize },
}

/// Original window state captured before suppressing an Explorer frame during probing, so genuine
/// non-filesystem windows (Control Panel, Recycle Bin, This PC) restore cleanly with zero artifacts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SuppressState {
    saved_ex_style: isize,
    /// True only if Explorer actually showed this frame and WE hid it with `SW_HIDE`,
    /// so `restore_window` calls `SW_SHOW` (preloaded hidden frames stay hidden).
    hid_window: bool,
    /// True if we disabled DWM open/close transitions and should re-enable them on restore.
    disabled_transitions: bool,
}

#[derive(Clone, Debug)]
struct PendingWindow {
    target: PendingTarget,
    /// Optional child `ShellTabWindowClass` observed while waiting on a whole `Window`.
    tab_hint: Option<isize>,
    first_seen: Instant,
    /// When the window was first observed visible (resets grace timers for hidden-created Win11 frames).
    shown_at: Option<Instant>,
    folder_seen_at: Option<Instant>,
    non_fs_seen_at: Option<Instant>,
    home_hits: u8,
    last_caught: Option<Caught>,
    /// True if the last non-FS/pending probe was a transient startup page (Win11 Home / This PC / Pending).
    last_probe_transient: bool,
    suppress: Option<SuppressState>,
}

impl PendingWindow {
    fn matches_hwnd(&self, key: isize) -> bool {
        match self.target {
            PendingTarget::Window(cab) => cab == key || self.tab_hint == Some(key),
            PendingTarget::Tab { cabinet, tab } => cabinet == key || tab == key,
        }
    }
}

/// A taken-over Explorer window/tab currently being closed; retried until `IsWindow` turns false so
/// Win11 WinUI3 `CabinetWClass` frames that ignore an early `WM_CLOSE` can never survive or pop back up.
#[derive(Clone, Debug)]
struct ClosingTarget {
    target: PendingTarget,
    started: Instant,
    last_attempt: Instant,
    attempts: u32,
}

impl ClosingTarget {
    fn matches_hwnd(&self, key: isize) -> bool {
        match self.target {
            PendingTarget::Window(cab) => cab == key,
            PendingTarget::Tab { cabinet, tab } => cabinet == key || tab == key,
        }
    }
}

/// Newly opened Explorer window/tab restored while still on a transient Win11 Home/Pending page;
/// watched briefly so a slow cold-start navigation to a real folder is still rescued.
#[derive(Clone, Debug)]
struct RestoredWatch {
    target: PendingTarget,
    tab_hint: Option<isize>,
    restored_at: Instant,
    folder_seen_at: Option<Instant>,
    last_caught: Option<Caught>,
}

impl RestoredWatch {
    fn matches_hwnd(&self, key: isize) -> bool {
        match self.target {
            PendingTarget::Window(cab) => cab == key || self.tab_hint == Some(key),
            PendingTarget::Tab { cabinet, tab } => cabinet == key || tab == key,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseRetryAction {
    Wait,
    Retry,
    GiveUp,
}

fn decide_close_retry(since_last_attempt: Duration, total_elapsed: Duration) -> CloseRetryAction {
    if total_elapsed >= CLOSE_MAX_WAIT {
        CloseRetryAction::GiveUp
    } else if since_last_attempt >= CLOSE_RETRY_INTERVAL {
        CloseRetryAction::Retry
    } else {
        CloseRetryAction::Wait
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingDecision {
    KeepWaiting,
    TakeOver(Caught),
    Restore,
}

/// Whether a non-filesystem parsing name is a transient Windows 10/11 startup landing page
/// (empty, Home, Quick Access, or This PC) that `explorer.exe /select,"..."` commonly shows
/// briefly before navigating to the requested filesystem folder.
pub(crate) fn is_transient_non_fs(parsing: Option<&str>) -> bool {
    let Some(s) = parsing.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let upper = s.to_ascii_uppercase();
    // Win11 Home, Quick Access, This PC
    upper.contains("F874310E-B6B7-47DC-BC84-B9E6B38F5903")
        || upper.contains("679F85CB-0220-4080-B29B-5540CC05AAB6")
        || upper.contains("20D04FE0-3AEA-1069-A2D8-08002B30309D")
}

/// Pure state transition for a pending Explorer window or tab given the latest [`ExplorerProbe`].
fn decide_pending(
    probe: ExplorerProbe,
    elapsed_total: Duration,
    folder_seen_elapsed: Option<Duration>,
    non_fs_elapsed: Option<Duration>,
    last_caught: Option<&Caught>,
    home_hits: u8,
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
        ExplorerProbe::NonFileSystem(parsing) => {
            if home_hits >= HOME_CONFIRM_LOOKS && non_fs_elapsed.is_some_and(|d| d >= TRANSIENT_NON_FS_GRACE) {
                return PendingDecision::TakeOver(Caught { folder: PathBuf::from("::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}"), selected: None });
            }
            if elapsed_total >= GIVE_UP {
                return last_caught.cloned().map_or(PendingDecision::Restore, PendingDecision::TakeOver);
            }
            if home_hits > 0 {
                return PendingDecision::KeepWaiting;
            }
            let grace = if is_transient_non_fs(parsing.as_deref()) { TRANSIENT_NON_FS_GRACE } else { VIRTUAL_NON_FS_GRACE };
            if non_fs_elapsed.is_some_and(|d| d >= grace) {
                last_caught.cloned().map_or(PendingDecision::Restore, PendingDecision::TakeOver)
            } else {
                PendingDecision::KeepWaiting
            }
        }
        ExplorerProbe::Pending => {
            if elapsed_total >= GIVE_UP {
                last_caught.cloned().map_or(PendingDecision::Restore, PendingDecision::TakeOver)
            } else {
                PendingDecision::KeepWaiting
            }
        }
    }
}

thread_local! {
    /// Currently visible/tracked top-level Explorer frames (removed on `DESTROY`, `HIDE`, or invisible `Restore`).
    static SEEN: std::cell::RefCell<HashSet<isize>> = std::cell::RefCell::new(HashSet::new());
    /// Currently tracked `ShellTabWindowClass` child HWNDs mapped to their parent `CabinetWClass` HWND.
    static SEEN_TABS: std::cell::RefCell<HashMap<isize, isize>> = std::cell::RefCell::new(HashMap::new());
    /// Recently closed Explorer window/tab HWNDs kept on a short cooldown to prevent double takeover during teardown.
    static RECENTLY_TAKEN: std::cell::RefCell<HashMap<isize, Instant>> = std::cell::RefCell::new(HashMap::new());
    /// Windows and tabs currently awaiting `IShellWindows` resolution.
    static WAITING: std::cell::RefCell<Vec<PendingWindow>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Taken-over windows/tabs whose closure is being verified and retried until destroyed.
    static CLOSING: std::cell::RefCell<Vec<ClosingTarget>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Recently restored transient-Home windows watched briefly for late navigation to a real folder.
    static WATCH_RESTORED: std::cell::RefCell<Vec<RestoredWatch>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Active Win32 timer ID while any queue is non-empty (`0` when idle).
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
    let empty = WAITING.with(|w| w.borrow().is_empty())
        && CLOSING.with(|c| c.borrow().is_empty())
        && WATCH_RESTORED.with(|r| r.borrow().is_empty());
    if empty {
        TIMER_ID.with(|t| {
            let id = t.replace(0);
            if id != 0 {
                let _ = unsafe { KillTimer(None, id) };
            }
        });
    }
}

fn is_explorer_frame_class(class: &str) -> bool {
    matches!(class, "CabinetWClass" | "ExploreWClass")
}

fn is_explorer_frame(hwnd: HWND) -> bool {
    is_explorer_frame_class(&crate::look::target::class_of(hwnd))
}

fn forget_cabinet(cab: isize) {
    SEEN.with(|s| {
        s.borrow_mut().remove(&cab);
    });
    SEEN_TABS.with(|t| {
        t.borrow_mut().retain(|_, &mut parent| parent != cab);
    });
}

fn mark_recently_taken(key: isize) {
    RECENTLY_TAKEN.with(|r| {
        let mut map = r.borrow_mut();
        map.retain(|_, t| t.elapsed() < RECENT_TAKEOVER_COOLDOWN);
        map.insert(key, Instant::now());
    });
}

fn in_takeover_cooldown(key: isize) -> bool {
    RECENTLY_TAKEN.with(|r| {
        let mut map = r.borrow_mut();
        map.retain(|_, t| t.elapsed() < RECENT_TAKEOVER_COOLDOWN);
        map.contains_key(&key)
    })
}

/// Seeds `SEEN` and `SEEN_TABS` with already-visible Explorer windows when the hook thread starts.
/// Hidden preloaded Windows 11 `CabinetWClass` frames are deliberately NOT seeded so they get caught
/// the moment Windows shows them for a real navigation.
fn seed_existing_windows() {
    unsafe extern "system" fn each(hwnd: HWND, _: LPARAM) -> BOOL {
        if unsafe { IsWindowVisible(hwnd) }.as_bool() && is_explorer_frame(hwnd) {
            let cab = hwnd.0 as isize;
            SEEN.with(|s| {
                s.borrow_mut().insert(cab);
            });
            for tab in crate::look::target::explorer_tabs(cab) {
                SEEN_TABS.with(|t| {
                    t.borrow_mut().insert(tab, cab);
                });
            }
        }
        TRUE
    }
    let _ = unsafe { EnumWindows(Some(each), LPARAM(0)) };
}

fn set_transitions_disabled(hwnd: HWND, disabled: bool) -> bool {
    let val: u32 = if disabled { 1 } else { 0 };
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            (&raw const val).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok()
}

fn suppressed_ex_style(ex: isize) -> isize {
    (ex | WS_EX_LAYERED.0 as isize | WS_EX_TOOLWINDOW.0 as isize) & !(WS_EX_APPWINDOW.0 as isize)
}

/// Suppresses a newly created/shown Explorer frame before Win11's WinUI3 / DirectComposition visual
/// tree can paint on screen: disables DWM open animation, removes the taskbar button (`WS_EX_TOOLWINDOW`),
/// zeroes legacy alpha, and immediately hides with `SW_HIDE` once shown.
/// `IShellWindows` still reads hidden Explorer windows (issue #781).
fn suppress_window(hwnd: HWND, hide_now: bool) -> Option<SuppressState> {
    let disabled_transitions = set_transitions_disabled(hwnd, true);
    let mut hid_window = false;
    if hide_now || unsafe { IsWindowVisible(hwnd) }.as_bool() {
        // Hide FIRST (after disabling DWM transitions) so a newly shown Win11 frame disappears immediately.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        hid_window = true;
    }
    let old_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let next_ex = suppressed_ex_style(old_ex);
    if next_ex != old_ex {
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex) };
    }
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) };
    Some(SuppressState { saved_ex_style: old_ex, hid_window, disabled_transitions })
}

fn reassert_suppressed(hwnd: HWND) {
    let cur_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let next_ex = suppressed_ex_style(cur_ex);
    if next_ex != cur_ex {
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex) };
    }
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) };
    let _ = set_transitions_disabled(hwnd, true);
}

fn hide_suppressed(hwnd: HWND) {
    // Disable transitions and hide FIRST for minimum latency before Win11 XAML Islands commit a visible frame.
    let _ = set_transitions_disabled(hwnd, true);
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    reassert_suppressed(hwnd);
}

/// Restores a suppressed Explorer window (e.g., Control Panel or This PC) to its exact original style,
/// DWM transition behavior, opacity, and visibility (only calling `SW_SHOW` if WE hid a shown window).
fn restore_window(hwnd: HWND, suppress: Option<SuppressState>) {
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    if let Some(st) = suppress {
        let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) };
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, st.saved_ex_style) };
        if st.disabled_transitions {
            let _ = set_transitions_disabled(hwnd, false);
        }
        if st.hid_window {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
        }
    }
    let _ = unsafe { RedrawWindow(Some(hwnd), None, None, RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN) };
}

/// Hides a taken-over top-level Explorer window immediately and asks it to close via COM `IWebBrowserApp::Quit()`
/// as well as `WM_CLOSE` (plus `SC_CLOSE` and tab `WM_CLOSE` on retries).
fn hide_and_close_window(cab: isize, attempts: u32) {
    let hwnd = HWND(cab as *mut _);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    hide_suppressed(hwnd);
    let _ = crate::look::target::close_explorer_window(cab);
    let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    if attempts >= 2 {
        let _ = unsafe { PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0)) };
        for tab in crate::look::target::explorer_tabs(cab) {
            let _ = unsafe { PostMessageW(Some(HWND(tab as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
    }
}

/// Closes a single Windows 11 Explorer tab, escalating to closing the whole frame if it is the last tab.
fn hide_and_close_tab(cabinet: isize, tab: isize, attempts: u32) {
    let closed = crate::look::target::close_explorer_tab(tab);
    if (!closed || attempts >= 2) && crate::look::target::explorer_tabs(cabinet).len() <= 1 {
        hide_and_close_window(cabinet, attempts);
    } else if !closed && attempts == 1 {
        log::warn!("explorer catch: could not close Explorer tab {tab:#x} inside multi-tab window {cabinet:#x}; will retry");
    }
}

/// Initiates closure for a taken-over target and enqueues it into `CLOSING` so teardown is verified until destroyed.
fn begin_takeover(target: PendingTarget, c: &Caught, elapsed: Duration, late: bool) {
    match target {
        PendingTarget::Window(cab) => {
            hide_and_close_window(cab, 1);
            mark_recently_taken(cab);
            for tab in crate::look::target::explorer_tabs(cab) {
                mark_recently_taken(tab);
            }
            if late {
                log::warn!(
                    "explorer catch: late-caught window {cab:#x} {:?} (selected: {:?}) after restore ({:?})",
                    c.folder,
                    c.selected,
                    elapsed
                );
            } else {
                log::info!(
                    "explorer catch: took over window {:?} (selected: {:?}) in {:?}",
                    c.folder,
                    c.selected,
                    elapsed
                );
            }
        }
        PendingTarget::Tab { cabinet, tab } => {
            hide_and_close_tab(cabinet, tab, 1);
            mark_recently_taken(tab);
            if late {
                log::warn!(
                    "explorer catch: late-caught tab {tab:#x} {:?} (selected: {:?}) after restore ({:?})",
                    c.folder,
                    c.selected,
                    elapsed
                );
            } else {
                log::info!(
                    "explorer catch: took over tab {:?} (selected: {:?}) in {:?}",
                    c.folder,
                    c.selected,
                    elapsed
                );
            }
        }
    }
    let now = Instant::now();
    CLOSING.with(|cl| {
        let mut list = cl.borrow_mut();
        if !list.iter().any(|x| x.target == target) {
            list.push(ClosingTarget { target, started: now, last_attempt: now, attempts: 1 });
        }
    });
    ensure_timer();
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, id_object: i32, id_child: i32, _: u32, _: u32) {
    if id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd.is_invalid() {
        return;
    }
    let key = hwnd.0 as isize;
    if event == EVENT_OBJECT_NAMECHANGE {
        // Fast path: ignore all OS window title changes except windows we are actively tracking.
        let tracked = WAITING.with(|w| w.borrow().iter().any(|p| p.matches_hwnd(key)))
            || WATCH_RESTORED.with(|r| r.borrow().iter().any(|w| w.matches_hwnd(key)));
        if tracked {
            ensure_timer();
        }
        return;
    }
    if event == EVENT_OBJECT_DESTROY {
        forget_cabinet(key);
        SEEN_TABS.with(|t| {
            t.borrow_mut().remove(&key);
        });
        WAITING.with(|w| w.borrow_mut().retain(|p| !p.matches_hwnd(key)));
        WATCH_RESTORED.with(|r| r.borrow_mut().retain(|w| !w.matches_hwnd(key)));
        CLOSING.with(|c| c.borrow_mut().retain(|cl| !cl.matches_hwnd(key)));
        stop_timer_if_idle();
        return;
    }
    if event == EVENT_OBJECT_HIDE {
        // Evict cached/hidden Explorer frames so Win11 preloaded/recycled windows are caught when shown again.
        let known_cab = SEEN.with(|s| s.borrow().contains(&key));
        if known_cab {
            let active = WAITING.with(|w| w.borrow().iter().any(|p| p.target == PendingTarget::Window(key)))
                || CLOSING.with(|c| c.borrow().iter().any(|cl| cl.target == PendingTarget::Window(key)));
            if !active && !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                forget_cabinet(key);
                WATCH_RESTORED.with(|r| r.borrow_mut().retain(|w| !w.matches_hwnd(key)));
            }
            return;
        }
        let known_tab = SEEN_TABS.with(|t| t.borrow().contains_key(&key));
        if known_tab {
            let active = WAITING.with(|w| w.borrow().iter().any(|p| matches!(p.target, PendingTarget::Tab { tab, .. } if tab == key)))
                || CLOSING.with(|c| c.borrow().iter().any(|cl| matches!(cl.target, PendingTarget::Tab { tab, .. } if tab == key)));
            if !active && !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                SEEN_TABS.with(|t| {
                    t.borrow_mut().remove(&key);
                });
                WATCH_RESTORED.with(|r| r.borrow_mut().retain(|w| !w.matches_hwnd(key)));
            }
        }
        return;
    }
    if !ON.load(Ordering::Relaxed) {
        return;
    }

    // If a taken-over window tries to show/activate itself during teardown, slap it back to SW_HIDE immediately.
    let is_closing_win = CLOSING.with(|c| c.borrow().iter().any(|cl| cl.target == PendingTarget::Window(key)));
    if is_closing_win {
        reassert_suppressed(hwnd);
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }

    let class = crate::look::target::class_of(hwnd);

    // 1. Top-level Explorer frames (`CabinetWClass` / `ExploreWClass`).
    if is_explorer_frame_class(&class) && unsafe { GetAncestor(hwnd, GA_ROOT) } == hwnd {
        if event == EVENT_SYSTEM_FOREGROUND && !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return;
        }
        let already_pending = WAITING.with(|w| {
            let mut list = w.borrow_mut();
            if let Some(p) = list.iter_mut().find(|p| p.target == PendingTarget::Window(key)) {
                if matches!(event, EVENT_OBJECT_SHOW | EVENT_SYSTEM_FOREGROUND) {
                    hide_suppressed(hwnd);
                    if let Some(st) = p.suppress.as_mut() {
                        st.hid_window = true;
                    }
                    // Hidden-created Win11 frames get a fresh grace window once they actually become visible.
                    if p.shown_at.is_none() {
                        let now = Instant::now();
                        p.shown_at = Some(now);
                        p.first_seen = now;
                        p.non_fs_seen_at = None;
                        p.home_hits = 0;
                    }
                }
                true
            } else {
                false
            }
        });
        if already_pending {
            return;
        }
        if in_takeover_cooldown(key) {
            return;
        }
        if !SEEN.with(|s| s.borrow_mut().insert(key)) {
            return;
        }
        if quiet_now() {
            for tab in crate::look::target::explorer_tabs(key) {
                SEEN_TABS.with(|t| {
                    t.borrow_mut().insert(tab, key);
                });
            }
            return;
        }
        let showing_now = matches!(event, EVENT_OBJECT_SHOW | EVENT_SYSTEM_FOREGROUND)
            || unsafe { IsWindowVisible(hwnd) }.as_bool();
        let now = Instant::now();
        let suppress = suppress_window(hwnd, showing_now);
        WAITING.with(|w| {
            w.borrow_mut().push(PendingWindow {
                target: PendingTarget::Window(key),
                tab_hint: None,
                first_seen: now,
                shown_at: showing_now.then_some(now),
                folder_seen_at: None,
                non_fs_seen_at: None,
                home_hits: 0,
                last_caught: None,
                last_probe_transient: true,
                suppress,
            });
        });
        ensure_timer();
        return;
    }

    // 2. Windows 11 Explorer tabs (`ShellTabWindowClass`) created inside a `CabinetWClass`.
    if class == "ShellTabWindowClass" && matches!(event, EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW) {
        let cabinet = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if cabinet.is_invalid() || cabinet == hwnd || !is_explorer_frame(cabinet) {
            return;
        }
        let cab_key = cabinet.0 as isize;
        // If parent cabinet is already being closed, keep it hidden and ignore late tab events.
        if CLOSING.with(|c| c.borrow().iter().any(|cl| cl.target == PendingTarget::Window(cab_key))) {
            reassert_suppressed(cabinet);
            unsafe {
                let _ = ShowWindow(cabinet, SW_HIDE);
            }
            return;
        }
        // If we are already tracking the whole parent window, attach this tab as a probe hint.
        let attached_to_window = WAITING.with(|w| {
            let mut list = w.borrow_mut();
            if let Some(p) = list.iter_mut().find(|p| p.target == PendingTarget::Window(cab_key)) {
                p.tab_hint = Some(key);
                true
            } else {
                false
            }
        });
        if attached_to_window {
            SEEN_TABS.with(|t| {
                t.borrow_mut().insert(key, cab_key);
            });
            return;
        }
        let already_pending_tab = WAITING.with(|w| {
            w.borrow().iter().any(|p| matches!(p.target, PendingTarget::Tab { tab, .. } if tab == key))
        });
        if already_pending_tab || in_takeover_cooldown(key) || in_takeover_cooldown(cab_key) {
            return;
        }
        // Ignore hidden preloaded tabs; their parent cabinet will be caught when shown.
        if !unsafe { IsWindowVisible(cabinet) }.as_bool() {
            return;
        }
        if SEEN_TABS.with(|t| t.borrow_mut().insert(key, cab_key).is_some()) {
            return;
        }
        if quiet_now() {
            return;
        }
        let now = Instant::now();
        let cab_already_seen = SEEN.with(|s| s.borrow().contains(&cab_key));
        if !cab_already_seen && crate::look::target::explorer_tabs(cab_key).len() <= 1 {
            SEEN.with(|s| {
                s.borrow_mut().insert(cab_key);
            });
            let suppress = suppress_window(cabinet, true);
            WAITING.with(|w| {
                w.borrow_mut().push(PendingWindow {
                    target: PendingTarget::Window(cab_key),
                    tab_hint: Some(key),
                    first_seen: now,
                    shown_at: Some(now),
                    folder_seen_at: None,
                    non_fs_seen_at: None,
                    home_hits: 0,
                    last_caught: None,
                    last_probe_transient: true,
                    suppress,
                });
            });
        } else {
            WAITING.with(|w| {
                w.borrow_mut().push(PendingWindow {
                    target: PendingTarget::Tab { cabinet: cab_key, tab: key },
                    tab_hint: Some(key),
                    first_seen: now,
                    shown_at: Some(now),
                    folder_seen_at: None,
                    non_fs_seen_at: None,
                    home_hits: 0,
                    last_caught: None,
                    last_probe_transient: true,
                    suppress: None,
                });
            });
        }
        ensure_timer();
    }
}

fn run() {
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    // EVENT_OBJECT_CREATE (0x8000), EVENT_OBJECT_DESTROY (0x8001), EVENT_OBJECT_SHOW (0x8002), EVENT_OBJECT_HIDE (0x8003)
    let hook_obj = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_HIDE,
            None,
            Some(on_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook_obj.is_invalid() {
        log::warn!("explorer catch: the window object hook could not be set");
        return;
    }
    // Catch Windows 11 preloaded/recycled Explorer frames brought directly to the foreground.
    let hook_fg = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook_fg.is_invalid() {
        log::warn!("explorer catch: the foreground hook could not be set (continuing with object hook)");
    }
    // Catch late title/navigation changes on tracked Explorer frames transitioning from Win11 Home to a folder.
    let hook_name = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_NAMECHANGE,
            EVENT_OBJECT_NAMECHANGE,
            None,
            Some(on_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook_name.is_invalid() {
        log::warn!("explorer catch: the name-change hook could not be set (continuing without it)");
    }
    seed_existing_windows();
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.message == WM_TIMER {
            tick_all();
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

fn target_alive(target: PendingTarget) -> bool {
    match target {
        PendingTarget::Window(cab) => unsafe { IsWindow(Some(HWND(cab as *mut _))) }.as_bool(),
        PendingTarget::Tab { cabinet, tab } => {
            unsafe { IsWindow(Some(HWND(cabinet as *mut _))) }.as_bool()
                && unsafe { IsWindow(Some(HWND(tab as *mut _))) }.as_bool()
        }
    }
}

fn process_closing() {
    let mut list = CLOSING.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let mut keep = Vec::with_capacity(list.len());
    for mut cl in list.drain(..) {
        if !target_alive(cl.target) {
            if cl.attempts > 1 {
                log::warn!(
                    "explorer catch: closed {:?} after {} attempts ({:?})",
                    cl.target,
                    cl.attempts,
                    cl.started.elapsed()
                );
            }
            continue;
        }
        // Keep a closing top-level frame hidden even if WinUI3 finishes mounting and calls ShowWindow.
        if let PendingTarget::Window(cab) = cl.target {
            let hwnd = HWND(cab as *mut _);
            if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                reassert_suppressed(hwnd);
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
        match decide_close_retry(cl.last_attempt.elapsed(), cl.started.elapsed()) {
            CloseRetryAction::Wait => keep.push(cl),
            CloseRetryAction::Retry => {
                cl.attempts += 1;
                cl.last_attempt = Instant::now();
                match cl.target {
                    PendingTarget::Window(cab) => hide_and_close_window(cab, cl.attempts),
                    PendingTarget::Tab { cabinet, tab } => hide_and_close_tab(cabinet, tab, cl.attempts),
                }
                keep.push(cl);
            }
            CloseRetryAction::GiveUp => {
                let visible = match cl.target {
                    PendingTarget::Window(cab) => {
                        let vis = unsafe { IsWindowVisible(HWND(cab as *mut _)) }.as_bool();
                        if !vis {
                            // Win11 cached/recycled hidden frame: evict so it is caught if shown again.
                            forget_cabinet(cab);
                        }
                        vis
                    }
                    PendingTarget::Tab { tab, .. } => unsafe { IsWindowVisible(HWND(tab as *mut _)) }.as_bool(),
                };
                log::warn!(
                    "explorer catch: {:?} still alive after {} close attempts ({:?}, visible={visible})",
                    cl.target,
                    cl.attempts,
                    cl.started.elapsed()
                );
            }
        }
    }
    CLOSING.with(|c| c.borrow_mut().extend(keep));
}

fn check_restored(caught_batch: &mut Vec<Caught>) {
    let mut list = WATCH_RESTORED.with(|r| std::mem::take(&mut *r.borrow_mut()));
    let mut keep = Vec::with_capacity(list.len());
    for mut w in list.drain(..) {
        if !target_alive(w.target) || w.restored_at.elapsed() >= POST_RESTORE_WATCH {
            continue;
        }
        let probe = match w.target {
            PendingTarget::Window(cab) => crate::look::target::explorer_probe_window(cab, w.tab_hint),
            PendingTarget::Tab { tab, .. } => crate::look::target::explorer_probe_tab(tab),
        };
        match probe {
            ExplorerProbe::FileSystem(c) => {
                let take = c.selected.is_some() || w.folder_seen_at.is_some_and(|t| t.elapsed() >= SELECT_GRACE);
                if take {
                    begin_takeover(w.target, &c, w.restored_at.elapsed(), true);
                    caught_batch.push(c);
                } else {
                    if w.folder_seen_at.is_none() {
                        w.folder_seen_at = Some(Instant::now());
                    }
                    w.last_caught = Some(c);
                    keep.push(w);
                }
            }
            _ => {
                if let Some(c) = w.last_caught.take() {
                    begin_takeover(w.target, &c, w.restored_at.elapsed(), true);
                    caught_batch.push(c);
                } else {
                    keep.push(w);
                }
            }
        }
    }
    WATCH_RESTORED.with(|r| r.borrow_mut().extend(keep));
}

fn tick_all() {
    if !ON.load(Ordering::Relaxed) {
        WAITING.with(|w| {
            for p in w.borrow_mut().drain(..) {
                if let PendingTarget::Window(cab) = p.target {
                    restore_window(HWND(cab as *mut _), p.suppress);
                }
            }
        });
        WATCH_RESTORED.with(|r| r.borrow_mut().clear());
        process_closing();
        stop_timer_if_idle();
        return;
    }

    let mut list = WAITING.with(|w| std::mem::take(&mut *w.borrow_mut()));
    let mut keep = Vec::with_capacity(list.len());
    let mut caught_batch: Vec<Caught> = Vec::new();

    for mut p in list.drain(..) {
        if !target_alive(p.target) {
            continue;
        }
        let probe = match p.target {
            PendingTarget::Window(cab) => crate::look::target::explorer_probe_window(cab, p.tab_hint),
            PendingTarget::Tab { tab, .. } => crate::look::target::explorer_probe_tab(tab),
        };
        // Only a shown frame can be a Home launch. Leave preloaded frames and Ctrl+T tabs alone.
        if p.shown_at.is_some() && matches!(p.target, PendingTarget::Window(_))
            && matches!(&probe, ExplorerProbe::NonFileSystem(Some(s)) if crate::look::target::is_explorer_home_parsing(s))
        {
            if p.home_hits == 0 {
                p.non_fs_seen_at = Some(Instant::now());
            }
            p.home_hits = p.home_hits.saturating_add(1);
        } else {
            p.home_hits = 0;
        }
        match &probe {
            ExplorerProbe::FileSystem(c) => {
                p.non_fs_seen_at = None;
                p.last_probe_transient = false;
                if p.folder_seen_at.is_none() {
                    p.folder_seen_at = Some(Instant::now());
                }
                p.last_caught = Some(c.clone());
            }
            ExplorerProbe::NonFileSystem(parsing) => {
                p.last_probe_transient = is_transient_non_fs(parsing.as_deref());
                if p.non_fs_seen_at.is_none() {
                    p.non_fs_seen_at = Some(Instant::now());
                }
            }
            ExplorerProbe::Pending => {
                p.last_probe_transient = true;
            }
        }
        let elapsed_origin = p.shown_at.unwrap_or(p.first_seen);
        let decision = decide_pending(
            probe,
            elapsed_origin.elapsed(),
            p.folder_seen_at.map(|t| t.elapsed()),
            p.non_fs_seen_at.map(|t| t.elapsed()),
            p.last_caught.as_ref(),
            p.home_hits,
        );
        match decision {
            PendingDecision::KeepWaiting => {
                // Keep hidden/suppressed while waiting so Win11 XAML Islands never flash on screen.
                if let PendingTarget::Window(cab) = p.target {
                    let hwnd = HWND(cab as *mut _);
                    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
                    if visible || p.suppress.as_ref().is_some_and(|s| s.hid_window) {
                        hide_suppressed(hwnd);
                        if let Some(st) = p.suppress.as_mut() {
                            st.hid_window = true;
                        }
                    } else {
                        reassert_suppressed(hwnd);
                    }
                }
                keep.push(p);
            }
            PendingDecision::TakeOver(c) => {
                begin_takeover(p.target, &c, p.first_seen.elapsed(), false);
                caught_batch.push(c);
            }
            PendingDecision::Restore => match p.target {
                PendingTarget::Window(cab) => {
                    let hwnd = HWND(cab as *mut _);
                    restore_window(hwnd, p.suppress);
                    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
                    if !visible {
                        // Hidden preloaded frames stay out of SEEN so they are still caught if Windows shows them later.
                        forget_cabinet(cab);
                    } else if p.last_probe_transient {
                        log::warn!(
                            "explorer catch: restored transient window {cab:#x} after {:?}; watching for late navigation",
                            p.first_seen.elapsed()
                        );
                        WATCH_RESTORED.with(|r| {
                            r.borrow_mut().push(RestoredWatch {
                                target: p.target,
                                tab_hint: p.tab_hint,
                                restored_at: Instant::now(),
                                folder_seen_at: None,
                                last_caught: None,
                            });
                        });
                    }
                    log::debug!("explorer catch: restored window {cab:#x} after {:?}", p.first_seen.elapsed());
                }
                PendingTarget::Tab { tab, .. } => {
                    let visible = unsafe { IsWindowVisible(HWND(tab as *mut _)) }.as_bool();
                    if !visible {
                        SEEN_TABS.with(|t| {
                            t.borrow_mut().remove(&tab);
                        });
                    } else if p.last_probe_transient {
                        WATCH_RESTORED.with(|r| {
                            r.borrow_mut().push(RestoredWatch {
                                target: p.target,
                                tab_hint: p.tab_hint,
                                restored_at: Instant::now(),
                                folder_seen_at: None,
                                last_caught: None,
                            });
                        });
                    }
                    log::debug!("explorer catch: left tab {tab:#x} alone after {:?}", p.first_seen.elapsed());
                }
            },
        }
    }

    WAITING.with(|w| w.borrow_mut().extend(keep));
    check_restored(&mut caught_batch);
    process_closing();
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

/// Case-insensitive Windows directory path equality (handles drive-letter casing and trailing slashes).
pub fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| -> String {
        let s = p.to_string_lossy();
        let trimmed = s.trim_end_matches(['\\', '/']);
        if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
            format!("{trimmed}\\").to_ascii_lowercase()
        } else {
            trimmed.to_ascii_lowercase()
        }
    };
    norm(a) == norm(b)
}

/// The command line that shows a caught place in rustyfiles: the selected item in its folder, or the folder.
pub fn args_for(c: &Caught) -> Vec<std::ffi::OsString> {
    match &c.selected {
        Some(item) if item.parent().is_some_and(|p| same_dir(p, c.folder.as_path())) => {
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

    /// Issue 4557: the quiet moment crosses from the process that ends to the resident process through the shared note.
    #[test]
    fn the_shared_quiet_note_reads_back() {
        assert_eq!(quiet_until_in("1797838378000"), 1797838378000);
        assert_eq!(quiet_until_in(" 1797838378000\n"), 1797838378000);
        assert_eq!(quiet_until_in(""), 0);
        assert_eq!(quiet_until_in("soon"), 0);
    }

    #[test]
    fn a_selected_item_of_the_folder_is_selected_and_anything_else_opens_the_folder() {
        let c = |f: &str, s: Option<&str>| Caught { folder: PathBuf::from(f), selected: s.map(PathBuf::from) };
        assert_eq!(args_for(&c(r"C:\Downloads", Some(r"C:\Downloads\a.zip"))), vec![std::ffi::OsString::from(r"/select,C:\Downloads\a.zip")]);
        assert_eq!(args_for(&c(r"c:\downloads\", Some(r"C:\Downloads\a.zip"))), vec![std::ffi::OsString::from(r"/select,C:\Downloads\a.zip")]);
        assert_eq!(args_for(&c(r"C:\Downloads", None)), vec![std::ffi::OsString::from(r"C:\Downloads")]);
        // (a selection outside the folder, as a search's would be: the folder)
        assert_eq!(args_for(&c(r"C:\Downloads", Some(r"D:\x\a.zip"))), vec![std::ffi::OsString::from(r"C:\Downloads")]);
    }

    #[test]
    fn transient_non_fs_classifies_win11_home_and_this_pc_vs_control_panel() {
        assert!(is_transient_non_fs(None));
        assert!(is_transient_non_fs(Some("")));
        assert!(is_transient_non_fs(Some("::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}")));
        assert!(is_transient_non_fs(Some("::{679F85CB-0220-4080-B29B-5540CC05AAB6}")));
        assert!(is_transient_non_fs(Some("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}")));
        assert!(!is_transient_non_fs(Some("::{26EE0668-A00A-44D7-9371-BEB064C98683}")));
        assert!(!is_transient_non_fs(Some("::{645FF040-5081-101B-9F08-00AA002F954E}")));
    }

    #[test]
    fn pending_state_machine_handles_win11_home_transition_and_virtual_restore() {
        let with_sel = Caught {
            folder: PathBuf::from(r"D:\Docs"),
            selected: Some(PathBuf::from(r"D:\Docs\report.pdf")),
        };
        let folder_only = Caught { folder: PathBuf::from(r"D:\Docs"), selected: None };
        let home = Some("::{F874310E-B6B7-47DC-BC84-B9E6B38F5903}".to_string());
        let control_panel = Some("::{26EE0668-A00A-44D7-9371-BEB064C98683}".to_string());

        // Selection ready -> instant takeover.
        assert_eq!(
            decide_pending(ExplorerProbe::FileSystem(with_sel.clone()), Duration::from_millis(30), None, None, None, 0),
            PendingDecision::TakeOver(with_sel.clone())
        );

        // Folder ready without selection -> wait during SELECT_GRACE for /select to settle.
        assert_eq!(
            decide_pending(
                ExplorerProbe::FileSystem(folder_only.clone()),
                Duration::from_millis(60),
                Some(Duration::from_millis(50)),
                None,
                Some(&folder_only), 0
            ),
            PendingDecision::KeepWaiting
        );

        // Once SELECT_GRACE elapses without selection -> take over the folder.
        assert_eq!(
            decide_pending(
                ExplorerProbe::FileSystem(folder_only.clone()),
                Duration::from_millis(250),
                Some(SELECT_GRACE),
                None,
                Some(&folder_only), 0
            ),
            PendingDecision::TakeOver(folder_only.clone())
        );

        // Win11 Home transiently appears right after explorer.exe /select spawns -> keep waiting during TRANSIENT_NON_FS_GRACE!
        assert_eq!(
            decide_pending(
                ExplorerProbe::NonFileSystem(home.clone()),
                Duration::from_millis(80),
                None,
                Some(Duration::from_millis(50)),
                None, HOME_CONFIRM_LOOKS
            ),
            PendingDecision::KeepWaiting
        );
        // A Home page in a preloaded frame or a new tab is not a confirmed Home launch.
        assert_eq!(
            decide_pending(
                ExplorerProbe::NonFileSystem(home),
                TRANSIENT_NON_FS_GRACE,
                None,
                Some(TRANSIENT_NON_FS_GRACE),
                None, 0
            ),
            PendingDecision::Restore
        );

        // Control Panel restores promptly after VIRTUAL_NON_FS_GRACE.
        assert_eq!(
            decide_pending(
                ExplorerProbe::NonFileSystem(control_panel.clone()),
                Duration::from_millis(60),
                None,
                Some(Duration::from_millis(40)),
                None, 0
            ),
            PendingDecision::KeepWaiting
        );
        assert_eq!(
            decide_pending(
                ExplorerProbe::NonFileSystem(control_panel),
                Duration::from_millis(220),
                None,
                Some(VIRTUAL_NON_FS_GRACE),
                None, 0
            ),
            PendingDecision::Restore
        );

        // Still pending before GIVE_UP -> keep waiting; at GIVE_UP -> restore so no window is ever stuck invisible.
        assert_eq!(
            decide_pending(ExplorerProbe::Pending, Duration::from_millis(300), None, None, None, 0),
            PendingDecision::KeepWaiting
        );
        assert_eq!(
            decide_pending(ExplorerProbe::Pending, GIVE_UP, None, None, None, 0),
            PendingDecision::Restore
        );
        // At GIVE_UP with a previously captured folder -> take over rather than abandoning it.
        assert_eq!(
            decide_pending(ExplorerProbe::Pending, GIVE_UP, None, None, Some(&folder_only), 0),
            PendingDecision::TakeOver(folder_only)
        );
    }

    #[test]
    fn close_retry_policy_waits_retries_and_gives_up() {
        assert_eq!(
            decide_close_retry(Duration::from_millis(50), Duration::from_millis(200)),
            CloseRetryAction::Wait
        );
        assert_eq!(
            decide_close_retry(CLOSE_RETRY_INTERVAL, Duration::from_millis(400)),
            CloseRetryAction::Retry
        );
        assert_eq!(
            decide_close_retry(Duration::from_millis(10), CLOSE_MAX_WAIT),
            CloseRetryAction::GiveUp
        );
    }

    #[test]
    fn suppressed_ex_style_adds_layered_and_toolwindow_and_clears_appwindow() {
        let orig = WS_EX_APPWINDOW.0 as isize;
        let next = suppressed_ex_style(orig);
        assert_ne!(next & WS_EX_LAYERED.0 as isize, 0);
        assert_ne!(next & WS_EX_TOOLWINDOW.0 as isize, 0);
        assert_eq!(next & WS_EX_APPWINDOW.0 as isize, 0);
    }

    #[test]
    fn home_requires_consecutive_looks_before_takeover() {
        let home = "::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}";
        let decision = |hits| decide_pending(ExplorerProbe::NonFileSystem(Some(home.into())), TRANSIENT_NON_FS_GRACE,
            None, Some(TRANSIENT_NON_FS_GRACE), None, hits);
        for hits in 1..HOME_CONFIRM_LOOKS {
            assert_eq!(decision(hits), PendingDecision::KeepWaiting);
        }
        assert_eq!(decision(HOME_CONFIRM_LOOKS), PendingDecision::TakeOver(Caught { folder: home.into(), selected: None }));
    }
}
