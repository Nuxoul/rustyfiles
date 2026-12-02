//! Shell actions (open, properties). Each call initializes COM on the calling thread,
//! so run them on a worker thread — shell extensions can block for seconds.

use std::path::Path;

use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_INVOKEIDLIST, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::wide::wide;

/// Initializes an STA on the current thread (idempotent; errors ignored when already initialized).
pub fn ensure_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    }
}

thread_local! {
    static UI_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the calling thread as the interface's (the GPUI thread of the app, DirectLook, the dock), first thing when the app runs.
pub fn mark_ui_thread() {
    UI_THREAD.with(|c| c.set(true));
}

/// Runs `f` on a thread of its own when called on the interface's thread, and waits for it; elsewhere runs it here.
///
/// WHY (a crash log on issue 674, 1.0.5: "RefCell already borrowed", the stack through `ShellExecuteExW`, `CFSFolder`,
/// `CallWindowProcW`): `ShellExecuteEx` can pump the calling thread's messages while it works. On the interface's thread that
/// delivered our own windows' messages while the app was busy handling the click that asked for the launch, and the second borrow
/// of the app panicked. A thread of its own has no windows to pump for; the interface's thread only waits, without pumping.
fn off_ui<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    if !UI_THREAD.with(|c| c.get()) {
        return f();
    }
    std::thread::scope(|s| s.spawn(f).join()).unwrap_or_else(|e| std::panic::resume_unwind(e))
}

fn exec(path: &Path, verb: Option<&str>, args: Option<&str>) -> anyhow::Result<()> {
    off_ui(|| exec_here(path, verb, args))
}

fn exec_here(path: &Path, verb: Option<&str>, args: Option<&str>) -> anyhow::Result<()> {
    ensure_com();
    let file = wide(path);
    let verb_w = verb.map(wide);
    let args_w = args.map(wide);
    let dir = path.parent().map(wide);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: args_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        lpDirectory: dir.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info)? };
    Ok(())
}

/// Starts a program (an `.exe`, a script, a shortcut) with a command line of its own and a working directory: what "Open with" does
/// for a program the user named. No error box of the shell's: the caller says what went wrong.
pub fn run_program(program: &Path, args: &str, dir: Option<&Path>) -> anyhow::Result<()> {
    off_ui(|| run_program_here(program, args, dir))
}

fn run_program_here(program: &Path, args: &str, dir: Option<&Path>) -> anyhow::Result<()> {
    ensure_com();
    let (file, args_w, dir_w) = (wide(program), wide(args), dir.map(wide));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args_w.as_ptr()),
        lpDirectory: dir_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info)? };
    Ok(())
}

/// Tells Windows that the user opened this file: it goes to Windows' recent items (Home, Start, the jump lists), as a file opened
/// from Explorer does. Windows keeps that list for what Explorer and the file dialogs open; a file opened by another program is in it
/// only when that program says so (issue 341). Nothing happens when the user switched the recent items off.
pub fn note_recent(path: &Path) {
    use windows::Win32::UI::Shell::{SHARD_PATHW, SHAddToRecentDocs};
    // An address (`ftp://user:password@host/...`) is never written to Windows' recent items: it can carry a password, and Windows
    // keeps the list in plain text (a private security report: a closed FTP tab's folder went there).
    if !records_recent(path) {
        return;
    }
    let file = wide(path);
    unsafe { SHAddToRecentDocs(SHARD_PATHW.0 as u32, Some(file.as_ptr().cast())) };
}

/// Whether `path` may go to Windows' recent items: a path on a disk or a share, not an address (anything with `://`).
pub fn records_recent(path: &Path) -> bool {
    !path.to_string_lossy().contains("://")
}

/// Opens a file with its default handler (same as double-click in Explorer).
pub fn open(path: &Path) -> anyhow::Result<()> {
    exec(path, None, None)
}

