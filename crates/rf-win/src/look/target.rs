//! Ön plandaki pencerenin türü (Explorer, masaüstü, iletişim kutusu…) ve içindeki seçili öğe.

use std::path::PathBuf;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IDataObject, IDispatch, IServiceProvider};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{
    CSIDL_DESKTOP, IFolderView, IPersistFolder2, IShellBrowser, IShellItemArray, IShellWindows, IWebBrowserApp,
    SHCreateShellItemArrayFromDataObject, SHGetNameFromIDList, SID_STopLevelBrowser, SIGDN, SIGDN_DESKTOPABSOLUTEPARSING,
    SIGDN_FILESYSPATH, SVGIO_SELECTION, SWC_DESKTOP, SWFO_NEEDDISPATCH, ShellWindows,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GA_ROOT, GUI_CARETBLINKING, GUI_INMENUMODE, GUI_POPUPMENUMODE, GUITHREADINFO, GetAncestor, GetClassNameW,
    GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
};
use windows::core::{Interface, PCWSTR};

use crate::wide::wide;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind { Explorer, Desktop, Dialog, Everything, DirectoryOpus, None }

/// Pencere sınıfı ve içeriğinden hedef türü (saf).
pub fn classify(class: &str, _title: &str, has_shell_view: bool, has_dui_view: bool) -> TargetKind {
    match class {
        "CabinetWClass" | "ExploreWClass" => TargetKind::Explorer,
        "Progman" | "WorkerW" if has_shell_view => TargetKind::Desktop,
        "#32770" if has_dui_view => TargetKind::Dialog,
        "dopus.lister" => TargetKind::DirectoryOpus,
        c if c.starts_with("EVERYTHING") => TargetKind::Everything,
        _ => TargetKind::None,
    }
}

pub(crate) fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn child(parent: HWND, class: &str) -> Option<HWND> {
    let c = wide(class);
    unsafe { FindWindowExW(Some(parent), None, PCWSTR(c.as_ptr()), PCWSTR::null()) }.ok().filter(|h| !h.is_invalid())
}

/// Ön plandaki pencere ve türü.
pub fn foreground_target() -> (TargetKind, isize) {
    let h = unsafe { GetForegroundWindow() };
    if h.is_invalid() {
        return (TargetKind::None, 0);
    }
    let class = class_of(h);
    let shell_view = matches!(class.as_str(), "Progman" | "WorkerW") && child(h, "SHELLDLL_DefView").is_some();
    let dui = class == "#32770" && child(h, "DUIViewWndClassName").is_some();
    // başlık okunmaz: GetWindowTextW kendi sürecimizin penceresine mesaj gönderir (kancada beklenmemeli)
    (classify(&class, "", shell_view, dui), h.0 as isize)
}

/// Pencerenin iş parçacığında yazı yazılıyor mu (imleç var, menü açık ya da Explorer arama kutusu odakta).
pub fn is_typing(hwnd: isize) -> bool {
    let h = HWND(hwnd as *mut _);
    let tid = unsafe { GetWindowThreadProcessId(h, None) };
    if tid == 0 {
        return false;
    }
    let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    if unsafe { GetGUIThreadInfo(tid, &mut info) }.is_err() {
        return false;
    }
    if !info.hwndCaret.is_invalid() || (info.flags.0 & (GUI_CARETBLINKING.0 | GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0)) != 0 {
        return true;
    }
    !info.hwndFocus.is_invalid() && class_of(info.hwndFocus) == "Windows.UI.Core.CoreWindow"
}

fn browser_of(disp: &IDispatch) -> Option<IShellBrowser> {
    let sp: IServiceProvider = disp.cast().ok()?;
    unsafe { sp.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) }.ok()
}

/// Lists direct `ShellTabWindowClass` child window handles of an Explorer `CabinetWClass` frame.
pub fn explorer_tabs(cabinet_hwnd: isize) -> Vec<isize> {
    let parent = HWND(cabinet_hwnd as *mut _);
    let cls = wide("ShellTabWindowClass");
    let mut out = Vec::new();
    let mut after: Option<HWND> = None;
    loop {
        let next = unsafe { FindWindowExW(Some(parent), after, PCWSTR(cls.as_ptr()), PCWSTR::null()) }
            .ok()
            .filter(|h| !h.is_invalid());
        let Some(h) = next else { break };
        out.push(h.0 as isize);
        after = Some(h);
    }
    out
}

