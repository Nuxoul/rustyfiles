//! Double-clicking blank space on the Windows desktop launches rustyfiles (Directory Opus's "From the Desktop").
//!
//! HOW. A low-level mouse hook (`WH_MOUSE_LL`) runs on a dedicated lightweight thread only while the feature is enabled. The hook
//! callback itself never calls into Explorer or UI Automation, never blocks, and never swallows any mouse event: it only records
//! activity for the watchdog, tracks two unmodified left clicks within Windows' double-click time and rectangle, and sends candidate
//! coordinates over an `mpsc` channel to a separate worker thread (so `LowLevelHooksTimeout` can never silently kill the hook).
//!
//! On the worker thread, we verify that the clicked point is on the Windows desktop (`SysListView32` inside `SHELLDLL_DefView` under
//! `Progman`/`WorkerW`, or `SHELLDLL_DefView`/desktop `Progman`/`WorkerW` and wallpaper-engine children hosted inside them when icons
//! are hidden or on secondary monitors) AND not on a desktop icon or inline rename box — using UI Automation
//! (`IUIAutomation::ElementFromPoint`) with `LVM_GETSELECTEDCOUNT` fallback, requiring zero process injection.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, UIA_CONTROLTYPE_ID, UIA_EditControlTypeId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
    UIA_PaneControlTypeId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetDoubleClickTime, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, FindWindowExW, GA_PARENT, GA_ROOT, GetAncestor, GetCursorPos, GetMessageW, GetSystemMetrics,
    HHOOK, KillTimer, MSLLHOOKSTRUCT, MSG, PostThreadMessageW, SM_CXDOUBLECLK, SM_CYDOUBLECLK, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, SetTimer, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_QUIT, WM_RBUTTONDOWN, WM_TIMER, WindowFromPoint,
};
use windows::core::PCWSTR;

use crate::look::target::class_of;
use crate::wide::wide;

/// `LLMHF_INJECTED` (injected mouse input, ignored so synthetic clicks never trigger).
const LLMHF_INJECTED: u32 = 0x0000_0001;
/// `LVM_GETSELECTEDCOUNT` (`LVM_FIRST + 50`).
const LVM_GETSELECTEDCOUNT: u32 = 0x1000 + 50;
/// Watchdog poll interval on the hook thread to detect silent Windows hook eviction (e.g. after UAC / lock screen).
const WATCHDOG_MS: u32 = 5_000;
/// If the cursor moved while the hook saw zero mouse events for longer than this, reinstall `WH_MOUSE_LL`.
const HOOK_STALE_MS: u64 = 4_000;
/// Minimum interval between automatic hook reinstalls so hovering an elevated window never thrashes.
const MIN_REINSTALL_MS: u64 = 15_000;

static ON: AtomicBool = AtomicBool::new(false);
static THREAD_ID: AtomicU32 = AtomicU32::new(0);
static LAST_HOOK_MS: AtomicU64 = AtomicU64::new(0);
static HANDLER: Mutex<Option<Box<dyn Fn() + Send + Sync>>> = Mutex::new(None);
static STATE: Mutex<DoubleClickDetector> = Mutex::new(DoubleClickDetector::new());
static WORKER_TX: Mutex<Option<std::sync::mpsc::Sender<POINT>>> = Mutex::new(None);
/// Serializes starting/stopping the hook thread so rapid setting toggles never spawn two threads.
static LIFECYCLE: Mutex<()> = Mutex::new(());

fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Pure watchdog rule: reinstall the hook when the cursor actually moved, the hook saw nothing for `HOOK_STALE_MS`,
/// and we haven't already reinstalled within `MIN_REINSTALL_MS`.
pub(crate) fn should_reinstall_hook(cursor_moved: bool, now: u64, last_event: u64, last_reinstall: u64) -> bool {
    cursor_moved
        && now.saturating_sub(last_event) > HOOK_STALE_MS
        && now.saturating_sub(last_reinstall) >= MIN_REINSTALL_MS
}

/// Pure state machine matching two left clicks within Windows' double-click time and distance box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Click {
    x: i32,
    y: i32,
    time_ms: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DoubleClickDetector {
    last: Option<Click>,
}

impl DoubleClickDetector {
    pub(crate) const fn new() -> Self {
        Self { last: None }
    }

    pub(crate) fn reset(&mut self) {
        self.last = None;
    }

