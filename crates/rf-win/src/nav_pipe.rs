//! External navigation control pipe for automation tools (such as Quick Launch / Auto Quick Switch).
//!
//! Each browser or file-picker process serves a per-PID duplex named pipe:
//! `\\.\pipe\rustyfiles-nav-<PID>`
//!
//! Wire format: single UTF-8 request line ending in `\n`, single UTF-8 reply line ending in `\n`,
//! fields separated by `\t` with `\`, `\t`, `\r`, `\n` escaped identically to `search_pipe`.
//!
//! Commands:
//! - `INSPECT\t<hwnd>` -> `OK\tbrowser\t<path?>` | `OK\tpicker\t<path?>` | `ERR\t<code>`
//! - `GET_ACTIVE_DIR\t<hwnd>` -> `OK\t<path>` | `ERR\t<code>`
//! - `GET_ACTIVE_STATE\t<hwnd>` -> `OK\tstate\t<dir>(\t<selected_path>)*` | `ERR\t<code>`
//! - `NAVIGATE\t<hwnd>\t<path>` -> `OK\t<confirmed_path>` | `ERR\t<code>`
//! - `OPEN_FILE\t<hwnd>\t<file_path>` -> `OK\t<file_path>` | `ERR\t<code>`

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, FlushFileBuffers, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows::core::PCWSTR;

use crate::wide::wide;

const MAX_MESSAGE_BYTES: usize = 16 * 1024;
const MAX_CONCURRENT_CLIENTS: usize = 8;

/// Returns the duplex control pipe path for a given RustyFiles process ID.
pub fn pipe_name_for_pid(pid: u32) -> String {
    format!(r"\\.\pipe\rustyfiles-nav-{pid}")
}

/// Returns the duplex control pipe path for the current process.
pub fn current_pipe_name() -> String {
    pipe_name_for_pid(std::process::id())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKind {
    Browser,
    Picker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Inspect { hwnd: isize },
    GetActiveDir { hwnd: isize },
    GetActiveState { hwnd: isize },
    Navigate { hwnd: isize, path: PathBuf },
    OpenFile { hwnd: isize, path: PathBuf },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Ok(PathBuf),
    WindowInfo { kind: WindowKind, path: Option<PathBuf> },
    ActiveState { dir: PathBuf, selected: Vec<PathBuf> },
    Err(String),
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next()? {
            '\\' => '\\',
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            _ => return None,
        });
    }
    Some(out)
}

pub fn encode_request(req: &Request) -> String {
    match req {
        Request::Inspect { hwnd } => format!("INSPECT\t{hwnd}"),
        Request::GetActiveDir { hwnd } => format!("GET_ACTIVE_DIR\t{hwnd}"),
        Request::GetActiveState { hwnd } => format!("GET_ACTIVE_STATE\t{hwnd}"),
        Request::Navigate { hwnd, path } => {
            format!("NAVIGATE\t{hwnd}\t{}", escape(&path.to_string_lossy()))
        }
        Request::OpenFile { hwnd, path } => {
            format!("OPEN_FILE\t{hwnd}\t{}", escape(&path.to_string_lossy()))
        }
    }
}

pub fn decode_request(line: &str) -> Option<Request> {
    let line = line.trim_end_matches(['\r', '\n']);
    let mut parts = line.split('\t');
    match parts.next()? {
        "INSPECT" => {
            let hwnd = parts.next()?.parse::<isize>().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(Request::Inspect { hwnd })
        }
        "GET_ACTIVE_DIR" => {
            let hwnd = parts.next()?.parse::<isize>().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(Request::GetActiveDir { hwnd })
        }
        "GET_ACTIVE_STATE" => {
            let hwnd = parts.next()?.parse::<isize>().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(Request::GetActiveState { hwnd })
        }
        "NAVIGATE" => {
            let hwnd = parts.next()?.parse::<isize>().ok()?;
            let path = unescape(parts.next()?)?;
            if parts.next().is_some() || path.is_empty() {
                return None;
            }
            Some(Request::Navigate { hwnd, path: PathBuf::from(path) })
        }
        "OPEN_FILE" => {
            let hwnd = parts.next()?.parse::<isize>().ok()?;
            let path = unescape(parts.next()?)?;
            if parts.next().is_some() || path.is_empty() {
                return None;
            }
            Some(Request::OpenFile { hwnd, path: PathBuf::from(path) })
        }
        _ => None,
    }
}