/// Finds the `(IShellBrowser, Option<IWebBrowserApp>)` for a top-level Explorer frame, preferring `preferred_tab`
/// (or the top-most `ShellTabWindowClass` child) and falling back to any tab/browser belonging to `hwnd`.
fn explorer_entry_for_window(
    windows: &IShellWindows,
    hwnd: HWND,
    preferred_tab: Option<HWND>,
) -> Option<(Option<IShellBrowser>, Option<IWebBrowserApp>)> {
    let tab = preferred_tab.or_else(|| child(hwnd, "ShellTabWindowClass"));
    let count = unsafe { windows.Count() }.ok()?;
    let mut fallback: Option<(Option<IShellBrowser>, Option<IWebBrowserApp>)> = None;
    let target_raw = hwnd.0 as isize;
    for i in 0..count {
        let Ok(disp) = (unsafe { windows.Item(&VARIANT::from(i)) }) else { continue };
        let wb = disp.cast::<IWebBrowserApp>().ok();
        let wb_matches = wb.as_ref().and_then(|w| unsafe { w.HWND() }.ok()).is_some_and(|h| h.0 == target_raw);
        if let Some(b) = browser_of(&disp) {
            if let Ok(bh) = unsafe { b.GetWindow() } {
                if Some(bh) == tab {
                    return Some((Some(b), wb));
                }
                if bh == hwnd || unsafe { GetAncestor(bh, GA_ROOT) } == hwnd || wb_matches {
                    fallback.get_or_insert_with(|| (Some(b), wb));
                    continue;
                }
            }
        }
        if wb_matches && fallback.is_none() {
            fallback = Some((None, wb));
        }
    }
    fallback
}

/// Finds the `(IShellBrowser, Option<IWebBrowserApp>)` for one specific Windows 11 `ShellTabWindowClass` tab.
/// Never falls back to another tab of the same `CabinetWClass` frame.
fn explorer_entry_for_tab(windows: &IShellWindows, exact_tab: HWND) -> Option<(IShellBrowser, Option<IWebBrowserApp>)> {
    let count = unsafe { windows.Count() }.ok()?;
    for i in 0..count {
        let Ok(disp) = (unsafe { windows.Item(&VARIANT::from(i)) }) else { continue };
        let Some(b) = browser_of(&disp) else { continue };
        let Ok(bh) = (unsafe { b.GetWindow() }) else { continue };
        if bh == exact_tab {
            return Some((b, disp.cast::<IWebBrowserApp>().ok()));
        }
    }
    None
}

fn explorer_browser(windows: &IShellWindows, hwnd: HWND) -> Option<IShellBrowser> {
    explorer_entry_for_window(windows, hwnd, None).and_then(|(b, _)| b)
}

/// Closes every `IWebBrowserApp` registered under a top-level Explorer `CabinetWClass` window via COM `Quit()`.
/// Returns the number of shell browser entries that accepted `Quit()`. COM must be started on the calling thread.
pub fn close_explorer_window(cabinet_hwnd: isize) -> usize {
    let Ok(windows): Result<IShellWindows, _> = (unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }) else {
        return 0;
    };
    let Ok(count) = (unsafe { windows.Count() }) else {
        return 0;
    };
    let cab = HWND(cabinet_hwnd as *mut _);
    let mut to_quit = Vec::new();
    for i in 0..count {
        let Ok(disp) = (unsafe { windows.Item(&VARIANT::from(i)) }) else { continue };
        let Ok(wb) = disp.cast::<IWebBrowserApp>() else { continue };
        let wb_matches = unsafe { wb.HWND() }.ok().is_some_and(|h| h.0 == cabinet_hwnd);
        let browser_matches = browser_of(&disp)
            .and_then(|b| unsafe { b.GetWindow() }.ok())
            .is_some_and(|bh| bh == cab || unsafe { GetAncestor(bh, GA_ROOT) } == cab);
        if wb_matches || browser_matches {
            to_quit.push(wb);
        }
    }
    let mut closed = 0usize;
    for wb in to_quit {
        if unsafe { wb.Quit() }.is_ok() {
            closed += 1;
        }
    }
    closed
}

