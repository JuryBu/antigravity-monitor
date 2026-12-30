//! Native Win32 PID inspection (anti-reuse) and WinHTTP localhost RPC / HTTPS allowlist client.
//!
//! Zero external HTTP crate dependencies: directly binds `kernel32.dll` and `winhttp.dll`
//! via `windows-sys` with RAII handle guards that guarantee zero handle leaks.

use std::ffi::c_void;
use std::ptr;

use crate::version::APP_VERSION;

pub const ALLOWED_HTTPS_HOSTS: &[&str] = &[
    "raw.githubusercontent.com",
    "api.github.com",
    "codeload.github.com",
    "github.com",
];

const MAX_LOCALHOST_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;

/// Validate an external HTTPS update URL and return `(host_lower, path_and_query)`.
///
/// Enforces:
/// - `https://` scheme only
/// - No control characters
/// - No userinfo (`user:pass@`)
/// - Default HTTPS port 443 only (no custom port)
/// - Host strictly in `ALLOWED_HTTPS_HOSTS`
pub fn validate_https_url(url: &str) -> Result<(String, String), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("更新地址为空".to_string());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err("更新地址包含非法控制字符".to_string());
    }
    if trimmed.len() < 8 || !trimmed[..8].eq_ignore_ascii_case("https://") {
        return Err(format!("只允许 HTTPS 更新源: {trimmed}"));
    }
    let after_scheme = &trimmed[8..];
    // Strip URL fragment (`#...`) before splitting authority and path/query
    let before_frag = match after_scheme.find('#') {
        Some(idx) => &after_scheme[..idx],
        None => after_scheme,
    };
    let (authority, path_and_query) = match before_frag.find(['/', '?']) {
        Some(idx) => {
            let auth = &before_frag[..idx];
            let rest = &before_frag[idx..];
            if rest.starts_with('?') {
                (auth, format!("/{rest}"))
            } else {
                (auth, rest.to_string())
            }
        }
        None => (before_frag, "/".to_string()),
    };

    if authority.is_empty() {
        return Err("更新地址缺少主机名".to_string());
    }
    if authority.contains('@') {
        return Err("更新地址不允许携带凭据字段".to_string());
    }
    if authority.contains('[') || authority.contains(']') {
        return Err("更新地址不允许使用 IPv6 字面量主机".to_string());
    }

    let (host_raw, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port_str) = port_opt {
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("更新地址端口格式无效: {port_str}"));
        }
        if port_str != "443" {
            return Err(format!("更新地址不允许使用非 443 端口: {port_str}"));
        }
    }

    let host = host_raw.to_ascii_lowercase();
    if host.is_empty() || !ALLOWED_HTTPS_HOSTS.contains(&host.as_str()) {
        return Err(format!("未授权的更新域名: {host}"));
    }

    Ok((host, path_and_query))
}

/// Resolve an HTTP `Location` header against the current `(host, path_and_query)`.
fn resolve_redirect_url(cur_host: &str, cur_path: &str, location: &str) -> Result<String, String> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err("重定向 Location 为空".to_string());
    }
    if let Some(idx) = loc.find("://") {
        let scheme = &loc[..idx];
        if !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Ok(loc.to_string());
        }
    }
    if loc.starts_with("//") {
        return Ok(format!("https:{loc}"));
    }
    if loc.starts_with('/') {
        return Ok(format!("https://{cur_host}{loc}"));
    }
    // Relative path against current directory
    let base_no_query = cur_path.split('?').next().unwrap_or("/");
    let dir = match base_no_query.rfind('/') {
        Some(idx) => &base_no_query[..=idx],
        None => "/",
    };
    Ok(format!("https://{cur_host}{dir}{loc}"))
}