    /// Records a left-button press at `(x, y, time_ms)`. Returns `true` when it completes a double-click within `max_ms` and
    /// `max_dx`/`max_dy`. Resets after firing so a triple-click does not fire twice.
    pub(crate) fn on_left_down(&mut self, x: i32, y: i32, time_ms: u32, max_ms: u32, max_dx: i32, max_dy: i32) -> bool {
        let now = Click { x, y, time_ms };
        if let Some(prev) = self.last {
            let dt = time_ms.wrapping_sub(prev.time_ms);
            let dx = x.saturating_sub(prev.x).unsigned_abs();
            let dy = y.saturating_sub(prev.y).unsigned_abs();
            if dt <= max_ms && dx <= max_dx.max(1) as u32 && dy <= max_dy.max(1) as u32 {
                self.last = None;
                return true;
            }
        }
        self.last = Some(now);
        false
    }
}

/// What kind of desktop window the pointer hit, from the class names of the hit window and its ancestors (pure).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DesktopHit {
    /// Desktop icon ListView (`SysListView32` -> `SHELLDLL_DefView` -> `Progman`/`WorkerW`); needs icon hit-test.
    IconList,
    /// Desktop shell surface with icons hidden, or a wallpaper host (`Progman`/`WorkerW` and wallpaper-engine children).
    BlankSurface,
    /// Any other window (normal app, taskbar, widget, rename box, Explorer child rebar, etc.).
    Other,
}

pub(crate) fn classify_desktop_classes(
    class: &str,
    parent: &str,
    grandparent: &str,
    root: &str,
    has_defview_child: bool,
) -> DesktopHit {
    let is_host = |c: &str| matches!(c, "Progman" | "WorkerW");
    // Never intercept inline icon renaming on the desktop.
    if class == "Edit" {
        return DesktopHit::Other;
    }
    if class == "SysListView32" && ((parent == "SHELLDLL_DefView" && is_host(grandparent)) || is_host(root)) {
        return DesktopHit::IconList;
    }
    if class == "SHELLDLL_DefView" && (is_host(parent) || is_host(root)) {
        return DesktopHit::BlankSurface;
    }
    if is_host(class) && (has_defview_child || is_host(root)) {
        return DesktopHit::BlankSurface;
    }
    // Live wallpaper engines (e.g. Wallpaper Engine's SDL/Chromium child windows) are parented inside a top-level
    // desktop `WorkerW` or `Progman`. Explorer's own rebar `WorkerW` lives under `CabinetWClass` / `Shell_TrayWnd`,
    // whose `root` is NOT a desktop host, so normal apps and toolbars remain `Other`.
    if is_host(root) {
        return DesktopHit::BlankSurface;
    }
    DesktopHit::Other
}

/// Decides from the UI Automation control type at the clicked point inside `SysListView32` whether the point is blank space.
/// Returns `Some(true)` for list/pane/window background, `Some(false)` for an icon/editor/other child, `None` if UIA could not answer.
pub(crate) fn uia_is_blank(control_type: Option<UIA_CONTROLTYPE_ID>) -> Option<bool> {
    match control_type {
        Some(t) if t == UIA_ListControlTypeId || t == UIA_PaneControlTypeId || t == UIA_WindowControlTypeId => Some(true),
        Some(t) if t == UIA_ListItemControlTypeId || t == UIA_EditControlTypeId => Some(false),
        Some(_) => Some(false),
        None => None,
    }
}

