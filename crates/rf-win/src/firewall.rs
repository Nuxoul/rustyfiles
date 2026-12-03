//! Windows Defender Firewall inspection and one-click inbound UDP allow rule for Ferry.
//!
//! mDNS discovery (UDP 5353) is permitted by Windows' built-in Core Networking rules, so devices can
//! appear "Online" in Ferry even while Windows Defender Firewall silently drops inbound QUIC packets
//! on Ferry's ephemeral UDP port (especially when the active NIC is set to the Public profile or the
//! user dismissed an earlier firewall prompt, which creates an explicit inbound Block rule).
//!
//! Reading the firewall profile flags and rule list from the registry requires no elevation and takes
//! a couple of milliseconds. Updating the rule runs `netsh` once via `ShellExecuteExW` ("runas") so
//! Windows shows a single UAC prompt.

use std::path::Path;

use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_DWORD, RegCloseKey, RegEnumValueW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::core::{PCWSTR, PWSTR, w};

const PRIVATE_PROFILE_KEY: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\StandardProfile";
const PUBLIC_PROFILE_KEY: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\PublicProfile";
const RULES_KEY: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules";
const RULE_NAME: &str = "rustyfiles Ferry (UDP-In)";

/// Inbound UDP firewall state for the current `rustyfiles.exe` binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FerryFirewallState {
    /// Neither Private nor Public Windows Firewall is enabled.
    FirewallOff,
    /// Enabled profile(s) have an active inbound UDP allow rule for this executable and no overriding block rule.
    Allowed,
    /// An active inbound Block rule matches this executable on an enabled profile (overrides Allow).
    Blocked,
    /// Windows Firewall is enabled on Private and/or Public, and this executable lacks an inbound UDP allow rule covering it.
    Missing,
    /// Firewall state could not be read from the registry.
    Unknown,
}

/// Outcome of a one-click elevated firewall rule update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The user declined the UAC prompt.
    Declined,
    Failed,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn reg_dword(subkey: &str, name: &str) -> Option<u32> {
    let sub = wide(subkey);
    let val = wide(name);
    let mut out = 0u32;
    let mut len = size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut out).cast()),
            Some(&mut len),
        )
    };
    (ok == ERROR_SUCCESS).then_some(out)
}

