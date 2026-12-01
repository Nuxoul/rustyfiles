//! Double-clicking blank space on the Windows desktop launches rustyfiles (Directory Opus's "From the Desktop").
//!
//! HOW. A low-level mouse hook (`WH_MOUSE_LL`) runs on a thread of its own only while the feature is enabled. The hook callback
//! itself never calls into Explorer or UI Automation and never swallows any mouse event: it only tracks two unmodified left clicks
//! within Windows' double-click time and rectangle, and posts the coordinates to its own message loop.
//!
//! Off the hook callback, the thread verifies that the clicked point is on the Windows desktop (`SysListView32` inside
//! `SHELLDLL_DefView` under `Progman`/`WorkerW`, or `SHELLDLL_DefView`/host when desktop icons are hidden) AND not on a desktop
//! icon or inline rename box — using UI Automation (`IUIAutomation::ElementFromPoint`) with `LVM_GETSELECTEDCOUNT` fallback,
//! requiring zero process injection (`OpenProcess`/`VirtualAllocEx`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, UIA_CONTROLTYPE_ID, UIA_EditControlTypeId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetDoubleClickTime, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, FindWindowExW, GA_PARENT, GetAncestor, GetMessageW, GetSystemMetrics, HHOOK,
    MSLLHOOKSTRUCT, MSG, PostThreadMessageW, SM_CXDOUBLECLK, SM_CYDOUBLECLK, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_QUIT, WM_USER, WindowFromPoint,
};
use windows::core::PCWSTR;

use crate::look::target::class_of;
use crate::wide::wide;

/// Posted from the low-level mouse hook callback to its own thread's loop when a candidate double-click occurs.
const WM_CHECK_DESKTOP: u32 = WM_USER + 0x41;
/// `LLMHF_INJECTED` (injected mouse input, ignored so synthetic clicks never trigger).
const LLMHF_INJECTED: u32 = 0x0000_0001;
/// `LVM_GETSELECTEDCOUNT` (`LVM_FIRST + 50`).
const LVM_GETSELECTEDCOUNT: u32 = 0x1000 + 50;

static ON: AtomicBool = AtomicBool::new(false);
static THREAD_ID: AtomicU32 = AtomicU32::new(0);
static HANDLER: Mutex<Option<Box<dyn Fn() + Send + Sync>>> = Mutex::new(None);
static STATE: Mutex<DoubleClickDetector> = Mutex::new(DoubleClickDetector::new());
/// Serializes starting/stopping the hook thread so rapid setting toggles never spawn two threads.
static LIFECYCLE: Mutex<()> = Mutex::new(());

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
    /// `max_dx`/`max_dy` (half of `SM_CXDOUBLECLK`/`SM_CYDOUBLECLK`, matching Win32's centered double-click rectangle).
    /// Resets after firing so a triple-click does not fire twice.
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
    /// Desktop shell surface with icons hidden (`SHELLDLL_DefView` -> `Progman`/`WorkerW`, or host with `SHELLDLL_DefView` child).
    BlankSurface,
    /// Any other window (normal app, taskbar, widget, rename box, etc.).
    Other,
}

pub(crate) fn classify_desktop_classes(class: &str, parent: &str, grandparent: &str, has_defview_child: bool) -> DesktopHit {
    let is_host = |c: &str| matches!(c, "Progman" | "WorkerW");
    match class {
        "SysListView32" if parent == "SHELLDLL_DefView" && is_host(grandparent) => DesktopHit::IconList,
        "SHELLDLL_DefView" if is_host(parent) => DesktopHit::BlankSurface,
        c if is_host(c) && has_defview_child => DesktopHit::BlankSurface,
        _ => DesktopHit::Other,
    }
}

/// Decides from the UI Automation control type at the clicked point inside `SysListView32` whether the point is blank space.
/// Returns `Some(true)` for list background, `Some(false)` for an icon/editor/other child, `None` if UIA could not answer.
pub(crate) fn uia_is_blank(control_type: Option<UIA_CONTROLTYPE_ID>) -> Option<bool> {
    match control_type {
        Some(t) if t == UIA_ListControlTypeId => Some(true),
        Some(t) if t == UIA_ListItemControlTypeId || t == UIA_EditControlTypeId => Some(false),
        Some(_) => Some(false),
        None => None,
    }
}