/// Shows the shell's "Open with" chooser for `path`, and opens the file with the app picked there (with "Always" the app becomes the
/// type's default). Modal: run it on the STA shell thread.
///
/// Through `SHOpenWithDialog`, not the `openas` verb: types such as `.cmd`, `.bat` and `.exe` have no `openas` verb, and asking for
/// it failed without a word (issue 207: "When I do a right click on a .cmd file and select open with, nothing appear"). The verb is
/// still tried when the chooser cannot be shown at all. Cancelling the chooser is not an error.
pub fn open_with(path: &Path) -> anyhow::Result<()> {
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::UI::Shell::{OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO, SHOpenWithDialog};
    ensure_com();
    let file = wide(path);
    let info = OPENASINFO { pcszFile: PCWSTR(file.as_ptr()), pcszClass: PCWSTR::null(), oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC };
    // SAFETY: info and the path buffer outlive the modal call
    match unsafe { SHOpenWithDialog(None, &info) } {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Ok(()),
        Err(e) => {
            log::warn!("open with: the chooser could not be shown ({e}); trying the openas verb");
            exec(path, Some("openas"), None)
        }
    }
}

/// Shows the Windows properties dialog for the item.
pub fn properties(path: &Path) -> anyhow::Result<()> {
    exec(path, Some("properties"), None)
}

/// Settings > Developer tools > "Terminal": the program "Open in Terminal" starts (issue 224). Empty: Windows Terminal, else PowerShell.
static TERMINAL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Sets the terminal [`open_terminal`] starts: a program's path or name (`cmd.exe`, `pwsh.exe`, `C:\Tools\Cmder\Cmder.exe`), or empty
/// for the automatic one.
pub fn set_terminal(program: &str) {
    *TERMINAL.lock().unwrap_or_else(|e| e.into_inner()) = program.trim().trim_matches('"').to_string();
}

/// The arguments that make a terminal `program` (its file name, lower case) start in `dir`, for the ones that do not take the folder
/// they are started in (Cmder and ConEmu keep their own start folder). Others are only started in `dir`.
fn terminal_dir_args(program: &str, dir: &str) -> Vec<String> {
    match program {
        "cmder.exe" => vec!["/START".into(), dir.into()],
        "conemu.exe" | "conemu64.exe" => vec!["-Dir".into(), dir.into()],
        "wt.exe" | "windowsterminal.exe" => vec!["-d".into(), wt_escaped(dir)],
        "wezterm.exe" | "wezterm-gui.exe" => vec!["start".into(), "--cwd".into(), dir.into()],
        "alacritty.exe" => vec!["--working-directory".into(), dir.into()],
        "pwsh.exe" | "powershell.exe" => vec!["-NoExit".into()],
        _ => Vec::new(),
    }
}

/// Opens a terminal in `dir`: the one chosen in Settings, else Windows Terminal if present and responsive,
/// else PowerShell 7 (`pwsh.exe`), else Windows PowerShell (`powershell.exe`).
pub fn open_terminal(dir: &Path) -> anyhow::Result<()> {
    off_ui(|| open_terminal_here(dir))
}

fn open_terminal_here(dir: &Path) -> anyhow::Result<()> {
    let chosen = TERMINAL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !chosen.is_empty() {
        let name = Path::new(&chosen).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let name = if name.ends_with(".exe") || name.contains('.') { name } else { format!("{name}.exe") };
        let args = terminal_dir_args(&name, &dir.to_string_lossy());
        match std::process::Command::new(&chosen).args(&args).current_dir(dir).spawn() {
            Ok(_) => return Ok(()),
            Err(e) => {
                // Retry via ShellExecuteExW (handles .lnk, App Execution Aliases, and shell-registered terminals).
                let joined = join_win_args(&args);
                if run_program(Path::new(&chosen), &joined, Some(dir)).is_ok() {
                    return Ok(());
                }
                // (a terminal that is gone: the automatic one rather than nothing)
                log::warn!("terminal {chosen}: {e}");
            }
        }
    }
    if let Some(wt) = windows_terminal()
        && try_open_windows_terminal(&wt, dir)
    {
        return Ok(());
    }
    open_fallback_shell(dir)
}