/// Closes a single Windows 11 Explorer tab (`ShellTabWindowClass`) via `IWebBrowserApp::Quit()`,
/// leaving other tabs in the same `CabinetWClass` window open. COM must be started on the calling thread.
pub fn close_explorer_tab(tab_hwnd: isize) -> bool {
    let Ok(windows): Result<IShellWindows, _> = (unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }) else {
        return false;
    };
    let Some((_, Some(wb))) = explorer_entry_for_tab(&windows, HWND(tab_hwnd as *mut _)) else {
        return false;
    };
    unsafe { wb.Quit() }.is_ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Parses an Explorer `IWebBrowserApp::LocationURL` (`file:///C:/...` or `file://server/share/...`) into a local/UNC path.
pub(crate) fn parse_file_url(url: &str) -> Option<PathBuf> {
    let trimmed = url.trim();
    if !trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("file://")) {
        return None;
    }
    let rest = &trimmed[7..];
    if rest.is_empty() {
        return None;
    }
    if rest.starts_with("///") {
        // file://///server/share/... (5 slashes)
        let stripped = rest.trim_start_matches('/');
        if stripped.is_empty() {
            return None;
        }
        let decoded = percent_decode_utf8(stripped)?.replace('/', "\\");
        return Some(PathBuf::from(format!(r"\\{decoded}")));
    }
    if let Some(local) = rest.strip_prefix('/') {
        let mut decoded = percent_decode_utf8(local)?.replace('/', "\\");
        let b = decoded.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            if decoded.len() == 2 {
                decoded.push('\\');
            }
            return Some(PathBuf::from(decoded));
        }
        if decoded.starts_with(r"\\") && decoded.len() > 2 {
            return Some(PathBuf::from(decoded));
        }
        return None;
    }
    if let Some(after_localhost) = rest.get(..10).filter(|p| p.eq_ignore_ascii_case("localhost/")).map(|_| &rest[10..]) {
        let mut decoded = percent_decode_utf8(after_localhost)?.replace('/', "\\");
        let b = decoded.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            if decoded.len() == 2 {
                decoded.push('\\');
            }
            return Some(PathBuf::from(decoded));
        }
        return None;
    }
    // file://server/share/...
    let decoded = percent_decode_utf8(rest)?.replace('/', "\\");
    if decoded.is_empty() {
        return None;
    }
    Some(PathBuf::from(format!(r"\\{decoded}")))
}

fn location_url_path(wb: Option<&IWebBrowserApp>) -> Option<PathBuf> {
    let wb = wb?;
    let url = unsafe { wb.LocationURL() }.ok()?;
    parse_file_url(&url.to_string())
}

fn pidl_name(pidl: *const windows::Win32::UI::Shell::Common::ITEMIDLIST, sigdn: SIGDN) -> Option<String> {
    let name = unsafe { SHGetNameFromIDList(pidl, sigdn) }.ok()?;
    let s = unsafe { name.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(name.0 as *const _)) };
    s.filter(|s| !s.is_empty())
}