fn read_firewall_rules() -> Option<Vec<String>> {
    let sub = wide(RULES_KEY);
    let mut h = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(sub.as_ptr()), Some(0), KEY_READ, &mut h) } != ERROR_SUCCESS {
        return None;
    }
    let mut out = Vec::new();
    let mut name_buf = vec![0u16; 256];
    let mut data_buf = vec![0u8; 2048];
    let mut index = 0u32;
    loop {
        let mut name_len = name_buf.len() as u32;
        let mut data_len = data_buf.len() as u32;
        let mut ty = 0u32;
        let rc = unsafe {
            RegEnumValueW(
                h,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut ty),
                Some(data_buf.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        if rc == ERROR_MORE_DATA {
            if name_len as usize >= name_buf.len() {
                name_buf.resize(name_len as usize + 16, 0);
            }
            if data_len as usize > data_buf.len() {
                data_buf.resize(data_len as usize + 64, 0);
            }
            continue;
        }
        index += 1;
        if rc != ERROR_SUCCESS {
            continue;
        }
        if ty != REG_SZ.0 && ty != REG_EXPAND_SZ.0 {
            continue;
        }
        let u16_len = (data_len as usize) / 2;
        if u16_len == 0 {
            continue;
        }
        let mut units = Vec::with_capacity(u16_len);
        for chunk in data_buf[..u16_len * 2].chunks_exact(2) {
            units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        while units.last() == Some(&0) {
            units.pop();
        }
        if !units.is_empty() {
            out.push(String::from_utf16_lossy(&units));
        }
    }
    unsafe {
        let _ = RegCloseKey(h);
    }
    let _ = REG_VALUE_TYPE(0);
    Some(out)
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty()
                && let Ok(val) = std::env::var(var)
            {
                out.push_str(&val);
                rest = &after[end + 1..];
                continue;
            }
            out.push('%');
            out.push_str(var);
            out.push('%');
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn normalize_exe_path(raw: &str) -> String {
    let expanded = expand_env_vars(raw.trim().trim_matches('"'));
    let stripped = expanded
        .strip_prefix(r"\\?\")
        .unwrap_or(&expanded)
        .replace('/', "\\");
    stripped.trim_end_matches('\\').to_lowercase()
}

/// Evaluates raw Windows Firewall registry rules against `exe` and enabled profile flags. Pure.
pub fn evaluate_rules(private_on: bool, public_on: bool, rules: &[String], exe: &Path) -> FerryFirewallState {
    if !private_on && !public_on {
        return FerryFirewallState::FirewallOff;
    }
    let target = normalize_exe_path(&exe.to_string_lossy());
    if target.is_empty() {
        return FerryFirewallState::Unknown;
    }

    let (mut allow_priv, mut allow_pub) = (false, false);
    let (mut block_priv, mut block_pub) = (false, false);

    for raw in rules {
        let mut active = false;
        let mut dir_in = false;
        let mut action_allow = false;
        let mut action_block = false;
        let mut app: Option<&str> = None;
        let mut protocol: Option<&str> = None;
        let mut lport: Option<&str> = None;
        let mut has_profile = false;
        let mut prof_priv = false;
        let mut prof_pub = false;

        for part in raw.split('|') {
            let Some((k, v)) = part.split_once('=') else { continue };
            if k.eq_ignore_ascii_case("Active") {
                active = v.eq_ignore_ascii_case("TRUE");
            } else if k.eq_ignore_ascii_case("Dir") {
                dir_in = v.eq_ignore_ascii_case("In");
            } else if k.eq_ignore_ascii_case("Action") {
                action_allow = v.eq_ignore_ascii_case("Allow");
                action_block = v.eq_ignore_ascii_case("Block");
            } else if k.eq_ignore_ascii_case("App") {
                app = Some(v);
            } else if k.eq_ignore_ascii_case("Protocol") {
                protocol = Some(v);
            } else if k.eq_ignore_ascii_case("LPort") {
                lport = Some(v);
            } else if k.eq_ignore_ascii_case("Profile") {
                has_profile = true;
                if v.eq_ignore_ascii_case("Private") {
                    prof_priv = true;
                } else if v.eq_ignore_ascii_case("Public") {
                    prof_pub = true;
                }
            }
        }

        if !active || !dir_in || (!action_allow && !action_block) {
            continue;
        }
        let Some(rule_app) = app else { continue };
        if normalize_exe_path(rule_app) != target {
            continue;
        }
        // Ferry binds an ephemeral UDP port (protocol 17); ignore TCP-only or fixed-port rules.
        if let Some(proto) = protocol
            && proto != "17"
            && !proto.eq_ignore_ascii_case("UDP")
            && !proto.eq_ignore_ascii_case("Any")
        {
            continue;
        }
        if let Some(port) = lport
            && port != "*"
            && !port.eq_ignore_ascii_case("Any")
        {
            continue;
        }

        // In Windows Firewall rules, omitting `Profile=` means all profiles (Domain + Private + Public).
        let (c_priv, c_pub) = if has_profile { (prof_priv, prof_pub) } else { (true, true) };
        if action_block {
            block_priv |= c_priv;
            block_pub |= c_pub;
        } else if action_allow {
            allow_priv |= c_priv;
            allow_pub |= c_pub;
        }
    }

    if (private_on && block_priv) || (public_on && block_pub) {
        return FerryFirewallState::Blocked;
    }
    if (!private_on || allow_priv) && (!public_on || allow_pub) {
        return FerryFirewallState::Allowed;
    }
    FerryFirewallState::Missing
}

/// Inspects Windows Defender Firewall rules for `exe` (blocks briefly for registry reads; call off UI thread).
pub fn ferry_status(exe: &Path) -> FerryFirewallState {
    let priv_flag = reg_dword(PRIVATE_PROFILE_KEY, "EnableFirewall");
    let pub_flag = reg_dword(PUBLIC_PROFILE_KEY, "EnableFirewall");
    let (Some(p1), Some(p2)) = (priv_flag, pub_flag) else {
        return FerryFirewallState::Unknown;
    };
    let (private_on, public_on) = (p1 != 0, p2 != 0);
    if !private_on && !public_on {
        return FerryFirewallState::FirewallOff;
    }
    let Some(rules) = read_firewall_rules() else {
        return FerryFirewallState::Unknown;
    };
    evaluate_rules(private_on, public_on, &rules, exe)
}

/// Builds the `netsh` arguments to add the inbound UDP allow rule for `exe`. Pure.
pub fn netsh_add_args(exe: &Path) -> String {
    let path: String = exe.to_string_lossy().chars().filter(|c| *c != '"').collect();
    format!("advfirewall firewall add rule name=\"{RULE_NAME}\" dir=in action=allow program=\"{path}\" protocol=UDP profile=any enable=yes")
}

/// Builds a single `cmd.exe /C` line that clears any stale/blocking inbound rules for `exe` and adds the Ferry UDP allow rule.
/// Returns `None` if `exe` contains cmd shell metacharacters, in which case callers fall back to invoking `netsh.exe` directly.
fn cmd_replace_args(exe: &Path) -> Option<String> {
    let path = exe.to_string_lossy();
    if path.is_empty() || path.chars().any(|c| matches!(c, '"' | '&' | '|' | '<' | '>' | '^' | '%' | '\r' | '\n')) {
        return None;
    }
    Some(format!(
        "/C netsh advfirewall firewall delete rule name=all program=\"{path}\" dir=in >nul 2>&1 & netsh {}",
        netsh_add_args(exe)
    ))
}

/// Requests UAC elevation once to remove any blocking inbound rules for `exe` and allow Ferry UDP on all profiles.
/// Blocks until the elevated command finishes (call off the UI thread).
pub fn allow_ferry(exe: &Path) -> Outcome {
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let (file, args) = match cmd_replace_args(exe) {
        Some(cmd_args) => (wide("cmd.exe"), wide(&cmd_args)),
        None => (wide("netsh.exe"), wide(&netsh_add_args(exe))),
    };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut info) {
            return if e.code() == ERROR_CANCELLED.to_hresult() { Outcome::Declined } else { Outcome::Failed };
        }
        if info.hProcess.is_invalid() {
            return Outcome::Failed;
        }
        let waited = WaitForSingleObject(info.hProcess, 30_000);
        let mut code = 1u32;
        let ok = waited == WAIT_OBJECT_0 && GetExitCodeProcess(info.hProcess, &mut code).is_ok() && code == 0;
        let _ = CloseHandle(info.hProcess);
        if ok { Outcome::Done } else { Outcome::Failed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_profiles_blocks_and_protocol_filters() {
        let exe = Path::new(r"D:\Users\Admin\AppData\Local\Programs\rustyfiles\rustyfiles.exe");

        assert_eq!(evaluate_rules(false, false, &[], exe), FerryFirewallState::FirewallOff);
        assert_eq!(evaluate_rules(true, true, &[], exe), FerryFirewallState::Missing);

        // Private-only Allow still leaves Public blocked -> Missing when Public firewall is on.
        let priv_only = vec![
            r"v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=17|Profile=Private|App=d:\users\admin\appdata\local\programs\rustyfiles\rustyfiles.exe|Name=rustyfiles|".into(),
        ];
        assert_eq!(evaluate_rules(true, true, &priv_only, exe), FerryFirewallState::Missing);
        assert_eq!(evaluate_rules(true, false, &priv_only, exe), FerryFirewallState::Allowed);

        // Omitted Profile means all profiles -> Allowed on both Private and Public.
        let all_profiles = vec![
            r"v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=17|App=D:\Users\Admin\AppData\Local\Programs\rustyfiles\rustyfiles.exe|Name=rustyfiles Ferry (UDP-In)|".into(),
        ];
        assert_eq!(evaluate_rules(true, true, &all_profiles, exe), FerryFirewallState::Allowed);

        // Explicit Block overrides Allow.
        let with_block = vec![
            all_profiles[0].clone(),
            r"v2.31|Action=Block|Active=TRUE|Dir=In|Profile=Public|App=D:\Users\Admin\AppData\Local\Programs\rustyfiles\rustyfiles.exe|Name=rustyfiles|".into(),
        ];
        assert_eq!(evaluate_rules(true, true, &with_block, exe), FerryFirewallState::Blocked);

        // TCP-only or fixed-port rules do NOT allow Ferry's ephemeral UDP port.
        let tcp_and_port = vec![
            r"v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=6|App=D:\Users\Admin\AppData\Local\Programs\rustyfiles\rustyfiles.exe|Name=tcp|".into(),
            r"v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=5353|App=D:\Users\Admin\AppData\Local\Programs\rustyfiles\rustyfiles.exe|Name=mdns|".into(),
        ];
        assert_eq!(evaluate_rules(true, true, &tcp_and_port, exe), FerryFirewallState::Missing);
    }

    #[test]
    fn netsh_args_quotes_exe_and_sets_udp_all_profiles() {
        let exe = Path::new(r"C:\Program Files\rustyfiles\rustyfiles.exe");
        let args = netsh_add_args(exe);
        assert!(args.contains(r#"program="C:\Program Files\rustyfiles\rustyfiles.exe""#));
        assert!(args.contains("protocol=UDP"));
        assert!(args.contains("profile=any"));
        assert!(cmd_replace_args(exe).is_some());
        assert!(cmd_replace_args(Path::new(r"C:\bad&path\rustyfiles.exe")).is_none());
    }
}