/// Quotes arguments for `ShellExecuteExW` (`lpParameters`).
fn join_win_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if !a.is_empty() && !a.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
                a.clone()
            } else {
                let mut out = String::from("\"");
                let mut slashes = 0usize;
                for ch in a.chars() {
                    match ch {
                        '\\' => slashes += 1,
                        '"' => {
                            for _ in 0..(slashes * 2 + 1) {
                                out.push('\\');
                            }
                            out.push('"');
                            slashes = 0;
                        }
                        _ => {
                            for _ in 0..slashes {
                                out.push('\\');
                            }
                            out.push(ch);
                            slashes = 0;
                        }
                    }
                }
                for _ in 0..(slashes * 2) {
                    out.push('\\');
                }
                out.push('"');
                out
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Launches Windows Terminal via `ShellExecuteExW` and verifies it actually opens or hands off a window.
///
/// Windows Terminal can deadlock silently at ~8 MB RAM / 0% CPU with no window when a non-elevated `wt.exe`
/// collides with an elevated `WindowsTerminal.exe` Monarch or built-in Administrator UAC token filtering.
/// When a newly spawned `WindowsTerminal.exe` stays headless and frozen, we clean up that stuck child and
/// return `false` so [`open_terminal`] falls back to PowerShell immediately instead of doing nothing.
fn try_open_windows_terminal(wt: &Path, dir: &Path) -> bool {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    let before: HashSet<u32> = windows_terminal_pids().into_iter().collect();
    if let Err(e) = run_program(wt, &terminal_args(dir), Some(dir)) {
        log::warn!("terminal wt.exe: {e:#}");
        return false;
    }

    let start = Instant::now();
    let mut tracked: Vec<(u32, Option<u64>, Instant)> = Vec::new();
    let mut saw_new_pid = false;

    loop {
        std::thread::sleep(Duration::from_millis(100));
        let now_pids: HashSet<u32> = windows_terminal_pids().into_iter().collect();

        for &pid in &now_pids {
            if !before.contains(&pid) && !tracked.iter().any(|(p, _, _)| *p == pid) {
                saw_new_pid = true;
                tracked.push((pid, process_cpu_100ns(pid), Instant::now()));
            }
        }

        // Any newly spawned WT process that created a visible window succeeded.
        if tracked.iter().any(|(pid, _, _)| now_pids.contains(pid) && pid_has_visible_window(*pid)) {
            return true;
        }

        // If a newly spawned WT process exited cleanly, it handed off the tab to an existing WT window.
        if saw_new_pid && tracked.iter().all(|(pid, _, _)| !now_pids.contains(pid)) {
            return true;
        }

        let elapsed = start.elapsed();

        // Detect a stalled headless WT process: still alive, 0 visible windows, and < 10 ms CPU progress over >= 600 ms.
        if elapsed >= Duration::from_millis(900) && !tracked.is_empty() {
            let mut all_stalled = true;
            for (pid, baseline_cpu, seen_at) in &mut tracked {
                if !now_pids.contains(pid) {
                    continue;
                }
                if seen_at.elapsed() < Duration::from_millis(600) {
                    all_stalled = false;
                    continue;
                }
                let cur_cpu = process_cpu_100ns(*pid);
                let delta = match (*baseline_cpu, cur_cpu) {
                    (Some(a), Some(b)) => b.saturating_sub(a),
                    _ => 0,
                };
                // 10 ms in 100-ns units = 100_000; an actively initializing WT uses tens of ms of CPU.
                if delta >= 100_000 {
                    *baseline_cpu = cur_cpu;
                    *seen_at = Instant::now();
                    all_stalled = false;
                }
            }
            if all_stalled {
                for (pid, _, _) in &tracked {
                    if now_pids.contains(pid) && !pid_has_visible_window(*pid) {
                        log::warn!(
                            "Windows Terminal (pid {pid}) stalled with no window after {:?}; terminating zombie and falling back to PowerShell",
                            elapsed
                        );
                        terminate_pid(*pid);
                    }
                }
                return false;
            }
        }

        // If no new WT process ever showed up after 700 ms: either WT delivered directly to an existing visible WT window,
        // or the alias failed to start. Check if any pre-existing WT has a visible window.
        if !saw_new_pid && elapsed >= Duration::from_millis(700) {
            return before.iter().any(|pid| pid_has_visible_window(*pid));
        }

        // Hard cap for very slow cold starts.
        if elapsed >= Duration::from_millis(2500) {
            for (pid, _, _) in &tracked {
                if now_pids.contains(pid) && !pid_has_visible_window(*pid) {
                    log::warn!("Windows Terminal (pid {pid}) did not open a window within 2.5s; falling back to PowerShell");
                    terminate_pid(*pid);
                }
            }
            return false;
        }
    }
}

fn open_fallback_shell(dir: &Path) -> anyhow::Result<()> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::with_capacity(3);
    if let Some(pwsh) = powershell_core() {
        candidates.push(pwsh);
    }
    candidates.push(powershell());
    candidates.push(cmd_exe());

    let mut last_err = None;
    for prog in candidates {
        if run_program(&prog, "", Some(dir)).is_ok() {
            return Ok(());
        }
        match std::process::Command::new(&prog).current_dir(dir).spawn() {
            Ok(_) => return Ok(()),
            Err(e) => {
                log::warn!("terminal fallback {}: {e}", prog.display());
                last_err = Some(e.into());
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no terminal executable available")))
}

/// PowerShell 7 (`pwsh.exe`) by full path if installed.
fn powershell_core() -> Option<std::path::PathBuf> {
    let mut probes = Vec::new();
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        let base = std::path::PathBuf::from(pf).join("PowerShell");
        probes.push(base.join(r"7\pwsh.exe"));
        probes.push(base.join(r"7-preview\pwsh.exe"));
    }
    if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
        probes.push(std::path::PathBuf::from(pf86).join(r"PowerShell\7\pwsh.exe"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        probes.push(std::path::PathBuf::from(local).join(r"Microsoft\WindowsApps\pwsh.exe"));
    }
    for p in probes {
        if std::fs::symlink_metadata(&p).is_ok() {
            return Some(p);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("pwsh.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn cmd_exe() -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    root.join(r"System32\cmd.exe")
}

fn windows_terminal_pids() -> Vec<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };

    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut out = Vec::new();
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case("WindowsTerminal.exe") {
                out.push(entry.th32ProcessID);
            }
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    out
}

fn pid_has_visible_window(target_pid: u32) -> bool {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible};
    use windows_core::BOOL;

    struct State {
        target: u32,
        found: bool,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = unsafe { &mut *(lparam.0 as *mut State) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == state.target && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            state.found = true;
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut state = State { target: target_pid, found: false };
    let _ = unsafe { EnumWindows(Some(cb), LPARAM(&mut state as *mut State as isize)) };
    state.found
}

fn process_cpu_100ns(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let (mut created, mut exited, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    let ok = unsafe { GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) }.is_ok();
    unsafe {
        let _ = CloseHandle(h);
    }
    if !ok {
        return None;
    }
    let k = ((kernel.dwHighDateTime as u64) << 32) | (kernel.dwLowDateTime as u64);
    let u = ((user.dwHighDateTime as u64) << 32) | (user.dwLowDateTime as u64);
    Some(k.saturating_add(u))
}

fn terminate_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    if let Ok(h) = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) } {
        unsafe {
            let _ = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
        }
    }
}

/// Windows Terminal by its full path (the app alias Windows puts in the user's WindowsApps folder), `None` when it is not installed.
///
/// The programs are named by their full paths: a bare name is looked for in more places than Windows' own (issue 422).
fn windows_terminal() -> Option<std::path::PathBuf> {
    let p = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join(r"Microsoft\WindowsApps\wt.exe");
    // (the alias is a reparse point of its own kind: looked at itself, not followed)
    std::fs::symlink_metadata(&p).is_ok().then_some(p)
}

/// Windows PowerShell by its full path in the Windows folder (see [`windows_terminal`] for why).
fn powershell() -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// A folder for Windows Terminal's `-d`: Windows Terminal reads `;` as a separator of its own, even inside an argument; `\;` is its
/// escape for a plain semicolon (issue 422).
fn wt_escaped(dir: &str) -> String {
    dir.replace(';', r"\;")
}

/// A text inside a PowerShell single-quoted string: PowerShell takes the typographic single quotes (‘ ’ ‚ ‛) for quote marks as well
/// as `'`, so each of them is doubled, as PowerShell escapes any of them (issue 422).
fn ps_single_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out
}

/// Opens an elevated terminal in `dir` (Windows asks for permission: UAC). Windows Terminal if
/// present, else PowerShell. Declining the permission prompt is not an error.
pub fn open_terminal_admin(dir: &Path) -> anyhow::Result<()> {
    off_ui(|| open_terminal_admin_here(dir))
}

fn open_terminal_admin_here(dir: &Path) -> anyhow::Result<()> {
    let run = |file: &str, args: &str| -> windows::core::Result<()> {
        ensure_com();
        let (file, args, verb, cwd) = (wide(file), wide(args), wide("runas"), wide(dir));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(args.as_ptr()),
            lpDirectory: PCWSTR(cwd.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }
    };
    // ERROR_CANCELLED: the user said no at the prompt (asking again with PowerShell would nag)
    let declined = |e: &windows::core::Error| e.code().0 as u32 == 0x8007_04C7;
    // (both by their full paths: see `windows_terminal`)
    let first = match windows_terminal() {
        Some(wt) => run(&wt.to_string_lossy(), &terminal_args(dir)),
        None => Err(windows::core::Error::from(windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult())),
    };
    match first {
        Ok(()) => Ok(()),
        Err(e) if declined(&e) => Ok(()),
        Err(_) => match run(&powershell().to_string_lossy(), &powershell_args(dir)) {
            Ok(()) => Ok(()),
            Err(e) if declined(&e) => Ok(()),
            Err(e) => Err(e.into()),
        },
    }
}

/// `-d "C:\some dir"` for Windows Terminal. A trailing backslash would escape the closing
/// quote (`"C:\"`), so it is doubled.
fn terminal_args(dir: &Path) -> String {
    let d = wt_escaped(&dir.to_string_lossy());
    let tail = if d.ends_with('\\') { "\\" } else { "" };
    format!("-d \"{d}{tail}\"")
}

/// An elevated process starts in System32 whatever directory is asked for: PowerShell is told
/// to go to the folder itself (single quotes doubled, as PowerShell escapes them).
fn powershell_args(dir: &Path) -> String {
    format!("-NoExit -Command \"Set-Location -LiteralPath '{}'\"", ps_single_quoted(&dir.to_string_lossy()))
}

/// `shell:Downloads`, `shell:startup`, `shell:sendto`… → file-system path (None for virtual
/// folders like `shell:RecycleBinFolder`). Blocking (shell namespace): off the UI thread.
pub fn resolve_shell_path(s: &str) -> Option<std::path::PathBuf> {
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH};
    ensure_com();
    let w = crate::wide::wide(s.trim());
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(windows::core::PCWSTR(w.as_ptr()), None).ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let out = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        out.map(std::path::PathBuf::from)
    }
}