fn probe_entry(browser: &IShellBrowser, wb: Option<&IWebBrowserApp>) -> crate::explorer_catch::ExplorerProbe {
    let Ok(view) = (unsafe { browser.QueryActiveShellView() }) else {
        if let Some(folder) = location_url_path(wb) {
            return crate::explorer_catch::ExplorerProbe::FileSystem(crate::explorer_catch::Caught { folder, selected: None });
        }
        return crate::explorer_catch::ExplorerProbe::Pending;
    };
    let Ok(fv): Result<IFolderView, _> = view.cast() else {
        if let Some(folder) = location_url_path(wb) {
            return crate::explorer_catch::ExplorerProbe::FileSystem(crate::explorer_catch::Caught {
                folder,
                selected: first_selected(&view),
            });
        }
        return crate::explorer_catch::ExplorerProbe::NonFileSystem(None);
    };
    let Ok(pf): Result<IPersistFolder2, _> = (unsafe { fv.GetFolder() }) else {
        if let Some(folder) = location_url_path(wb) {
            return crate::explorer_catch::ExplorerProbe::FileSystem(crate::explorer_catch::Caught {
                folder,
                selected: first_selected(&view),
            });
        }
        return crate::explorer_catch::ExplorerProbe::Pending;
    };
    let Ok(pidl) = (unsafe { pf.GetCurFolder() }) else {
        if let Some(folder) = location_url_path(wb) {
            return crate::explorer_catch::ExplorerProbe::FileSystem(crate::explorer_catch::Caught {
                folder,
                selected: first_selected(&view),
            });
        }
        return crate::explorer_catch::ExplorerProbe::Pending;
    };
    let fs_path = pidl_name(pidl, SIGDN_FILESYSPATH);
    let parsing = if fs_path.is_none() { pidl_name(pidl, SIGDN_DESKTOPABSOLUTEPARSING) } else { None };
    unsafe { CoTaskMemFree(Some(pidl as *const _)) };
    if let Some(folder) = fs_path {
        return crate::explorer_catch::ExplorerProbe::FileSystem(crate::explorer_catch::Caught {
            folder: PathBuf::from(folder),
            selected: first_selected(&view),
        });
    }
    if let Some(folder) = location_url_path(wb) {
        return crate::explorer_catch::ExplorerProbe::FileSystem(crate::explorer_catch::Caught {
            folder,
            selected: first_selected(&view),
        });
    }
    crate::explorer_catch::ExplorerProbe::NonFileSystem(parsing)
}

fn desktop_browser(windows: &IShellWindows) -> Option<IShellBrowser> {
    let loc = VARIANT::from(CSIDL_DESKTOP as i32);
    let empty = VARIANT::default();
    let mut h = 0i32;
    let disp = unsafe { windows.FindWindowSW(&loc, &empty, SWC_DESKTOP, &mut h, SWFO_NEEDDISPATCH) }.ok()?;
    browser_of(&disp)
}

/// Explorer penceresinde ya da masaüstünde seçili ilk öğenin yolu. Çağıran iş parçacığı COM başlatmış olmalı.
pub fn selected_path(kind: TargetKind, hwnd: isize) -> Option<PathBuf> {
    let windows: IShellWindows = unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }.ok()?;
    let browser = match kind {
        TargetKind::Explorer => explorer_browser(&windows, HWND(hwnd as *mut _))?,
        TargetKind::Desktop => desktop_browser(&windows)?,
        _ => return None,
    };
    let view = unsafe { browser.QueryActiveShellView() }.ok()?;
    first_selected(&view)
}

/// Probes an Explorer window's current view (optionally preferring a known child `ShellTabWindowClass`)
/// without conflating "still initializing" with "non-filesystem shell page". COM must be started on the calling thread.
pub fn explorer_probe_window(hwnd: isize, preferred_tab: Option<isize>) -> crate::explorer_catch::ExplorerProbe {
    let Ok(windows): Result<IShellWindows, _> = (unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }) else {
        return crate::explorer_catch::ExplorerProbe::Pending;
    };
    let Some((browser, wb)) = explorer_entry_for_window(&windows, HWND(hwnd as *mut _), preferred_tab.map(|t| HWND(t as *mut _))) else {
        return crate::explorer_catch::ExplorerProbe::Pending;
    };
    match browser {
        Some(browser) => probe_entry(&browser, wb.as_ref()),
        None => match location_url_path(wb.as_ref()) {
            Some(folder) => crate::explorer_catch::ExplorerProbe::FileSystem(crate::explorer_catch::Caught { folder, selected: None }),
            None => crate::explorer_catch::ExplorerProbe::Pending,
        },
    }
}

/// Probes one exact Windows 11 `ShellTabWindowClass` tab inside an existing Explorer window.
/// Never falls back to sibling tabs. COM must be started on the calling thread.
pub fn explorer_probe_tab(tab_hwnd: isize) -> crate::explorer_catch::ExplorerProbe {
    let Ok(windows): Result<IShellWindows, _> = (unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }) else {
        return crate::explorer_catch::ExplorerProbe::Pending;
    };
    let Some((browser, wb)) = explorer_entry_for_tab(&windows, HWND(tab_hwnd as *mut _)) else {
        return crate::explorer_catch::ExplorerProbe::Pending;
    };
    probe_entry(&browser, wb.as_ref())
}