pub fn encode_reply(reply: &Reply) -> String {
    match reply {
        Reply::Ok(path) => format!("OK\t{}", escape(&path.to_string_lossy())),
        Reply::WindowInfo { kind, path } => {
            let kind_str = match kind {
                WindowKind::Browser => "browser",
                WindowKind::Picker => "picker",
            };
            let escaped_path = path.as_deref().map(|p| escape(&p.to_string_lossy())).unwrap_or_default();
            format!("OK\t{kind_str}\t{escaped_path}")
        }
        Reply::ActiveState { dir, selected } => {
            const MAX_STATE_REPLY_BYTES: usize = 12 * 1024;
            let mut out = format!("OK\tstate\t{}", escape(&dir.to_string_lossy()));
            for item in selected {
                let encoded = escape(&item.to_string_lossy());
                if encoded.is_empty() {
                    continue;
                }
                if out.len() + 1 + encoded.len() > MAX_STATE_REPLY_BYTES {
                    break;
                }
                out.push('\t');
                out.push_str(&encoded);
            }
            out
        }
        Reply::Err(code) => format!("ERR\t{}", escape(code)),
    }
}

pub fn decode_reply(line: &str) -> Option<Reply> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (kind, rest) = line.split_once('\t')?;
    match kind {
        "OK" => {
            if let Some((tag, payload)) = rest.split_once('\t') {
                if tag == "state" {
                    let mut fields = payload.split('\t');
                    let dir = unescape(fields.next()?)?;
                    if dir.is_empty() {
                        return None;
                    }
                    let mut selected = Vec::new();
                    for raw in fields {
                        let decoded = unescape(raw)?;
                        if decoded.is_empty() {
                            return None;
                        }
                        selected.push(PathBuf::from(decoded));
                    }
                    return Some(Reply::ActiveState { dir: PathBuf::from(dir), selected });
                }
                if payload.contains('\t') {
                    return None;
                }
                let parsed_kind = match tag {
                    "browser" => WindowKind::Browser,
                    "picker" => WindowKind::Picker,
                    _ => return None,
                };
                let decoded_path = unescape(payload)?;
                let path = if decoded_path.is_empty() { None } else { Some(PathBuf::from(decoded_path)) };
                Some(Reply::WindowInfo { kind: parsed_kind, path })
            } else {
                let decoded = unescape(rest)?;
                if decoded.is_empty() {
                    return None;
                }
                Some(Reply::Ok(PathBuf::from(decoded)))
            }
        }
        "ERR" => {
            if rest.contains('\t') {
                return None;
            }
            let decoded = unescape(rest)?;
            if decoded.is_empty() {
                return None;
            }
            Some(Reply::Err(decoded))
        }
        _ => None,
    }
}

/// Validates whether a target filesystem path is rooted and an existing directory.
pub fn is_existing_rooted_dir(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    !raw.trim().is_empty() && path.is_absolute() && path.is_dir()
}

/// Validates whether a target filesystem path is rooted and an existing file.
pub fn is_existing_rooted_file(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    !raw.trim().is_empty() && path.is_absolute() && path.is_file()
}

struct OwnedPipe(HANDLE);
unsafe impl Send for OwnedPipe {}

