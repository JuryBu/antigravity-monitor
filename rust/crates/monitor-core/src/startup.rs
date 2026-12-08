//! Windows shortcut & Startup folder management (pure `.lnk`, zero registry edits).
//!
//! 1:1 compatible with `core/startup_manager.py`:
//! - Shortcut filename is strictly `反重力监控.lnk`.
//! - Target is always `%SystemRoot%\System32\wscript.exe`.
//! - Arguments is always `"<app_root>\启动反重力监控.vbs"`.
//! - Icon is `<app_root>\assets\app-icon.ico,0` when present.
//! - Uses windowless (`CREATE_NO_WINDOW`) PowerShell `WScript.Shell` COM via UTF-16LE
//!   `-EncodedCommand` (immune to GBK/UTF-8 console codepage and CJK path quoting bugs).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::paths::{roaming_appdata_dir, user_home_dir};

pub const SHORTCUT_NAME: &str = "反重力监控.lnk";
pub const VBS_LAUNCHER_NAME: &str = "启动反重力监控.vbs";
pub const DEFAULT_DESCRIPTION: &str = "Antigravity 实时缓存与健康度桌面监控器";

pub fn get_desktop_dir() -> PathBuf {
    user_home_dir().join("Desktop")
}

pub fn get_startup_dir() -> PathBuf {
    roaming_appdata_dir()
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup")
}

fn ps_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    out.push('\'');
    for ch in text.chars() {
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            out.push(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn encode_base64_std(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn encode_ps_utf16le_base64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    encode_base64_std(&bytes)
}

/// Resolve an absolute Windows path and strip Rust's `\\?\` extended-length prefix so
/// `WScript.Shell` shortcut properties remain 100% compatible with Explorer and `wscript.exe`.
fn normalize_windows_path(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    let s = resolved.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        resolved
    }
}

fn wscript_exe_path() -> String {
    let sys_root = env::var("SystemRoot")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| r"C:\Windows".to_string());
    PathBuf::from(sys_root)
        .join("System32")
        .join("wscript.exe")
        .to_string_lossy()
        .into_owned()
}

fn powershell_exe_path() -> PathBuf {
    let sys_root = env::var("SystemRoot")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| r"C:\Windows".to_string());
    let abs = PathBuf::from(sys_root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if abs.is_file() {
        abs
    } else {
        PathBuf::from("powershell.exe")
    }
}

fn run_powershell_hidden(script: &str) -> Result<String, String> {
    let encoded = encode_ps_utf16le_base64(script);
    let mut cmd = Command::new(powershell_exe_path());
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &encoded,
    ])
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to invoke PowerShell: {e}"))?;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            use std::io::Read;
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            use std::io::Read;
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err("PowerShell shortcut operation timed out after 15s".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(format!("PowerShell wait error: {e}"));
            }
        }
    };
    let stdout_b = out_thread.join().unwrap_or_default();
    let stderr_b = err_thread.join().unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_b).trim().to_string();
        let stdout = String::from_utf8_lossy(&stdout_b).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!("PowerShell exited with {status}: {detail}"));
    }
    Ok(String::from_utf8_lossy(&stdout_b).into_owned())
}

/// Create or update a Windows `.lnk` shortcut via `WScript.Shell` COM object.
pub fn create_windows_shortcut(
    shortcut_path: &Path,
    target_path: &str,
    arguments: &str,
    working_dir: &Path,
    icon_path: Option<&Path>,
    description: &str,
) -> Result<PathBuf, String> {
    if let Some(parent) = shortcut_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create shortcut parent dir {}: {e}",
                    parent.display()
                )
            })?;
        }
    }
    let clean_shortcut = match shortcut_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            normalize_windows_path(parent).join(shortcut_path.file_name().unwrap_or_default())
        }
        _ => normalize_windows_path(Path::new("."))
            .join(shortcut_path.file_name().unwrap_or_default()),
    };
    let clean_workdir = normalize_windows_path(working_dir);

    let mut lines = vec![
        "$ErrorActionPreference = 'Stop'".to_string(),
        "$ws = New-Object -ComObject WScript.Shell".to_string(),
        format!(
            "$sc = $ws.CreateShortcut({})",
            ps_quote(&clean_shortcut.to_string_lossy())
        ),
        format!("$sc.TargetPath = {}", ps_quote(target_path)),
        format!("$sc.Arguments = {}", ps_quote(arguments)),
        format!(
            "$sc.WorkingDirectory = {}",
            ps_quote(&clean_workdir.to_string_lossy())
        ),
        format!("$sc.Description = {}", ps_quote(description)),
    ];

    if let Some(icon) = icon_path {
        if icon.exists() {
            let clean_icon = normalize_windows_path(icon);
            lines.push(format!(
                "$sc.IconLocation = {}",
                ps_quote(&format!("{},0", clean_icon.to_string_lossy()))
            ));
        }
    }
    lines.push("$sc.Save()".to_string());

    let script = lines.join("; ");
    run_powershell_hidden(&script).map_err(|e| {
        format!(
            "Failed to create shortcut {}: {e}",
            clean_shortcut.display()
        )
    })?;
    Ok(clean_shortcut)
}