/// What an Explorer window shows, as far as can be told now.
pub enum ExplorerPlace {
    /// Its view is not there yet (or the shell could not be asked): ask again a little later.
    NotReady,
    /// A place that is no file-system folder (This PC, Control Panel, a library's root): not for rustyfiles.
    Elsewhere,
    /// Windows Explorer's Home / Quick Access page.
    Home,
    /// A file-system folder, and the item selected in it.
    Folder(crate::explorer_catch::Caught),
}

/// Probes an Explorer window's current view without conflating "still initializing" with "non-filesystem shell page"
/// (This PC, Control Panel, Recycle Bin, Network). COM must be started on the calling thread.
pub fn explorer_probe(hwnd: isize) -> crate::explorer_catch::ExplorerProbe {
    explorer_probe_window(hwnd, None)
}

/// The folder an Explorer window shows (a file-system folder only) and the item selected in it (issue 37). COM must be started
/// on the calling thread.
pub fn explorer_place(hwnd: isize) -> Option<crate::explorer_catch::Caught> {
    match explorer_place_now(hwnd) {
        ExplorerPlace::Folder(c) => Some(c),
        _ => None,
    }
}

/// [`explorer_place`], telling "not ready" from "no folder of ours" (issue 781: a window hidden while it is read is shown again at
/// once when it is the latter, not after the whole wait).
pub fn explorer_place_now(hwnd: isize) -> ExplorerPlace {
    use crate::explorer_catch::ExplorerProbe;
    match explorer_probe(hwnd) {
        ExplorerProbe::Pending => ExplorerPlace::NotReady,
        ExplorerProbe::FileSystem(c) => ExplorerPlace::Folder(c),
        ExplorerProbe::NonFileSystem(Some(s)) if is_explorer_home_parsing(&s) => ExplorerPlace::Home,
        ExplorerProbe::NonFileSystem(_) => ExplorerPlace::Elsewhere,
    }
}

pub(crate) fn is_explorer_home_parsing(s: &str) -> bool {
    let s = s.trim().trim_end_matches('\\');
    s.eq_ignore_ascii_case("::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}")
        || s.eq_ignore_ascii_case("::{679f85cb-0220-4080-b29b-5540cc05aab6}")
}

/// The folder a new item goes to while the window `hwnd` is the one in front: the user's desktop, or what an Explorer window shows. None
/// for a place that is no folder on a disk (This PC, the inside of a zip). Asks the shell: run off the UI thread.
pub fn folder_of(kind: TargetKind, hwnd: isize) -> Option<PathBuf> {
    match kind {
        TargetKind::Desktop => crate::desktop::items::user_desktop_dir(),
        TargetKind::Explorer => {
            crate::shell::ensure_com();
            explorer_place(hwnd).map(|c| c.folder)
        }
        _ => None,
    }
    .filter(|f| f.is_dir())
}

/// File-system folders currently open in Windows File Explorer windows / tabs (deduplicated).
/// Blocking COM call: run off the UI thread.
pub fn open_explorer_folders() -> Vec<PathBuf> {
    use windows::Win32::UI::Shell::{IFolderView, IPersistFolder2, SHGetNameFromIDList};
    crate::shell::ensure_com();
    let Ok(windows) = (unsafe { CoCreateInstance::<_, IShellWindows>(&ShellWindows, None, CLSCTX_ALL) }) else {
        return Vec::new();
    };
    let Ok(count) = (unsafe { windows.Count() }) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for i in 0..count {
        let Ok(disp) = (unsafe { windows.Item(&VARIANT::from(i)) }) else { continue };
        let Some(browser) = browser_of(&disp) else { continue };
        let Ok(view) = (unsafe { browser.QueryActiveShellView() }) else { continue };
        let Ok(fv) = view.cast::<IFolderView>() else { continue };
        let Ok(pf) = (unsafe { fv.GetFolder::<IPersistFolder2>() }) else { continue };
        let Ok(pidl) = (unsafe { pf.GetCurFolder() }) else { continue };
        let name = unsafe { SHGetNameFromIDList(pidl, SIGDN_FILESYSPATH) };
        unsafe { CoTaskMemFree(Some(pidl as *const _)) };
        let Ok(name) = name else { continue };
        let folder = unsafe { name.to_string() }.ok();
        unsafe { CoTaskMemFree(Some(name.0 as *const _)) };
        let Some(f) = folder.filter(|s| !s.is_empty()) else { continue };
        let p = PathBuf::from(f);
        if !out.iter().any(|o| o.as_os_str().eq_ignore_ascii_case(p.as_os_str())) {
            out.push(p);
        }
    }
    out
}