/// Turns desktop blank-area double-click detection on or off.
/// When `on` is `false`, the mouse hook is removed and the watcher thread exits completely.
pub fn set(on: bool, on_trigger: impl Fn() + Send + Sync + 'static) {
    let _guard = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    ON.store(on, Ordering::Relaxed);
    if !on {
        if let Ok(mut s) = STATE.lock() {
            s.reset();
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
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<u32>();
    let spawned = std::thread::Builder::new().name("desktop-dblclick".into()).spawn(move || run(ready_tx));
    match spawned {
        Ok(_) => {
            if let Ok(tid) = ready_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                if tid != 0 {
                    THREAD_ID.store(tid, Ordering::Release);
                }
            }
        }
        Err(e) => log::warn!("desktop double-click: failed to start thread: {e}"),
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
    if code >= 0 && wparam.0 as u32 == WM_LBUTTONDOWN && ON.load(Ordering::Relaxed) {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if (info.flags & LLMHF_INJECTED) == 0 {
            if any_modifier_down() {
                if let Ok(mut s) = STATE.lock() {
                    s.reset();
                }
            } else {
                let max_ms = unsafe { GetDoubleClickTime() }.clamp(100, 1500);
                let max_dx = (unsafe { GetSystemMetrics(SM_CXDOUBLECLK) } / 2).max(4);
                let max_dy = (unsafe { GetSystemMetrics(SM_CYDOUBLECLK) } / 2).max(4);
                let fired = STATE
                    .lock()
                    .map(|mut s| s.on_left_down(info.pt.x, info.pt.y, info.time, max_ms, max_dx, max_dy))
                    .unwrap_or(false);
                if fired {
                    let tid = THREAD_ID.load(Ordering::Acquire);
                    if tid != 0 {
                        // Preserve full 32-bit signed coordinates (including negative multi-monitor coordinates).
                        let wp = WPARAM(info.pt.x as u32 as usize);
                        let lp = LPARAM(info.pt.y as u32 as isize);
                        let _ = unsafe { PostThreadMessageW(tid, WM_CHECK_DESKTOP, wp, lp) };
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
    let defview_child = matches!(class.as_str(), "Progman" | "WorkerW") && has_defview_child(hwnd);
    (classify_desktop_classes(&class, &parent_class, &gp_class, defview_child), hwnd)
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

fn run(ready: std::sync::mpsc::Sender<u32>) {
    let tid = unsafe { GetCurrentThreadId() };
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let uia: Option<IUIAutomation> = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok();
    let hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) };
    let Ok(hook) = hook else {
        log::warn!("desktop double-click: SetWindowsHookExW failed");
        let _ = ready.send(0);
        if com_ok {
            unsafe { CoUninitialize() };
        }
        return;
    };
    let _ = ready.send(tid);
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.message == WM_CHECK_DESKTOP {
            if ON.load(Ordering::Relaxed) {
                let pt = POINT { x: msg.wParam.0 as u32 as i32, y: msg.lParam.0 as u32 as i32 };
                if is_blank_desktop_point(pt, uia.as_ref()) {
                    if let Ok(h) = HANDLER.lock()
                        && let Some(f) = h.as_ref()
                    {
                        f();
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
    let _ = unsafe { UnhookWindowsHookEx(hook) };
    THREAD_ID.compare_exchange(tid, 0, Ordering::AcqRel, Ordering::Relaxed).ok();
    drop(uia);
    if com_ok {
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Accessibility::UIA_ButtonControlTypeId;

    #[test]
    fn detector_fires_within_time_and_distance_and_debounces_triple_click() {
        let mut d = DoubleClickDetector::new();
        assert!(!d.on_left_down(100, 200, 1000, 500, 4, 4));
        assert!(d.on_left_down(102, 198, 1250, 500, 4, 4));
        // third click right after must start a fresh pair, not fire again
        assert!(!d.on_left_down(102, 198, 1350, 500, 4, 4));
        assert!(d.on_left_down(102, 198, 1500, 500, 4, 4));
    }

    #[test]
    fn detector_rejects_slow_or_distant_clicks_and_handles_negative_coords_and_wrap() {
        let mut d = DoubleClickDetector::new();
        // too slow
        assert!(!d.on_left_down(0, 0, 1000, 500, 4, 4));
        assert!(!d.on_left_down(0, 0, 1501, 500, 4, 4));
        // too far
        assert!(!d.on_left_down(10, 10, 1600, 500, 4, 4));
        // negative secondary monitor coordinates + u32 timestamp wraparound
        d.reset();
        assert!(!d.on_left_down(-1900, -50, u32::MAX - 100, 500, 4, 4));
        assert!(d.on_left_down(-1898, -52, 120, 500, 4, 4));
    }

    #[test]
    fn desktop_window_class_hierarchy_matches_only_desktop_surfaces() {
        assert_eq!(classify_desktop_classes("SysListView32", "SHELLDLL_DefView", "Progman", false), DesktopHit::IconList);
        assert_eq!(classify_desktop_classes("SysListView32", "SHELLDLL_DefView", "WorkerW", false), DesktopHit::IconList);
        assert_eq!(classify_desktop_classes("SHELLDLL_DefView", "WorkerW", "", false), DesktopHit::BlankSurface);
        assert_eq!(classify_desktop_classes("Progman", "", "", true), DesktopHit::BlankSurface);
        assert_eq!(classify_desktop_classes("WorkerW", "", "", false), DesktopHit::Other);
        assert_eq!(classify_desktop_classes("SysListView32", "DirectUIHWND", "CabinetWClass", false), DesktopHit::Other);
        assert_eq!(classify_desktop_classes("Shell_TrayWnd", "", "", false), DesktopHit::Other);
    }

    #[test]
    fn uia_control_type_distinguishes_list_background_from_icons_and_rename_boxes() {
        assert_eq!(uia_is_blank(Some(UIA_ListControlTypeId)), Some(true));
        assert_eq!(uia_is_blank(Some(UIA_ListItemControlTypeId)), Some(false));
        assert_eq!(uia_is_blank(Some(UIA_EditControlTypeId)), Some(false));
        assert_eq!(uia_is_blank(Some(UIA_ButtonControlTypeId)), Some(false));
        assert_eq!(uia_is_blank(None), None);
    }
}