/// Validate localhost RPC parameters before opening any WinHTTP handle.
pub fn validate_localhost_rpc_args(port: u16, path: &str, csrf_token: &str) -> Result<(), String> {
    if port < 1 {
        return Err("Invalid localhost RPC port".to_string());
    }
    if csrf_token.is_empty() || csrf_token.contains('\r') || csrf_token.contains('\n') {
        return Err("Invalid CSRF token".to_string());
    }
    if path.is_empty() || !path.starts_with('/') || path.contains('\r') || path.contains('\n') {
        return Err("Invalid RPC path".to_string());
    }
    Ok(())
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
struct KernelHandleGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for KernelHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
struct WinHttpHandleGuard(*mut c_void);

#[cfg(windows)]
impl Drop for WinHttpHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Single-handle zero-subprocess Win32 PID inspection.
///
/// Returns `(alive, exe_basename_lower, creation_ft)` where `creation_ft` is the 64-bit Win32
/// FILETIME process creation timestamp (0 if unavailable). Guarantees `CloseHandle` on every exit path.
#[cfg(windows)]
pub fn inspect_windows_pid(pid: u32) -> (bool, String, u64) {
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, FILETIME, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return (false, String::new(), 0);
    }

    let raw_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw_handle.is_null() {
        let err = unsafe { GetLastError() };
        if err == ERROR_ACCESS_DENIED {
            // Elevated / protected Hub process is alive; let localhost HTTP probe verify liveness.
            return (true, String::new(), 0);
        }
        return (false, String::new(), 0);
    }
    let handle = KernelHandleGuard(raw_handle);

    let mut exit_code: u32 = 0;
    let got_exit = unsafe { GetExitCodeProcess(handle.0, &mut exit_code) };
    if got_exit != 0 && exit_code != (STILL_ACTIVE as u32) {
        return (false, String::new(), 0);
    }

    let mut ct = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut et = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kt = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut ut = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut creation_ft: u64 = 0;
    if unsafe { GetProcessTimes(handle.0, &mut ct, &mut et, &mut kt, &mut ut) } != 0 {
        let exit_ft = ((et.dwHighDateTime as u64) << 32) | (et.dwLowDateTime as u64);
        if exit_ft != 0 {
            // Process genuinely exited (even if exit code happened to be 259 / STILL_ACTIVE).
            return (false, String::new(), 0);
        }
        creation_ft = ((ct.dwHighDateTime as u64) << 32) | (ct.dwLowDateTime as u64);
    }

    let mut exe_name = String::new();
    for cap in [1024usize, 4096usize] {
        let mut buf = vec![0u16; cap];
        let mut buf_len: u32 = buf.len() as u32;
        if unsafe { QueryFullProcessImageNameW(handle.0, 0, buf.as_mut_ptr(), &mut buf_len) } != 0
            && buf_len > 0
        {
            let full = String::from_utf16_lossy(&buf[..(buf_len as usize).min(buf.len())]);
            let base = full
                .rsplit(|c| c == '\\' || c == '/')
                .next()
                .unwrap_or(&full);
            exe_name = base.to_lowercase();
            break;
        }
        if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
            break;
        }
    }

    (true, exe_name, creation_ft)
}

#[cfg(not(windows))]
pub fn inspect_windows_pid(_pid: u32) -> (bool, String, u64) {
    (false, String::new(), 0)
}

/// Return 64-bit Win32 process creation FILETIME if the PID is alive, else 0.
pub fn get_windows_pid_creation_ft(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    let (alive, _exe, cft) = inspect_windows_pid(pid);
    if alive {
        cft
    } else {
        0
    }
}

/// Verify an alive Hub PID is genuinely Antigravity's `language_server` (immune to Windows PID reuse).
///
/// 1:1 aligned with `core/monitor/formatting.py::_is_hub_language_server_pid`.
pub fn is_hub_language_server_pid(pid: u32, expected_active_pid: u32, expected_cft: u64) -> bool {
    if pid == 0 {
        return false;
    }
    let (alive, exe_name, creation_ft) = inspect_windows_pid(pid);
    if !alive {
        return false;
    }
    if !exe_name.is_empty()
        && (exe_name.contains("language_server")
            || exe_name == "antigravity.exe"
            || exe_name == "antigravity")
    {
        return true;
    }
    if expected_active_pid > 0 && pid == expected_active_pid {
        if expected_cft > 0 {
            return creation_ft > 0 && creation_ft == expected_cft;
        }
        return exe_name.is_empty();
    }
    false
}

#[cfg(windows)]
fn format_winhttp_error(stage: &str) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_TIMEOUT;
    let code = unsafe { GetLastError() };
    if code == ERROR_WINHTTP_TIMEOUT {
        format!("TimeoutError({stage}:{code})")
    } else {
        format!("WinHttpError({stage}:{code})")
    }
}