/// Check whether the Windows Startup folder shortcut `反重力监控.lnk` exists.
pub fn is_startup_enabled(startup_dir: Option<&Path>) -> bool {
    let target_dir = startup_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(get_startup_dir);
    target_dir.join(SHORTCUT_NAME).is_file()
}

/// Enable or disable Windows logon auto-start by creating/removing `反重力监控.lnk` in Startup.
pub fn set_startup_enabled(
    enabled: bool,
    app_root: &Path,
    startup_dir: Option<&Path>,
) -> Result<bool, String> {
    let target_dir = startup_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(get_startup_dir);
    let lnk_path = target_dir.join(SHORTCUT_NAME);
    if enabled {
        let root_abs = normalize_windows_path(app_root);
        let vbs_path = root_abs.join(VBS_LAUNCHER_NAME);
        let icon_path = root_abs.join("assets").join("app-icon.ico");
        let wscript = wscript_exe_path();
        create_windows_shortcut(
            &lnk_path,
            &wscript,
            &format!("\"{}\"", vbs_path.to_string_lossy()),
            &root_abs,
            Some(&icon_path),
            DEFAULT_DESCRIPTION,
        )?;
        Ok(true)
    } else {
        if lnk_path.exists() {
            fs::remove_file(&lnk_path)
                .map_err(|e| format!("Failed to remove startup shortcut {}: {e}", lnk_path.display()))?;
        }
        Ok(false)
    }
}

/// Create or update the desktop shortcut `反重力监控.lnk`.
pub fn install_desktop_shortcut(
    app_root: &Path,
    desktop_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let target_dir = desktop_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(get_desktop_dir);
    let root_abs = normalize_windows_path(app_root);
    let vbs_path = root_abs.join(VBS_LAUNCHER_NAME);
    let icon_path = root_abs.join("assets").join("app-icon.ico");
    let wscript = wscript_exe_path();
    create_windows_shortcut(
        &target_dir.join(SHORTCUT_NAME),
        &wscript,
        &format!("\"{}\"", vbs_path.to_string_lossy()),
        &root_abs,
        Some(&icon_path),
        DEFAULT_DESCRIPTION,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(windows)]
    #[test]
    fn startup_lnk_create_readback_and_disable() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = env::temp_dir().join(format!("agy_startup_test_{}_{}", std::process::id(), nonce));
        let app_root = base.join("app_中文");
        let startup_dir = base.join("startup");
        fs::create_dir_all(app_root.join("assets")).unwrap();
        fs::write(app_root.join(VBS_LAUNCHER_NAME), "' stub\n").unwrap();
        fs::write(app_root.join("assets").join("app-icon.ico"), b"stub").unwrap();

        assert!(!is_startup_enabled(Some(&startup_dir)));
        assert!(set_startup_enabled(true, &app_root, Some(&startup_dir)).unwrap());
        assert!(is_startup_enabled(Some(&startup_dir)));

        let lnk = startup_dir.join(SHORTCUT_NAME);
        assert!(lnk.is_file());

        // Read back the .lnk properties via WScript.Shell to verify exact 1:1 contract
        let readback_script = format!(
            "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
             $ws = New-Object -ComObject WScript.Shell; \
             $sc = $ws.CreateShortcut({}); \
             Write-Output ($sc.TargetPath + '|' + $sc.Arguments + '|' + $sc.WorkingDirectory + '|' + $sc.IconLocation)",
            ps_quote(&normalize_windows_path(&lnk).to_string_lossy())
        );
        let out = run_powershell_hidden(&readback_script).unwrap();
        let parts: Vec<&str> = out.trim().split('|').collect();
        assert_eq!(parts.len(), 4, "unexpected readback: {out:?}");
        assert!(
            parts[0].to_ascii_lowercase().ends_with(r"\system32\wscript.exe"),
            "target was {}",
            parts[0]
        );
        let expected_arg = format!(
            "\"{}\"",
            normalize_windows_path(&app_root)
                .join(VBS_LAUNCHER_NAME)
                .to_string_lossy()
        );
        assert_eq!(parts[1], expected_arg);
        assert_eq!(
            parts[2].to_ascii_lowercase(),
            normalize_windows_path(&app_root)
                .to_string_lossy()
                .to_ascii_lowercase()
        );
        assert!(parts[3].ends_with("app-icon.ico,0"), "icon was {}", parts[3]);

        // Disable removes the .lnk cleanly
        assert!(!set_startup_enabled(false, &app_root, Some(&startup_dir)).unwrap());
        assert!(!is_startup_enabled(Some(&startup_dir)));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn base64_utf16le_encoding_sanity() {
        // "abc" in UTF-16LE is [97, 0, 98, 0, 99, 0] -> base64 "YQBiAGMA"
        assert_eq!(encode_ps_utf16le_base64("abc"), "YQBiAGMA");
    }
}