/// The first selected item of a shell view, as a path.
fn first_selected(view: &windows::Win32::UI::Shell::IShellView) -> Option<PathBuf> {
    let data: IDataObject = unsafe { view.GetItemObject(SVGIO_SELECTION) }.ok()?;
    let items: IShellItemArray = unsafe { SHCreateShellItemArrayFromDataObject(&data) }.ok()?;
    if unsafe { items.GetCount() }.ok()? == 0 {
        return None;
    }
    let item = unsafe { items.GetItemAt(0) }.ok()?;
    for sigdn in [SIGDN_FILESYSPATH, SIGDN_DESKTOPABSOLUTEPARSING] {
        if let Ok(p) = unsafe { item.GetDisplayName(sigdn) } {
            let s = unsafe { p.to_string() }.ok();
            unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
            if let Some(s) = s.filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_windows() {
        assert_eq!(classify("CabinetWClass", "Belgeler", false, false), TargetKind::Explorer);
        assert_eq!(classify("Progman", "", true, false), TargetKind::Desktop);
        assert_eq!(classify("WorkerW", "", true, false), TargetKind::Desktop);
        assert_eq!(classify("WorkerW", "", false, false), TargetKind::None);
        assert_eq!(classify("#32770", "Farklı Kaydet", false, true), TargetKind::Dialog);
        assert_eq!(classify("dopus.lister", "", false, false), TargetKind::DirectoryOpus);
        assert_eq!(classify("EVERYTHING", "", false, false), TargetKind::Everything);
        assert_eq!(classify("Notepad", "", false, false), TargetKind::None);
    }

    #[test]
    fn parses_explorer_file_urls() {
        assert_eq!(parse_file_url("file:///C:/Users/Alice/Downloads"), Some(PathBuf::from(r"C:\Users\Alice\Downloads")));
        assert_eq!(
            parse_file_url("file:///D:/WeChat%20Files/%E6%96%87%E4%BB%B6/a%23b"),
            Some(PathBuf::from(r"D:\WeChat Files\文件\a#b"))
        );
        assert_eq!(parse_file_url("file:///D:"), Some(PathBuf::from(r"D:\")));
        assert_eq!(parse_file_url("file://nas/share/sub%20dir"), Some(PathBuf::from(r"\\nas\share\sub dir")));
        assert_eq!(parse_file_url("file://///nas/share/sub"), Some(PathBuf::from(r"\\nas\share\sub")));
        assert_eq!(parse_file_url("file://localhost/C:/Temp"), Some(PathBuf::from(r"C:\Temp")));
        assert_eq!(parse_file_url(""), None);
        assert_eq!(parse_file_url("http://example.com"), None);
    }

    /// Geçici bir klasörde Explorer açar, bir dosyayı seçtirir ve seçimi okur; pencereyi kapatır.
    #[test]
    #[ignore = "opens an Explorer window on a scratch folder"]
    fn reads_explorer_selection() {
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        crate::shell::ensure_com();
        let dir = std::env::temp_dir().join(format!("rf-look-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        std::process::Command::new("explorer.exe").arg(format!("/select,{}", file.display())).spawn().unwrap();
        let start = std::time::Instant::now();
        let mut got = None;
        while start.elapsed().as_secs() < 15 && got.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let (kind, h) = foreground_target();
            if kind == TargetKind::Explorer && selected_path(kind, h).as_deref() == Some(file.as_path()) {
                got = Some(h);
            }
        }
        let h = got.expect("Explorer selection not read");
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_CLOSE, Default::default(), Default::default());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