#[cfg(windows)]
fn read_winhttp_body(
    h_request: *mut c_void,
    max_bytes: usize,
    total_timeout_ms: u32,
) -> Result<Vec<u8>, String> {
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Networking::WinHttp::{WinHttpQueryDataAvailable, WinHttpReadData};

    let deadline = Instant::now() + Duration::from_millis((total_timeout_ms.max(500) as u64) * 2);
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 16384];
    loop {
        if Instant::now() > deadline {
            return Err("TimeoutError(ReadBodyDeadline)".to_string());
        }
        let mut avail: u32 = 0;
        if unsafe { WinHttpQueryDataAvailable(h_request, &mut avail) } == 0 {
            return Err(format_winhttp_error("QueryDataAvailable"));
        }
        if avail == 0 {
            break;
        }
        let mut remaining_avail = avail as usize;
        while remaining_avail > 0 {
            if Instant::now() > deadline {
                return Err("TimeoutError(ReadBodyDeadline)".to_string());
            }
            if out.len() >= max_bytes {
                // Probe 1 more byte to confirm whether response truly exceeds max_bytes
                let mut probe = [0u8; 1];
                let mut read_n: u32 = 0;
                if unsafe {
                    WinHttpReadData(h_request, probe.as_mut_ptr() as *mut c_void, 1, &mut read_n)
                } == 0
                {
                    return Err(format_winhttp_error("ReadData"));
                }
                if read_n > 0 {
                    return Err(format!("下载内容超过安全体积上限 ({max_bytes} bytes)"));
                }
                return Ok(out);
            }
            let cap_left = max_bytes - out.len();
            let to_read = remaining_avail.min(chunk.len()).min(cap_left);
            let mut read_n: u32 = 0;
            if unsafe {
                WinHttpReadData(
                    h_request,
                    chunk.as_mut_ptr() as *mut c_void,
                    to_read as u32,
                    &mut read_n,
                )
            } == 0
            {
                return Err(format_winhttp_error("ReadData"));
            }
            if read_n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&chunk[..read_n as usize]);
            remaining_avail = remaining_avail.saturating_sub(read_n as usize);
        }
    }
    Ok(out)
}

#[cfg(windows)]
fn query_status_code(h_request: *mut c_void) -> Result<u32, String> {
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpQueryHeaders, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    };

    let mut status_code: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    if unsafe {
        WinHttpQueryHeaders(
            h_request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            &mut status_code as *mut u32 as *mut c_void,
            &mut size,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(format_winhttp_error("QueryStatusCode"));
    }
    Ok(status_code)
}

#[cfg(windows)]
fn query_location_header(h_request: *mut c_void) -> Option<String> {
    use windows_sys::Win32::Networking::WinHttp::{WinHttpQueryHeaders, WINHTTP_QUERY_LOCATION};

    let mut byte_len: u32 = 0;
    unsafe {
        WinHttpQueryHeaders(
            h_request,
            WINHTTP_QUERY_LOCATION,
            ptr::null(),
            ptr::null_mut(),
            &mut byte_len,
            ptr::null_mut(),
        );
    }
    if byte_len == 0 || byte_len > 16384 {
        return None;
    }
    let u16_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_len];
    let mut actual_bytes = (buf.len() * 2) as u32;
    if unsafe {
        WinHttpQueryHeaders(
            h_request,
            WINHTTP_QUERY_LOCATION,
            ptr::null(),
            buf.as_mut_ptr() as *mut c_void,
            &mut actual_bytes,
            ptr::null_mut(),
        )
    } == 0
    {
        return None;
    }
    let char_count = ((actual_bytes as usize) / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..char_count]);
    let trimmed = s.trim_end_matches('\0').trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Direct localhost (`127.0.0.1`) Connect-JSON RPC POST with zero proxy & disabled redirects.