/// Turns desktop blank-area double-click detection on or off.
/// When `on` is `false`, the mouse hook is removed and the watcher threads exit completely.
pub fn set(on: bool, on_trigger: impl Fn() + Send + Sync + 'static) {
    let _guard = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    ON.store(on, Ordering::Relaxed);
    if !on {
        if let Ok(mut s) = STATE.lock() {
            s.reset();
        }
        if let Ok(mut tx) = WORKER_TX.lock() {
            *tx = None;
        }
        let tid = THREAD_ID.swap(0, Ordering::AcqRel);
        if tid != 0 {
            let _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        if let Ok(mut h) = HANDLER.lock() {
            *h = None;
        }
        return;
    }
    if let Ok(mut h) = HANDLER.lock() {
        *h = Some(Box::new(on_trigger));
    }
    if THREAD_ID.load(Ordering::Acquire) != 0 {
        return;
    }
    let (pt_tx, pt_rx) = std::sync::mpsc::channel::<POINT>();
    if let Ok(mut tx) = WORKER_TX.lock() {
        *tx = Some(pt_tx);
    }
    if let Err(e) = std::thread::Builder::new().name("desktop-dblclick-worker".into()).spawn(move || run_worker(pt_rx)) {
        log::warn!("desktop double-click: failed to start worker thread: {e}");
        if let Ok(mut tx) = WORKER_TX.lock() {
            *tx = None;
        }
        return;
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<u32>();
    let spawned = std::thread::Builder::new().name("desktop-dblclick".into()).spawn(move || run_hook(ready_tx));
    match spawned {
        Ok(_) => {
            if let Ok(tid) = ready_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                if tid != 0 {
                    THREAD_ID.store(tid, Ordering::Release);
                } else if let Ok(mut tx) = WORKER_TX.lock() {
                    *tx = None;
                }
            }
        }
        Err(e) => {
            log::warn!("desktop double-click: failed to start hook thread: {e}");
            if let Ok(mut tx) = WORKER_TX.lock() {
                *tx = None;
            }
        }
    }
}

fn any_modifier_down() -> bool {
    let down = |vk: i32| unsafe { GetAsyncKeyState(vk) < 0 };
    down(VK_CONTROL.0 as i32)
        || down(VK_SHIFT.0 as i32)
        || down(VK_MENU.0 as i32)
        || down(VK_LWIN.0 as i32)
        || down(VK_RWIN.0 as i32)
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let msg = wparam.0 as u32;
        if matches!(msg, WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
            LAST_HOOK_MS.store(now_ms(), Ordering::Relaxed);
        }
        if msg == WM_LBUTTONDOWN && ON.load(Ordering::Relaxed) {
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            if (info.flags & LLMHF_INJECTED) == 0 {
                if any_modifier_down() {
                    if let Ok(mut s) = STATE.lock() {
                        s.reset();
                    }
                } else {
                    let max_ms = unsafe { GetDoubleClickTime() }.clamp(100, 1500);
                    // `GetSystemMetrics(SM_CXDOUBLECLK)` is 96-DPI (typically 4px), while `MSLLHOOKSTRUCT.pt` is in
                    // physical pixels — give high-DPI screens enough tolerance so natural double-clicks never miss.
                    let max_dx = (unsafe { GetSystemMetrics(SM_CXDOUBLECLK) } * 2).max(12);
                    let max_dy = (unsafe { GetSystemMetrics(SM_CYDOUBLECLK) } * 2).max(12);
                    let fired = STATE
                        .lock()
                        .map(|mut s| s.on_left_down(info.pt.x, info.pt.y, info.time, max_ms, max_dx, max_dy))
                        .unwrap_or(false);
                    if fired {
                        if let Ok(tx) = WORKER_TX.try_lock()
                            && let Some(tx) = tx.as_ref()
                        {
                            let _ = tx.send(info.pt);
                        }
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(Some(HHOOK::default()), code, wparam, lparam) }
}

fn has_defview_child(hwnd: HWND) -> bool {
    let cls = wide("SHELLDLL_DefView");
    unsafe { FindWindowExW(Some(hwnd), None, PCWSTR(cls.as_ptr()), PCWSTR::null()) }
        .ok()
        .is_some_and(|h| !h.is_invalid())
}

fn hit_at(pt: POINT) -> (DesktopHit, HWND) {
    let hwnd = unsafe { WindowFromPoint(pt) };
    if hwnd.is_invalid() {
        return (DesktopHit::Other, HWND::default());
    }
    let class = class_of(hwnd);
    let parent = unsafe { GetAncestor(hwnd, GA_PARENT) };
    let parent_class = if parent.is_invalid() { String::new() } else { class_of(parent) };
    let grandparent = if parent.is_invalid() { HWND::default() } else { unsafe { GetAncestor(parent, GA_PARENT) } };
    let gp_class = if grandparent.is_invalid() { String::new() } else { class_of(grandparent) };
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let root_class = if root.is_invalid() { class.clone() } else { class_of(root) };
    let defview_child = matches!(class.as_str(), "Progman" | "WorkerW") && has_defview_child(hwnd);
    let hit = classify_desktop_classes(&class, &parent_class, &gp_class, &root_class, defview_child);
    log::debug!(
        "desktop double-click: hit at ({}, {}) -> {hit:?} (class={class}, parent={parent_class}, gp={gp_class}, root={root_class}, defview={defview_child})",
        pt.x,
        pt.y
    );
    (hit, hwnd)
}

fn is_blank_desktop_point(pt: POINT, uia: Option<&IUIAutomation>) -> bool {
    let (hit, hwnd) = hit_at(pt);
    match hit {
        DesktopHit::Other => false,
        DesktopHit::BlankSurface => true,
        DesktopHit::IconList => {
            if let Some(uia) = uia {
                let ct = unsafe { uia.ElementFromPoint(pt) }
                    .ok()
                    .and_then(|el| unsafe { el.CurrentControlType() }.ok());
                if let Some(blank) = uia_is_blank(ct) {
                    log::debug!("desktop double-click: UIA control_type={ct:?} -> blank={blank}");
                    return blank;
                }
            }
            // Fallback when UI Automation is unavailable: no desktop icon is selected.
            let mut selected = 0usize;
            let ok = unsafe {
                SendMessageTimeoutW(
                    hwnd,
                    LVM_GETSELECTEDCOUNT,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    100,
                    Some(&mut selected),
                )
            };
            ok.0 != 0 && selected == 0
        }
    }
}

/// Separate worker thread that owns COM/UIA so cross-process desktop hit-testing never stalls `WH_MOUSE_LL`.
fn run_worker(rx: std::sync::mpsc::Receiver<POINT>) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let uia: Option<IUIAutomation> = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok();
    while let Ok(pt) = rx.recv() {
        if !ON.load(Ordering::Relaxed) {
            continue;
        }
        if is_blank_desktop_point(pt, uia.as_ref()) {
            log::info!("desktop double-click: blank desktop hit at ({}, {}), launching", pt.x, pt.y);
            if let Ok(h) = HANDLER.lock()
                && let Some(f) = h.as_ref()
            {
                f();
            }
        }
    }
    drop(uia);
    if com_ok {
        unsafe { CoUninitialize() };
    }
}

fn run_hook(ready: std::sync::mpsc::Sender<u32>) {
    let tid = unsafe { GetCurrentThreadId() };
    let Ok(mut hook) = (unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) }) else {
        log::warn!("desktop double-click: SetWindowsHookExW failed");
        let _ = ready.send(0);
        return;
    };
    let start = now_ms();
    LAST_HOOK_MS.store(start, Ordering::Relaxed);
    let timer_id = unsafe { SetTimer(None, 0, WATCHDOG_MS, None) };
    let mut last_cursor: Option<POINT> = None;
    let mut last_reinstall_ms: u64 = start;
    log::info!("desktop double-click: mouse hook installed (tid={tid})");
    let _ = ready.send(tid);
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.message == WM_TIMER && ON.load(Ordering::Relaxed) {
            let mut cur = POINT::default();
            if unsafe { GetCursorPos(&mut cur) }.is_ok() {
                let moved = last_cursor.is_some_and(|prev| prev.x != cur.x || prev.y != cur.y);
                last_cursor = Some(cur);
                let now = now_ms();
                let last_ev = LAST_HOOK_MS.load(Ordering::Relaxed);
                if should_reinstall_hook(moved, now, last_ev, last_reinstall_ms) {
                    log::warn!("desktop double-click: mouse hook stopped seeing events; reinstalling");
                    let _ = unsafe { UnhookWindowsHookEx(hook) };
                    match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) } {
                        Ok(fresh) => {
                            hook = fresh;
                            LAST_HOOK_MS.store(now, Ordering::Relaxed);
                            last_reinstall_ms = now;
                        }
                        Err(e) => {
                            log::error!("desktop double-click: hook reinstall failed: {e}");
                            last_reinstall_ms = now;
                        }
                    }
                }
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if timer_id != 0 {
        let _ = unsafe { KillTimer(None, timer_id) };
    }
    let _ = unsafe { UnhookWindowsHookEx(hook) };
    THREAD_ID.compare_exchange(tid, 0, Ordering::AcqRel, Ordering::Relaxed).ok();
    if let Ok(mut tx) = WORKER_TX.lock() {
        *tx = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Accessibility::UIA_ButtonControlTypeId;

    #[test]
    fn detector_fires_within_time_and_distance_and_debounces_triple_click() {
        let mut d = DoubleClickDetector::new();
        assert!(!d.on_left_down(100, 200, 1000, 500, 12, 12));
        assert!(d.on_left_down(108, 194, 1250, 500, 12, 12));
        // third click right after must start a fresh pair, not fire again
        assert!(!d.on_left_down(108, 194, 1350, 500, 12, 12));
        assert!(d.on_left_down(108, 194, 1500, 500, 12, 12));
    }

    #[test]
    fn detector_rejects_slow_or_distant_clicks_and_handles_negative_coords_and_wrap() {
        let mut d = DoubleClickDetector::new();
        // too slow
        assert!(!d.on_left_down(0, 0, 1000, 500, 12, 12));
        assert!(!d.on_left_down(0, 0, 1501, 500, 12, 12));
        // too far
        assert!(!d.on_left_down(20, 20, 1600, 500, 12, 12));
        // negative secondary monitor coordinates + u32 timestamp wraparound
        d.reset();
        assert!(!d.on_left_down(-1900, -50, u32::MAX - 100, 500, 12, 12));
        assert!(d.on_left_down(-1894, -56, 120, 500, 12, 12));
    }

    #[test]
    fn desktop_window_class_hierarchy_matches_desktop_and_wallpaper_engine_only() {
        // Classic Explorer desktop with icons shown
        assert_eq!(classify_desktop_classes("SysListView32", "SHELLDLL_DefView", "Progman", "Progman", false), DesktopHit::IconList);
        assert_eq!(classify_desktop_classes("SysListView32", "SHELLDLL_DefView", "WorkerW", "WorkerW", false), DesktopHit::IconList);
        // Desktop with icons hidden
        assert_eq!(classify_desktop_classes("SHELLDLL_DefView", "WorkerW", "", "WorkerW", false), DesktopHit::BlankSurface);
        assert_eq!(classify_desktop_classes("Progman", "", "", "Progman", true), DesktopHit::BlankSurface);
        // Top-level WorkerW wallpaper surface (Win11 24H2/25H2 or secondary monitor)
        assert_eq!(classify_desktop_classes("WorkerW", "", "", "WorkerW", false), DesktopHit::BlankSurface);
        // Wallpaper Engine child windows hosted inside desktop WorkerW or Progman
        assert_eq!(classify_desktop_classes("SDL_app", "WorkerW", "", "WorkerW", false), DesktopHit::BlankSurface);
        assert_eq!(classify_desktop_classes("Chrome_RenderWidgetHostHWND", "Chrome_WidgetWin_1", "WorkerW", "Progman", false), DesktopHit::BlankSurface);
        // Inline desktop icon rename box must NEVER trigger
        assert_eq!(classify_desktop_classes("Edit", "SysListView32", "SHELLDLL_DefView", "WorkerW", false), DesktopHit::Other);
        // Explorer's own rebar WorkerW & folder view live under CabinetWClass, NOT desktop host
        assert_eq!(classify_desktop_classes("WorkerW", "ReBarWindow32", "CabinetWClass", "CabinetWClass", false), DesktopHit::Other);
        assert_eq!(classify_desktop_classes("SysListView32", "DirectUIHWND", "CabinetWClass", "CabinetWClass", false), DesktopHit::Other);
        // Taskbar and normal apps
        assert_eq!(classify_desktop_classes("Shell_TrayWnd", "", "", "Shell_TrayWnd", false), DesktopHit::Other);
        assert_eq!(classify_desktop_classes("WorkerW", "Shell_TrayWnd", "", "Shell_TrayWnd", false), DesktopHit::Other);
    }

    #[test]
    fn uia_control_type_distinguishes_blank_desktop_from_icons_and_rename_boxes() {
        assert_eq!(uia_is_blank(Some(UIA_ListControlTypeId)), Some(true));
        assert_eq!(uia_is_blank(Some(UIA_PaneControlTypeId)), Some(true));
        assert_eq!(uia_is_blank(Some(UIA_WindowControlTypeId)), Some(true));
        assert_eq!(uia_is_blank(Some(UIA_ListItemControlTypeId)), Some(false));
        assert_eq!(uia_is_blank(Some(UIA_EditControlTypeId)), Some(false));
        assert_eq!(uia_is_blank(Some(UIA_ButtonControlTypeId)), Some(false));
        assert_eq!(uia_is_blank(None), None);
    }

    #[test]
    fn watchdog_reinstalls_only_when_cursor_moved_and_hook_is_silent_and_cooled_down() {
        assert!(!should_reinstall_hook(false, 30_000, 0, 0));
        assert!(!should_reinstall_hook(true, 20_000, 18_000, 0));
        assert!(!should_reinstall_hook(true, 20_000, 0, 10_000));
        assert!(should_reinstall_hook(true, 20_000, 10_000, 0));
    }
}