impl Drop for OwnedPipe {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct ActiveWorkerGuard(Arc<AtomicUsize>);

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn read_line(pipe: HANDLE) -> Option<String> {
    let mut bytes = Vec::with_capacity(256);
    let mut chunk = [0u8; 4096];
    while bytes.len() < MAX_MESSAGE_BYTES {
        let mut read = 0u32;
        let ok = unsafe { ReadFile(pipe, Some(&mut chunk), Some(&mut read), None) }.is_ok();
        if !ok || read == 0 {
            break;
        }
        let slice = &chunk[..read as usize];
        let remaining = MAX_MESSAGE_BYTES - bytes.len();
        let take = slice.len().min(remaining);
        bytes.extend_from_slice(&slice[..take]);
        if let Some(pos) = bytes.iter().position(|&b| b == b'\n') {
            bytes.truncate(pos + 1);
            return String::from_utf8(bytes).ok();
        }
        if slice.len() > remaining {
            return None;
        }
    }
    if bytes.is_empty() { None } else { String::from_utf8(bytes).ok() }
}

fn write_line(pipe: HANDLE, line: &str) -> bool {
    let mut data = line.as_bytes().to_vec();
    data.push(b'\n');
    let mut offset = 0;
    while offset < data.len() {
        let mut written = 0u32;
        if unsafe { WriteFile(pipe, Some(&data[offset..]), Some(&mut written), None) }.is_err()
            || written == 0
        {
            return false;
        }
        offset += written as usize;
    }
    unsafe {
        let _ = FlushFileBuffers(pipe);
    }
    true
}

fn finish_server_pipe(pipe: OwnedPipe, reply: &Reply) {
    let _ = write_line(pipe.0, &encode_reply(reply));
    unsafe {
        let _ = DisconnectNamedPipe(pipe.0);
    }
}

/// Starts serving external navigation control requests for the current process in the background.
pub fn serve<F>(handler: F)
where
    F: Fn(Request) -> Reply + Send + Sync + 'static,
{
    serve_on_pipe(current_pipe_name(), handler);
}

/// Starts serving external navigation control requests on `pipe_name` in the background.
pub fn serve_on_pipe<F>(pipe_name: String, handler: F)
where
    F: Fn(Request) -> Reply + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    let active = Arc::new(AtomicUsize::new(0));
    let _ = std::thread::Builder::new().name("rf-nav-pipe".into()).spawn(move || {
        let wide_name = wide(&pipe_name);
        loop {
            let raw = unsafe {
                CreateNamedPipeW(
                    PCWSTR(wide_name.as_ptr()),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    65_536,
                    65_536,
                    0,
                    None,
                )
            };
            if raw.is_invalid() {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            let pipe = OwnedPipe(raw);
            let connected = match unsafe { ConnectNamedPipe(pipe.0, None) } {
                Ok(()) => true,
                Err(e) => e.code() == ERROR_PIPE_CONNECTED.to_hresult(),
            };
            if !connected {
                continue;
            }
            if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_CLIENTS {
                active.fetch_sub(1, Ordering::AcqRel);
                finish_server_pipe(pipe, &Reply::Err("busy".into()));
                continue;
            }
            let guard = ActiveWorkerGuard(Arc::clone(&active));
            let handler = Arc::clone(&handler);
            if std::thread::Builder::new()
                .name("rf-nav-client".into())
                .spawn(move || {
                    let _guard = guard;
                    let reply = match read_line(pipe.0).and_then(|line| decode_request(&line)) {
                        Some(req) => handler(req),
                        None => Reply::Err("invalid_request".into()),
                    };
                    finish_server_pipe(pipe, &reply);
                })
                .is_err()
            {
                // Spawn failure drops `guard` and `pipe` cleanly.
            }
        }
    });
}

/// Sends a single request to `pipe_name` and waits for its reply up to `timeout`.
pub fn send_request(pipe_name: &str, req: &Request, timeout: Duration) -> Option<Reply> {
    let wide_name = wide(pipe_name);
    let deadline = Instant::now() + timeout;
    let pipe = loop {
        match unsafe {
            CreateFileW(
                PCWSTR(wide_name.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        } {
            Ok(h) if !h.is_invalid() => break OwnedPipe(h),
            _ => {
                if unsafe { GetLastError() } == ERROR_PIPE_BUSY {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return None;
                    }
                    let wait_ms = remaining.as_millis().min(200).max(1) as u32;
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(wide_name.as_ptr()), wait_ms) };
                    continue;
                }
                return None;
            }
        }
    };
    if !write_line(pipe.0, &encode_request(req)) {
        return None;
    }
    let line = read_line(pipe.0)?;
    decode_reply(&line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_codec_roundtrips_all_commands_and_window_kinds() {
        let inspect = Request::Inspect { hwnd: 0x0012_3456 };
        assert_eq!(decode_request(&format!("{}\n", encode_request(&inspect))), Some(inspect));

        let get = Request::GetActiveDir { hwnd: 0x0012_3456 };
        assert_eq!(decode_request(&format!("{}\n", encode_request(&get))), Some(get));

        let nav = Request::Navigate {
            hwnd: 98765,
            path: PathBuf::from(r"D:\测试目录\sub\with space\tab	name"),
        };
        assert_eq!(decode_request(&format!("{}\r\n", encode_request(&nav))), Some(nav));

        let open_file = Request::OpenFile {
            hwnd: 98765,
            path: PathBuf::from(r"D:\测试目录\文档.txt"),
        };
        assert_eq!(decode_request(&format!("{}\n", encode_request(&open_file))), Some(open_file));

        let ok = Reply::Ok(PathBuf::from(r"\\server\share\项目\dir"));
        assert_eq!(decode_reply(&format!("{}\n", encode_reply(&ok))), Some(ok));

        let browser_home = Reply::WindowInfo { kind: WindowKind::Browser, path: None };
        assert_eq!(decode_reply(&format!("{}\n", encode_reply(&browser_home))), Some(browser_home));

        let picker_dir = Reply::WindowInfo {
            kind: WindowKind::Picker,
            path: Some(PathBuf::from(r"C:\Users\Administrator\Documents\Temp")),
        };
        assert_eq!(decode_reply(&format!("{}\n", encode_reply(&picker_dir))), Some(picker_dir));

        let active_state = Reply::ActiveState {
            dir: PathBuf::from(r"D:\Downloads\测试"),
            selected: vec![PathBuf::from(r"D:\Downloads\测试\a.zip"), PathBuf::from(r"D:\Downloads\测试\b.txt")],
        };
        assert_eq!(decode_reply(&format!("{}\n", encode_reply(&active_state))), Some(active_state));

        let active_state_empty = Reply::ActiveState {
            dir: PathBuf::from(r"D:\Downloads"),
            selected: Vec::new(),
        };
        assert_eq!(decode_reply(&format!("{}\n", encode_reply(&active_state_empty))), Some(active_state_empty));

        let state_req = Request::GetActiveState { hwnd: 42 };
        assert_eq!(decode_request(&format!("{}\n", encode_request(&state_req))), Some(state_req));

        let err = Reply::Err("not_filesystem".into());
        assert_eq!(decode_reply(&format!("{}\n", encode_reply(&err))), Some(err));

        assert_eq!(decode_request("INSPECT\tbad\n"), None);
        assert_eq!(decode_request("GET_ACTIVE_DIR\tnot_a_number\n"), None);
        assert_eq!(decode_request("GET_ACTIVE_STATE\tbad\n"), None);
        assert_eq!(decode_request("NAVIGATE\t123\t\n"), None);
        assert_eq!(decode_request("OPEN_FILE\t123\t\n"), None);
        assert_eq!(decode_request("UNKNOWN\t123\n"), None);
        assert_eq!(decode_reply("OK\t\n"), None);
        assert_eq!(decode_reply("OK\tstate\t\n"), None);
        assert_eq!(decode_reply("OK\tother\tC:\\\n"), None);
        assert_eq!(decode_reply("BAD\tfoo\n"), None);
    }

    #[test]
    fn real_named_pipe_roundtrips_inspect_navigate_open_file_and_error() {
        let unique = format!(
            r"\\.\pipe\rustyfiles-nav-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        serve_on_pipe(unique.clone(), |req| match req {
            Request::Inspect { hwnd: 42 } => Reply::WindowInfo {
                kind: WindowKind::Browser,
                path: Some(PathBuf::from(r"C:\项目\Demo")),
            },
            Request::Inspect { hwnd: 43 } => Reply::WindowInfo {
                kind: WindowKind::Picker,
                path: Some(PathBuf::from(r"D:\Work")),
            },
            Request::GetActiveDir { hwnd: 42 } => Reply::Ok(PathBuf::from(r"C:\项目\Demo")),
            Request::GetActiveState { hwnd: 42 } => Reply::ActiveState {
                dir: PathBuf::from(r"C:\项目\Demo"),
                selected: vec![PathBuf::from(r"C:\项目\Demo\report.pdf")],
            },
            Request::Navigate { hwnd: 42 | 43, path } => Reply::Ok(path),
            Request::OpenFile { hwnd: 43, path } => Reply::Ok(path),
            _ => Reply::Err("no_window".into()),
        });

        let mut reply = None;
        for _ in 0..40 {
            reply = send_request(&unique, &Request::Inspect { hwnd: 42 }, Duration::from_millis(200));
            if reply.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            reply,
            Some(Reply::WindowInfo {
                kind: WindowKind::Browser,
                path: Some(PathBuf::from(r"C:\项目\Demo")),
            })
        );

        assert_eq!(
            send_request(&unique, &Request::Inspect { hwnd: 43 }, Duration::from_millis(200)),
            Some(Reply::WindowInfo {
                kind: WindowKind::Picker,
                path: Some(PathBuf::from(r"D:\Work")),
            })
        );

        let nav_target = PathBuf::from(r"D:\Code\NxTools.Next-main");
        assert_eq!(
            send_request(
                &unique,
                &Request::Navigate { hwnd: 43, path: nav_target.clone() },
                Duration::from_millis(200),
            ),
            Some(Reply::Ok(nav_target))
        );

        let file_target = PathBuf::from(r"D:\Work\readme.txt");
        assert_eq!(
            send_request(
                &unique,
                &Request::OpenFile { hwnd: 43, path: file_target.clone() },
                Duration::from_millis(200),
            ),
            Some(Reply::Ok(file_target))
        );

        assert_eq!(
            send_request(&unique, &Request::GetActiveState { hwnd: 42 }, Duration::from_millis(200)),
            Some(Reply::ActiveState {
                dir: PathBuf::from(r"C:\项目\Demo"),
                selected: vec![PathBuf::from(r"C:\项目\Demo\report.pdf")],
            })
        );

        assert_eq!(
            send_request(&unique, &Request::Inspect { hwnd: 99 }, Duration::from_millis(200)),
            Some(Reply::Err("no_window".into()))
        );
    }
}