#[cfg(windows)]
pub fn localhost_rpc_post(
    port: u16,
    path: &str,
    csrf_token: &str,
    timeout_ms: u32,
) -> Result<String, String> {
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpReceiveResponse,
        WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_NO_PROXY,
        WINHTTP_DISABLE_REDIRECTS, WINHTTP_OPTION_DISABLE_FEATURE,
    };

    validate_localhost_rpc_args(port, path, csrf_token)?;

    let agent_w = to_wide_null(&format!("AntigravityMonitor/{APP_VERSION}"));
    let session_raw = unsafe {
        WinHttpOpen(
            agent_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        )
    };
    if session_raw.is_null() {
        return Err(format_winhttp_error("WinHttpOpen"));
    }
    let session = WinHttpHandleGuard(session_raw);

    let t_ms = timeout_ms.clamp(50, i32::MAX as u32) as i32;
    unsafe {
        WinHttpSetTimeouts(session.0, t_ms, t_ms, t_ms, t_ms);
    }

    let host_w = to_wide_null("127.0.0.1");
    let connect_raw = unsafe { WinHttpConnect(session.0, host_w.as_ptr(), port, 0) };
    if connect_raw.is_null() {
        return Err(format_winhttp_error("WinHttpConnect"));
    }
    let connect = WinHttpHandleGuard(connect_raw);

    let verb_w = to_wide_null("POST");
    let path_w = to_wide_null(path);
    let req_raw = unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            0,
        )
    };
    if req_raw.is_null() {
        return Err(format_winhttp_error("WinHttpOpenRequest"));
    }
    let req = WinHttpHandleGuard(req_raw);

    unsafe {
        WinHttpSetTimeouts(req.0, t_ms, t_ms, t_ms, t_ms);
    }

    let disable_redirects: u32 = WINHTTP_DISABLE_REDIRECTS;
    if unsafe {
        WinHttpSetOption(
            req.0 as *const c_void,
            WINHTTP_OPTION_DISABLE_FEATURE,
            &disable_redirects as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        )
    } == 0
    {
        return Err(format_winhttp_error("WinHttpSetOption"));
    }

    let headers_str = format!(
        "Content-Type: application/json\r\nx-codeium-csrf-token: {csrf_token}\r\nConnect-Protocol-Version: 1\r\n"
    );
    let headers_w = to_wide_null(&headers_str);
    let body = b"{}";

    if unsafe {
        WinHttpSendRequest(
            req.0,
            headers_w.as_ptr(),
            (headers_w.len() - 1) as u32,
            body.as_ptr() as *const c_void,
            body.len() as u32,
            body.len() as u32,
            0,
        )
    } == 0
    {
        return Err(format_winhttp_error("WinHttpSendRequest"));
    }

    if unsafe { WinHttpReceiveResponse(req.0, ptr::null_mut()) } == 0 {
        return Err(format_winhttp_error("WinHttpReceiveResponse"));
    }

    let status = query_status_code(req.0)?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTPError({status})"));
    }

    let bytes = read_winhttp_body(req.0, MAX_LOCALHOST_RESPONSE_BYTES, timeout_ms)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(not(windows))]
pub fn localhost_rpc_post(
    port: u16,
    path: &str,
    csrf_token: &str,
    _timeout_ms: u32,
) -> Result<String, String> {
    validate_localhost_rpc_args(port, path, csrf_token)?;
    Err("WinHTTP is only supported on Windows".to_string())
}

/// Strictly allowlisted HTTPS GET using Windows automatic system proxy (`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`).
///
/// Validates every redirect hop against `ALLOWED_HTTPS_HOSTS`, HTTPS-only, port 443, and no userinfo,
/// and enforces a hard `max_bytes` body cap.
#[cfg(windows)]
pub fn https_get_bytes(url: &str, timeout_ms: u32, max_bytes: usize) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpReceiveResponse,
        WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
        INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE,
        WINHTTP_OPTION_DISABLE_FEATURE,
    };

    let (mut cur_host, mut cur_path) = validate_https_url(url)?;

    let agent_w = to_wide_null(&format!("AntigravityMonitor-Updater/{APP_VERSION}"));
    let mut session_raw = unsafe {
        WinHttpOpen(
            agent_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        )
    };
    if session_raw.is_null() {
        session_raw = unsafe {
            WinHttpOpen(
                agent_w.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                ptr::null(),
                ptr::null(),
                0,
            )
        };
    }
    if session_raw.is_null() {
        return Err(format_winhttp_error("WinHttpOpen"));
    }
    let session = WinHttpHandleGuard(session_raw);

    let t_ms = timeout_ms.clamp(200, i32::MAX as u32) as i32;
    unsafe {
        WinHttpSetTimeouts(session.0, t_ms, t_ms, t_ms, t_ms);
    }

    let verb_w = to_wide_null("GET");
    let headers_w = to_wide_null("Cache-Control: no-cache\r\n");

    for hop in 0..=MAX_REDIRECT_HOPS {
        let host_w = to_wide_null(&cur_host);
        let connect_raw = unsafe {
            WinHttpConnect(session.0, host_w.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0)
        };
        if connect_raw.is_null() {
            return Err(format_winhttp_error("WinHttpConnect"));
        }
        let connect = WinHttpHandleGuard(connect_raw);

        let path_w = to_wide_null(&cur_path);
        let req_raw = unsafe {
            WinHttpOpenRequest(
                connect.0,
                verb_w.as_ptr(),
                path_w.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        if req_raw.is_null() {
            return Err(format_winhttp_error("WinHttpOpenRequest"));
        }
        let req = WinHttpHandleGuard(req_raw);

        unsafe {
            WinHttpSetTimeouts(req.0, t_ms, t_ms, t_ms, t_ms);
        }

        let disable_redirects: u32 = WINHTTP_DISABLE_REDIRECTS;
        if unsafe {
            WinHttpSetOption(
                req.0 as *const c_void,
                WINHTTP_OPTION_DISABLE_FEATURE,
                &disable_redirects as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            )
        } == 0
        {
            return Err(format_winhttp_error("WinHttpSetOption"));
        }

        if unsafe {
            WinHttpSendRequest(
                req.0,
                headers_w.as_ptr(),
                (headers_w.len() - 1) as u32,
                ptr::null(),
                0,
                0,
                0,
            )
        } == 0
        {
            return Err(format_winhttp_error("WinHttpSendRequest"));
        }

        if unsafe { WinHttpReceiveResponse(req.0, ptr::null_mut()) } == 0 {
            return Err(format_winhttp_error("WinHttpReceiveResponse"));
        }

        let status = query_status_code(req.0)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop >= MAX_REDIRECT_HOPS {
                return Err(format!("更新重定向次数超过上限 ({MAX_REDIRECT_HOPS})"));
            }
            let loc = query_location_header(req.0)
                .ok_or_else(|| format!("HTTP {status} 重定向缺少 Location 头"))?;
            let next_url = resolve_redirect_url(&cur_host, &cur_path, &loc)?;
            let (next_host, next_path) = validate_https_url(&next_url)?;
            cur_host = next_host;
            cur_path = next_path;
            continue;
        }

        if !(200..300).contains(&status) {
            return Err(format!("HTTPError({status})"));
        }

        return read_winhttp_body(req.0, max_bytes, timeout_ms);
    }

    Err(format!("更新重定向次数超过上限 ({MAX_REDIRECT_HOPS})"))
}

