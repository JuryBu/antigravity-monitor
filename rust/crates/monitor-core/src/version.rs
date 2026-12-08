//! Version metadata & SemVer comparison helpers (1:1 with core/version.py).

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::path::Path;

pub const APP_VERSION: &str = "8.0.0";
pub const DEFAULT_UPDATE_REPO: &str = "JuryBu/antigravity-monitor";
pub const DEFAULT_UPDATE_BRANCH: &str = "main";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionInfo {
    pub version: String,
    pub channel: String,
    pub released_at: String,
    pub repo: String,
    pub branch: String,
    pub summary: String,
}

impl Default for VersionInfo {
    fn default() -> Self {
        Self {
            version: APP_VERSION.to_string(),
            channel: DEFAULT_UPDATE_BRANCH.to_string(),
            released_at: String::new(),
            repo: DEFAULT_UPDATE_REPO.to_string(),
            branch: DEFAULT_UPDATE_BRANCH.to_string(),
            summary: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrePart {
    Num(u64),
    Text(String),
}

impl Ord for PrePart {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PrePart::Num(a), PrePart::Num(b)) => a.cmp(b),
            (PrePart::Num(_), PrePart::Text(_)) => Ordering::Less,
            (PrePart::Text(_), PrePart::Num(_)) => Ordering::Greater,
            (PrePart::Text(a), PrePart::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PrePart {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct VersionSortKey {
    major: u64,
    minor: u64,
    patch: u64,
    is_stable: u8,
    pre: Vec<PrePart>,
}

fn parse_semver_raw(version_str: &str) -> Option<(u64, u64, u64, String)> {
    let s = version_str.trim();
    let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let parse_num = |idx: &mut usize| -> Option<u64> {
        let start = *idx;
        while *idx < bytes.len() && bytes[*idx].is_ascii_digit() {
            *idx += 1;
        }
        if *idx == start {
            return None;
        }
        s[start..*idx].parse::<u64>().ok()
    };
    let major = parse_num(&mut i)?;
    let mut minor = 0u64;
    let mut patch = 0u64;
    if i < bytes.len() && bytes[i] == b'.' {
        let saved = i;
        i += 1;
        if let Some(m) = parse_num(&mut i) {
            minor = m;
            if i < bytes.len() && bytes[i] == b'.' {
                let saved2 = i;
                i += 1;
                if let Some(p) = parse_num(&mut i) {
                    patch = p;
                } else {
                    i = saved2;
                }
            }
        } else {
            i = saved;
        }
    }
    let mut pre = String::new();
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'-')
        {
            i += 1;
        }
        pre = s[start..i].trim().to_string();
    }
    Some((major, minor, patch, pre))
}

pub fn parse_version_tuple(version_str: &str) -> (u64, u64, u64) {
    match parse_semver_raw(version_str) {
        Some((ma, mi, pa, _)) => (ma, mi, pa),
        None => (0, 0, 0),
    }
}

fn version_sort_key(version_str: &str) -> VersionSortKey {
    match parse_semver_raw(version_str) {
        None => VersionSortKey {
            major: 0,
            minor: 0,
            patch: 0,
            is_stable: 0,
            pre: Vec::new(),
        },
        Some((major, minor, patch, pre)) => {
            if pre.is_empty() {
                VersionSortKey {
                    major,
                    minor,
                    patch,
                    is_stable: 1,
                    pre: Vec::new(),
                }
            } else {
                let parts = pre
                    .split('.')
                    .map(|p| {
                        if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
                            PrePart::Num(p.parse::<u64>().unwrap_or(0))
                        } else {
                            PrePart::Text(p.to_ascii_lowercase())
                        }
                    })
                    .collect();
                VersionSortKey {
                    major,
                    minor,
                    patch,
                    is_stable: 0,
                    pre: parts,
                }
            }
        }
    }
}

pub fn is_newer_version(remote_version: &str, local_version: &str) -> bool {
    if parse_version_tuple(remote_version) == (0, 0, 0) {
        return false;
    }
    version_sort_key(remote_version) > version_sort_key(local_version)
}

pub fn read_local_version_info(app_root: &Path) -> VersionInfo {
    let mut info = VersionInfo::default();
    let vf = app_root.join("version.json");
    let Ok(raw_text) = std::fs::read_to_string(&vf) else {
        return info;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_text) else {
        return info;
    };
    if let Some(obj) = val.as_object() {
        let take = |k: &str, dst: &mut String| {
            if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    *dst = trimmed.to_string();
                }
            }
        };
        take("version", &mut info.version);
        take("channel", &mut info.channel);
        take("released_at", &mut info.released_at);
        take("repo", &mut info.repo);
        take("branch", &mut info.branch);
        take("summary", &mut info.summary);
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_matches_python() {
        assert_eq!(parse_version_tuple("v8.0.0"), (8, 0, 0));
        assert_eq!(parse_version_tuple("7.4"), (7, 4, 0));
        assert!(is_newer_version("8.0.0", "8.0.0-rc.1"));
        assert!(!is_newer_version("8.0.0-rc.1", "8.0.0"));
        assert!(is_newer_version("8.0.0-rc.10", "8.0.0-rc.2"));
        assert!(!is_newer_version("invalid", "7.4.3"));
        assert!(!is_newer_version("0.0.0", "0.0.0"));
    }
}
