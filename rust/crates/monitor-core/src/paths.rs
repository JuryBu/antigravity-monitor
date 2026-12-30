//! Path resolution & app_root anchoring for Antigravity Monitor.
//!
//! Guarantees binaries placed inside `<repo>/bin/*.exe` always anchor `app_root`
//! to `<repo>/` regardless of the caller's current working directory.

use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AntigravityPaths {
    pub app_root: PathBuf,
    pub brain_dir: PathBuf,
    pub conversations_dir: PathBuf,
    pub annotations_dir: PathBuf,
    pub summaries_db_path: PathBuf,
    pub daemon_dir: PathBuf,
    pub ls_log_path: PathBuf,
    pub cockpit_quota_db: PathBuf,
    pub cockpit_logs_dir: PathBuf,
    pub ledger_path: PathBuf,
    pub freshness_stats_path: PathBuf,
    pub diag_log_path: PathBuf,
    pub vscdb_path: PathBuf,
    pub global_rules_path: PathBuf,
    pub slot_journal_path: PathBuf,
}

pub fn user_home_dir() -> PathBuf {
    if let Ok(p) = env::var("USERPROFILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = env::var("HOME") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(".")
}

pub fn roaming_appdata_dir() -> PathBuf {
    if let Ok(p) = env::var("APPDATA") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    user_home_dir().join("AppData").join("Roaming")
}

/// Resolve repository root from an executable path without relying on `current_dir()`.
pub fn resolve_app_root_from_exe(exe_path: &Path) -> PathBuf {
    let exe_dir = exe_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let has_root_markers = |dir: &Path| -> bool {
        dir.join("version.json").is_file()
            || dir.join("main.py").is_file()
            || dir.join("config.example.json").is_file()
    };

    if let Some(name) = exe_dir.file_name().and_then(|s| s.to_str()) {
        if name.eq_ignore_ascii_case("bin") {
            if let Some(parent) = exe_dir.parent() {
                return parent.to_path_buf();
            }
        }
    }
    if has_root_markers(&exe_dir) {
        return exe_dir;
    }
    // Also handle running directly from `rust/target/release` or `rust/target/debug` during dev tests
    let mut cur = exe_dir.as_path();
    for _ in 0..5 {
        if let Some(parent) = cur.parent() {
            if has_root_markers(parent) {
                return parent.to_path_buf();
            }
            cur = parent;
        } else {
            break;
        }
    }
    exe_dir
}

pub fn resolve_app_root() -> PathBuf {
    if let Ok(override_root) = env::var("AGY_MONITOR_APP_ROOT") {
        let trimmed = override_root.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    match env::current_exe() {
        Ok(exe) => resolve_app_root_from_exe(&exe),
        Err(_) => env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

pub fn default_antigravity_paths(app_root: &Path) -> AntigravityPaths {
    let home = user_home_dir();
    let appdata = roaming_appdata_dir();
    let ag_base = home.join(".gemini").join("antigravity");
    let cockpit_base = home.join(".antigravity_cockpit");
    AntigravityPaths {
        app_root: app_root.to_path_buf(),
        brain_dir: ag_base.join("brain"),
        conversations_dir: ag_base.join("conversations"),
        annotations_dir: ag_base.join("annotations"),
        summaries_db_path: ag_base.join("conversation_summaries.db"),
        daemon_dir: ag_base.join("daemon"),
        ls_log_path: appdata
            .join("Antigravity")
            .join("logs")
            .join("language_server.log"),
        cockpit_quota_db: cockpit_base.join("platform-quota-history-v1.sqlite"),
        cockpit_logs_dir: cockpit_base.join("logs"),
        ledger_path: app_root.join("account_ledger.json"),
        freshness_stats_path: app_root.join("fresh_stats_v1.json"),
        diag_log_path: app_root.join("logs").join("monitor_diag.log"),
        vscdb_path: appdata
            .join("Antigravity")
            .join("User")
            .join("globalStorage")
            .join("state.vscdb"),
        global_rules_path: home.join(".gemini").join("GEMINI.md"),
        slot_journal_path: app_root.join("logs").join("slot_cleanup_journal.jsonl"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bin_subdir_resolves_to_repo_root() {
        let exe = PathBuf::from(r"C:\Users\Demo\Antigravity监控器\bin\antigravity-monitor-cli.exe");
        let root = resolve_app_root_from_exe(&exe);
        assert_eq!(root, PathBuf::from(r"C:\Users\Demo\Antigravity监控器"));
    }

    #[test]
    fn root_exe_resolves_to_self_dir() {
        let td = env::temp_dir().join(format!("agy_path_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(td.join("bin")).unwrap();
        std::fs::write(td.join("version.json"), "{}").unwrap();
        let exe_in_bin = td.join("bin").join("antigravity-monitor.exe");
        assert_eq!(resolve_app_root_from_exe(&exe_in_bin), td);
        let exe_in_root = td.join("antigravity-monitor.exe");
        assert_eq!(resolve_app_root_from_exe(&exe_in_root), td);
        let _ = std::fs::remove_dir_all(&td);
    }
}
