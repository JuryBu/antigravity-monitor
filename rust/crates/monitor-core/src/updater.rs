//! Safe non-destructive update checker via allowlisted WinHTTP HTTPS (`raw.githubusercontent.com`).
//!
//! Honestly reports remote version metadata and install mode (`git` vs `zip`) without ever
//! blindly overwriting source files / `version.json` out-of-sync with running `bin/*.exe` binaries.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use crate::formatting::now_epoch_f64;
use crate::models::UpdateCheckResult;
use crate::version::{
    is_newer_version, read_local_version_info, DEFAULT_UPDATE_BRANCH, DEFAULT_UPDATE_REPO,
};
use crate::winhttp::https_get_bytes;

pub const MAX_VERSION_JSON_BYTES: usize = 64 * 1024;
pub const HTTP_TIMEOUT_MS: u32 = 10_000;

fn is_valid_repo_slug(repo: &str) -> bool {
    let trimmed = repo.trim();
    let mut parts = trimmed.split('/');
    let Some(owner) = parts.next() else {
        return false;
    };
    let Some(name) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || owner.is_empty() || name.is_empty() {
        return false;
    }
    let valid_part = |p: &str| {
        p.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    valid_part(owner) && valid_part(name)
}

fn is_valid_branch_name(branch: &str) -> bool {
    let b = branch.trim();
    if b.is_empty()
        || b.contains("..")
        || b.starts_with('/')
        || b.ends_with('/')
        || b.contains('\\')
    {
        return false;
    }
    b.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

pub struct UpdateManager {
    app_root: PathBuf,
    repo: String,
    branch: String,
    last_result: Mutex<Option<UpdateCheckResult>>,
}

impl UpdateManager {
    pub fn new(app_root: PathBuf) -> Self {
        let local_meta = read_local_version_info(&app_root);
        let repo = if is_valid_repo_slug(&local_meta.repo) {
            local_meta.repo
        } else {
            DEFAULT_UPDATE_REPO.to_string()
        };
        let branch = if is_valid_branch_name(&local_meta.branch) {
            local_meta.branch
        } else {
            DEFAULT_UPDATE_BRANCH.to_string()
        };
        Self {
            app_root,
            repo,
            branch,
            last_result: Mutex::new(None),
        }
    }

    pub fn with_repo_branch(app_root: PathBuf, repo: &str, branch: &str) -> Self {
        let mut mgr = Self::new(app_root);
        if is_valid_repo_slug(repo) {
            mgr.repo = repo.trim().to_string();
        }
        if is_valid_branch_name(branch) {
            mgr.branch = branch.trim().to_string();
        }
        mgr
    }

    pub fn local_version(&self) -> String {
        let v = read_local_version_info(&self.app_root).version;
        if v.trim().is_empty() {
            "0.0.0".to_string()
        } else {
            v
        }
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    pub fn last_result(&self) -> Option<UpdateCheckResult> {
        self.last_result.lock().ok().and_then(|g| g.clone())
    }

    pub fn version_manifest_url(&self, bust_cache: bool) -> String {
        let base = format!(
            "https://raw.githubusercontent.com/{}/{}/version.json",
            self.repo, self.branch
        );
        if bust_cache {
            let ts = now_epoch_f64().floor().max(0.0) as u64;
            format!("{base}?_ts={ts}")
        } else {
            base
        }
    }

    pub fn release_page_url(&self) -> String {
        format!("https://github.com/{}/releases", self.repo)
    }

    /// Detect whether `app_root` is a usable Git checkout (`"git"`) or standalone/archive copy (`"zip"`).
    pub fn detect_install_mode(&self) -> &'static str {
        if !self.app_root.join(".git").exists() {
            return "zip";
        }
        let mut cmd = Command::new("git");
        cmd.args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(&self.app_root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let Ok(mut child) = cmd.spawn() else {
            return "zip";
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return "zip";
                    }
                    let mut out = String::new();
                    if let Some(mut stdout) = child.stdout.take() {
                        use std::io::Read;
                        let _ = stdout.read_to_string(&mut out);
                    }
                    return if out.trim().eq_ignore_ascii_case("true") {
                        "git"
                    } else {
                        "zip"
                    };
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return "zip";
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return "zip";
                }
            }
        }
    }

    /// Check remote `version.json` via allowlisted WinHTTP HTTPS (zero file mutation).
    pub fn check_for_update(&self, is_manual: bool) -> UpdateCheckResult {
        self.check_for_update_with_fetcher(is_manual, |url, timeout_ms, max_bytes| {
            https_get_bytes(url, timeout_ms, max_bytes)
        })
    }

    /// Internal/testable check helper allowing mock HTTPS byte injection.
    pub fn check_for_update_with_fetcher<F>(&self, is_manual: bool, fetcher: F) -> UpdateCheckResult
    where
        F: FnOnce(&str, u32, usize) -> Result<Vec<u8>, String>,
    {
        let now = now_epoch_f64();
        let local_ver = self.local_version();
        let mode = self.detect_install_mode().to_string();
        let url = self.version_manifest_url(is_manual);

        let raw_bytes = match fetcher(&url, HTTP_TIMEOUT_MS, MAX_VERSION_JSON_BYTES) {
            Ok(b) => b,
            Err(err) => {
                let res = UpdateCheckResult {
                    checked_at: now,
                    local_version: local_ver,
                    remote_version: String::new(),
                    has_update: false,
                    summary: String::new(),
                    released_at: String::new(),
                    repo: self.repo.clone(),
                    branch: self.branch.clone(),
                    install_mode: mode,
                    error: format!("检查更新失败: {err}"),
                    is_manual,
                };
                if let Ok(mut guard) = self.last_result.lock() {
                    *guard = Some(res.clone());
                }
                return res;
            }
        };

        let text = match std::str::from_utf8(&raw_bytes) {
            Ok(s) => s.trim_start_matches('\u{feff}'),
            Err(err) => {
                let res = UpdateCheckResult {
                    checked_at: now,
                    local_version: local_ver,
                    remote_version: String::new(),
                    has_update: false,
                    summary: String::new(),
                    released_at: String::new(),
                    repo: self.repo.clone(),
                    branch: self.branch.clone(),
                    install_mode: mode,
                    error: format!("检查更新失败: 远端编码无效 ({err})"),
                    is_manual,
                };
                if let Ok(mut guard) = self.last_result.lock() {
                    *guard = Some(res.clone());
                }
                return res;
            }
        };

        let payload: serde_json::Value = match serde_json::from_str::<serde_json::Value>(text) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                let res = UpdateCheckResult {
                    checked_at: now,
                    local_version: local_ver,
                    remote_version: String::new(),
                    has_update: false,
                    summary: String::new(),
                    released_at: String::new(),
                    repo: self.repo.clone(),
                    branch: self.branch.clone(),
                    install_mode: mode,
                    error: "检查更新失败: 远端 version.json 格式无效".to_string(),
                    is_manual,
                };
                if let Ok(mut guard) = self.last_result.lock() {
                    *guard = Some(res.clone());
                }
                return res;
            }
            Err(err) => {
                let res = UpdateCheckResult {
                    checked_at: now,
                    local_version: local_ver,
                    remote_version: String::new(),
                    has_update: false,
                    summary: String::new(),
                    released_at: String::new(),
                    repo: self.repo.clone(),
                    branch: self.branch.clone(),
                    install_mode: mode,
                    error: format!("检查更新失败: {err}"),
                    is_manual,
                };
                if let Ok(mut guard) = self.last_result.lock() {
                    *guard = Some(res.clone());
                }
                return res;
            }
        };

        let obj = payload.as_object().unwrap();
        let remote_ver = obj
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if remote_ver.is_empty() {
            let res = UpdateCheckResult {
                checked_at: now,
                local_version: local_ver,
                remote_version: String::new(),
                has_update: false,
                summary: String::new(),
                released_at: String::new(),
                repo: self.repo.clone(),
                branch: self.branch.clone(),
                install_mode: mode,
                error: "检查更新失败: 远端 version.json 缺少版本号".to_string(),
                is_manual,
            };
            if let Ok(mut guard) = self.last_result.lock() {
                *guard = Some(res.clone());
            }
            return res;
        }
        let summary = obj
            .get("summary")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let released_at = obj
            .get("released_at")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let has_update = is_newer_version(&remote_ver, &local_ver);

        let res = UpdateCheckResult {
            checked_at: now,
            local_version: local_ver,
            remote_version: remote_ver,
            has_update,
            summary,
            released_at,
            repo: self.repo.clone(),
            branch: self.branch.clone(),
            install_mode: mode,
            error: String::new(),
            is_manual,
        };
        if let Ok(mut guard) = self.last_result.lock() {
            *guard = Some(res.clone());
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn updater_detects_newer_version_and_never_mutates_local_version_json() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("agy_upd_test_{}_{}", std::process::id(), nonce));
        fs::create_dir_all(&td).unwrap();
        let local_json = r#"{"version":"8.0.0","repo":"JuryBu/antigravity-monitor","branch":"main"}"#;
        fs::write(td.join("version.json"), local_json).unwrap();

        let mgr = UpdateManager::new(td.clone());
        assert_eq!(mgr.local_version(), "8.0.0");
        assert_eq!(mgr.detect_install_mode(), "zip");
        assert!(mgr.version_manifest_url(true).contains("?_ts="));

        let res = mgr.check_for_update_with_fetcher(true, |url, _t, _m| {
            assert!(url.starts_with(
                "https://raw.githubusercontent.com/JuryBu/antigravity-monitor/main/version.json"
            ));
            Ok(br#"{"version":"8.1.0","summary":"Rust native release","released_at":"2026-12-10"}"#
                .to_vec())
        });
        assert!(res.error.is_empty());
        assert!(res.has_update);
        assert_eq!(res.local_version, "8.0.0");
        assert_eq!(res.remote_version, "8.1.0");
        assert_eq!(res.summary, "Rust native release");
        assert_eq!(res.install_mode, "zip");

        // Ensure version.json on disk was never mutated
        assert_eq!(fs::read_to_string(td.join("version.json")).unwrap(), local_json);

        let err_res = mgr.check_for_update_with_fetcher(false, |_url, _t, _m| {
            Err("TimeoutError(12002)".to_string())
        });
        assert!(!err_res.has_update);
        assert!(err_res.error.contains("TimeoutError(12002)"));

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn invalid_repo_and_branch_fall_back_to_defaults() {
        assert!(is_valid_repo_slug("JuryBu/antigravity-monitor"));
        assert!(!is_valid_repo_slug("bad/repo/extra"));
        assert!(!is_valid_repo_slug("bad repo/name"));
        assert!(is_valid_branch_name("main"));
        assert!(is_valid_branch_name("release/v8.0"));
        assert!(!is_valid_branch_name("../escape"));
    }
}