#[cfg(test)]
mod shell_path_tests {
    #[test]
    fn resolves_known_shell_paths() {
        let p = super::resolve_shell_path("shell:Windows").expect("shell:Windows");
        assert!(p.to_string_lossy().to_lowercase().ends_with("windows"), "{p:?}");
        assert!(super::resolve_shell_path("shell:RecycleBinFolder").is_none());
    }
}

/// No "There is no disk in the drive" / "Insert a disk" system boxes when touching an empty
/// card reader or an ejected disc: such calls just fail (and the app shows "drive not ready").
/// Process-wide; call once at startup.
pub fn suppress_critical_error_dialogs() {
    use windows::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode};
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX);
    }
}

/// Tells the shell (Explorer windows, desktop, file dialogs) that `dir`'s contents changed,
/// the way the shell's own copy engine does when it finishes.
pub fn notify_updated(dir: &std::path::Path) {
    use windows::Win32::UI::Shell::{SHCNE_UPDATEDIR, SHCNF_PATHW, SHChangeNotify};
    let w = crate::wide::wide(dir);
    // SAFETY: a NUL-terminated wide path, read during the call
    unsafe { SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_PATHW, Some(w.as_ptr() as *const _), None) };
}

/// Explorer's "Change..." next to "Opens with": the shell's app chooser for `path`, which on OK makes the
/// chosen app the default for the extension (OAIF_REGISTER_EXT + OAIF_FORCE_REGISTRATION) without opening the
/// file (no OAIF_EXEC). Modal: run it on the STA shell thread.
pub fn open_with_dialog(owner: windows::Win32::Foundation::HWND, path: &Path) -> anyhow::Result<()> {
    use windows::Win32::UI::Shell::{OAIF_ALLOW_REGISTRATION, OAIF_FORCE_REGISTRATION, OAIF_REGISTER_EXT, OPENASINFO, SHOpenWithDialog};
    ensure_com();
    let file = wide(path);
    let info = OPENASINFO { pcszFile: PCWSTR(file.as_ptr()), pcszClass: PCWSTR::null(), oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_REGISTER_EXT | OAIF_FORCE_REGISTRATION };
    // SAFETY: info and the path buffer outlive the modal call
    unsafe { SHOpenWithDialog(Some(owner), &info)? };
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// a private security report: an FTP address (which can hold a password) never goes to Windows' recent items.
    #[test]
    fn addresses_are_not_recorded_as_recent() {
        assert!(super::records_recent(Path::new(r"C:\Users\me\Documents")));
        assert!(super::records_recent(Path::new(r"\\nas\share\folder")));
        assert!(!super::records_recent(Path::new("ftp://user:secret@example.com/pub")));
        assert!(!super::records_recent(Path::new("ftp://example.com/pub")));
    }

    #[test]
    fn elevated_terminal_arguments() {
        assert_eq!(super::terminal_args(Path::new(r"C:\Users\a b")), r#"-d "C:\Users\a b""#);
        // a drive root: the backslash must not escape the closing quote
        assert_eq!(super::terminal_args(Path::new(r"D:\")), r#"-d "D:\\""#);
        assert_eq!(super::powershell_args(Path::new(r"C:\it's")), r#"-NoExit -Command "Set-Location -LiteralPath 'C:\it''s'""#);
    }

    /// Issue 422: a folder's name stays one folder name in the terminal's arguments.
    #[test]
    fn a_folder_name_stays_a_folder_name_in_the_elevated_terminal() {
        // PowerShell's typographic single quotes are doubled like the plain one
        let ps = super::powershell_args(Path::new("C:\\x\u{2019}y\u{2018}"));
        assert_eq!(ps, "-NoExit -Command \"Set-Location -LiteralPath 'C:\\x\u{2019}\u{2019}y\u{2018}\u{2018}'\"");
        for q in ['\u{201A}', '\u{201B}'] {
            assert_eq!(super::ps_single_quoted(&q.to_string()), format!("{q}{q}"));
        }
        // Windows Terminal's separator is escaped
        assert_eq!(super::terminal_args(Path::new(r"C:\a;b")), r#"-d "C:\a\;b""#);
        // and the programs are named by their full paths
        assert!(super::powershell().is_absolute());
        assert!(super::powershell().ends_with(r"WindowsPowerShell\v1.0\powershell.exe"));
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::terminal_dir_args;

    #[test]
    fn terminals_that_keep_their_own_start_folder_are_told_the_folder() {
        assert_eq!(terminal_dir_args("cmder.exe", r"C:\work"), ["/START", r"C:\work"]);
        assert_eq!(terminal_dir_args("conemu64.exe", r"C:\work"), ["-Dir", r"C:\work"]);
        assert_eq!(terminal_dir_args("wt.exe", r"C:\work"), ["-d", r"C:\work"]);
        assert!(terminal_dir_args("cmd.exe", r"C:\work").is_empty());
    }

    #[test]
    fn join_win_args_quotes_spaces_and_trailing_backslashes() {
        use super::join_win_args;
        assert_eq!(join_win_args(&["-d".into(), r"D:\Code\rustyfiles".into()]), r"-d D:\Code\rustyfiles");
        assert_eq!(join_win_args(&["-d".into(), r"C:\Program Files\App\".into()]), r#"-d "C:\Program Files\App\\""#);
        assert_eq!(join_win_args(&[r#"say "hi""#.into()]), r#""say \"hi\"""#);
    }
}

#[cfg(test)]
mod recent_tests {
    /// Live: one shortcut is written to this PC's recent items and taken out again. Windows leaves out files in the temporary
    /// folder, so the file stands beside the test program.
    #[test]
    #[ignore = "writes one entry to this PC's recent items and removes it again"]
    fn a_noted_file_is_one_of_windows_recent_items() {
        let dir = std::env::current_exe().unwrap().parent().unwrap().join("rf-recent-probe");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("rf-recent-probe-341.txt");
        std::fs::write(&file, "probe").unwrap();
        let link = crate::dock::startrecent::recent_dir().unwrap().join("rf-recent-probe-341.txt.lnk");
        let _ = std::fs::remove_file(&link);
        super::note_recent(&file);
        let t = std::time::Instant::now();
        while !link.exists() && t.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let there = link.exists();
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(there, "no shortcut in the recent items after {:?}", t.elapsed());
    }
}