#[cfg(not(windows))]
pub fn https_get_bytes(url: &str, _timeout_ms: u32, _max_bytes: usize) -> Result<Vec<u8>, String> {
    let _ = validate_https_url(url)?;
    Err("WinHTTP is only supported on Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_allowlist_validation() {
        let (h, p) = validate_https_url(
            "https://raw.githubusercontent.com/JuryBu/antigravity-monitor/main/version.json?_ts=1",
        )
        .unwrap();
        assert_eq!(h, "raw.githubusercontent.com");
        assert_eq!(p, "/JuryBu/antigravity-monitor/main/version.json?_ts=1");

        let (h2, p2) = validate_https_url("https://API.GITHUB.COM:443/repos/a/b").unwrap();
        assert_eq!(h2, "api.github.com");
        assert_eq!(p2, "/repos/a/b");

        assert!(validate_https_url("http://raw.githubusercontent.com/a/b").is_err());
        assert!(validate_https_url("https://evil.example.com/version.json").is_err());
        assert!(validate_https_url("https://user:pass@github.com/a/b").is_err());
        assert!(validate_https_url("https://github.com:8443/a/b").is_err());
        assert!(validate_https_url("https://github.com/a\r\nb").is_err());
        assert!(validate_https_url("https://[::1]/a").is_err());
    }

    #[test]
    fn localhost_rpc_arg_validation() {
        assert!(validate_localhost_rpc_args(0, "/rpc", "tok").is_err());
        assert!(validate_localhost_rpc_args(12345, "/rpc", "").is_err());
        assert!(validate_localhost_rpc_args(12345, "/rpc", "bad\r\ntok").is_err());
        assert!(validate_localhost_rpc_args(12345, "no_slash", "tok").is_err());
        assert!(validate_localhost_rpc_args(12345, "/exa.Service/GetUserStatus", "tok-1").is_ok());
    }

    #[test]
    fn redirect_url_resolution_checks_host() {
        let abs = resolve_redirect_url("github.com", "/org/repo/zip", "/other/path?x=1").unwrap();
        assert_eq!(abs, "https://github.com/other/path?x=1");
        let (h, _) = validate_https_url(&abs).unwrap();
        assert_eq!(h, "github.com");

        let evil = resolve_redirect_url("github.com", "/a", "https://evil.com/x").unwrap();
        assert!(validate_https_url(&evil).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn inspect_current_pid_succeeds() {
        let pid = std::process::id();
        let (alive, exe, cft) = inspect_windows_pid(pid);
        assert!(alive);
        assert!(!exe.is_empty());
        assert!(cft > 0);
        // PID 0 is never a valid user process
        assert_eq!(inspect_windows_pid(0), (false, String::new(), 0));
    }
}
