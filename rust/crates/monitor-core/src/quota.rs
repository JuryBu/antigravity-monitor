//! Hub localhost RPC quota poller, online/offline debounce, weekly clamping resolution,
//! Cockpit read-only SQLite fallback, and burn velocity calculator.
//!
//! 1:1 faithful port of `core/monitor/engine_quota.py` + velocity helpers from `step_classifier.py`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use rusqlite::{params, types::Value as SqlValue, Connection, OptionalExtension};
use serde_json::Value as JsonValue;

use crate::constants::FIVE_HOUR_MAX_RESET_WINDOW_SEC;
use crate::formatting::{
    mask_email, normalize_reset_time, parse_iso_timestamp, resolve_tier_display, round_n,
    short_email_label,
};
use crate::models::{AccountQuotaInfo, QuotaPoolInfo};
use crate::sqlite_reader::open_sqlite_readonly;
use crate::winhttp::{
    get_windows_pid_creation_ft, inspect_windows_pid, is_hub_language_server_pid,
    localhost_rpc_post,
};

const MAX_HTTP_PROBES: usize = 8;
const MAX_MODEL_ENUM_CACHE: usize = 256;
const MAX_HUB_TITLES_CACHE: usize = 512;
const MAX_RING_KEYS: usize = 32;
const MAX_RING_SAMPLES: usize = 600;

/// Structured result returned by [`QuotaPoller::poll`], preventing positional tuple swaps.
#[derive(Debug, Clone, Default)]
pub struct QuotaPollResult {
    pub account: AccountQuotaInfo,
    pub hub_pid_alive: bool,
    pub model_enum_map: HashMap<String, String>,
    pub hub_titles: Arc<HashMap<String, String>>,
}

const RPC_GET_USER_STATUS: &str =
    "/exa.language_server_pb.LanguageServerService/GetUserStatus";
const RPC_RETRIEVE_QUOTA_SUMMARY: &str =
    "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary";
const RPC_GET_ALL_TRAJECTORIES: &str =
    "/exa.language_server_pb.LanguageServerService/GetAllCascadeTrajectories";

#[derive(Debug, Clone)]
pub struct QuotaSample {
    pub ts: f64,
    pub five_hour_pct: Option<f64>,
    pub weekly_pct: Option<f64>,
    pub five_hour_reset: String,
    pub weekly_reset: String,
}

#[derive(Debug, Clone)]
struct CachedWeeklyPool {
    weekly_pct: Option<f64>,
    weekly_reset_at: Option<String>,
    five_hour_pct: Option<f64>,
    five_hour_reset_at: Option<String>,
    weekly_fraction: Option<f64>,
    five_hour_fraction: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp2 {
    size: u64,
    mtime_ns: i128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CockpitCacheKey {
    email_low: String,
    quota_db: FileStamp2,
    quota_wal: FileStamp2,
    acc_db: FileStamp2,
    acc_wal: FileStamp2,
    acc_json: FileStamp2,
}

#[derive(Debug, Clone)]
struct CockpitMetricRow {
    remaining: f64,
    observed_at: f64,
    reset_val: JsonValue,
}

/// Return true when `reset_iso` lies >6h in the future (cannot belong to a 5-hour quota window).
pub fn is_reset_beyond_five_hour_window(reset_iso: Option<&str>, now_ts: f64) -> bool {
    let Some(iso) = reset_iso else {
        return false;
    };
    let Some(r_ts) = parse_iso_timestamp(iso) else {
        return false;
    };
    (r_ts - now_ts) > FIVE_HOUR_MAX_RESET_WINDOW_SEC
}

/// Return true when `reset_iso` matches `weekly_reset_iso` within +-120s.
pub fn is_reset_matching_weekly(
    reset_iso: Option<&str>,
    weekly_reset_iso: Option<&str>,
) -> bool {
    let (Some(r), Some(w)) = (reset_iso, weekly_reset_iso) else {
        return false;
    };
    let (Some(r_ts), Some(w_ts)) = (parse_iso_timestamp(r), parse_iso_timestamp(w)) else {
        return false;
    };
    (r_ts - w_ts).abs() <= 120.0
}

/// Detect when `GetUserStatus` model-level quotaInfo was clamped to the tighter weekly limit.
pub fn is_five_hour_clamped_by_weekly(
    pool: &QuotaPoolInfo,
    now_ts: f64,
    summary_5h_pct: Option<f64>,
    summary_5h_reset: Option<&str>,
) -> bool {
    if is_reset_beyond_five_hour_window(pool.five_hour_reset_at.as_deref(), now_ts) {
        return true;
    }
    if let (Some(fh_iso), Some(wk_iso)) = (
        pool.five_hour_reset_at.as_deref(),
        pool.weekly_reset_at.as_deref(),
    ) {
        if let (Some(fh_ts), Some(wk_ts)) = (parse_iso_timestamp(fh_iso), parse_iso_timestamp(wk_iso))
        {
            if (fh_ts - wk_ts).abs() <= 120.0 {
                if let Some(s5_iso) = summary_5h_reset {
                    if let Some(s5_ts) = parse_iso_timestamp(s5_iso) {
                        if (s5_ts - fh_ts).abs() > 300.0 {
                            return true;
                        }
                    }
                } else if let (Some(s5p), Some(wkp)) = (summary_5h_pct, pool.weekly_pct) {
                    if s5p > wkp + 1.0 {
                        return true;
                    }
                }
            }
        }
    }
    if let (Some(s5p), Some(wkp), Some(fhp)) = (summary_5h_pct, pool.weekly_pct, pool.five_hour_pct)
    {
        if s5p > wkp + 1.0 && (fhp - wkp).abs() <= 2.0 && fhp < s5p - 1.0 {
            if let (Some(fh_iso), Some(wk_iso)) = (
                pool.five_hour_reset_at.as_deref(),
                pool.weekly_reset_at.as_deref(),
            ) {
                if let (Some(fh_ts), Some(wk_ts)) =
                    (parse_iso_timestamp(fh_iso), parse_iso_timestamp(wk_iso))
                {
                    if (fh_ts - wk_ts).abs() > 300.0 {
                        return false;
                    }
                }
            }
            return true;
        }
    }
    false
}

/// Populate `*_reset_in_sec`, `burn_pct_per_hour`, `eta_exhaust_sec`,
/// `will_exhaust_before_reset`, `weekly_burn_pct_per_hour`, `weekly_eta_exhaust_sec`,
/// and `weekly_pace_ratio` in-place.
pub fn compute_quota_pool_velocity(
    pool: &mut QuotaPoolInfo,
    samples: &[QuotaSample],
    now_ts: f64,
) {
    let fh_reset_in = pool
        .five_hour_reset_at
        .as_deref()
        .and_then(parse_iso_timestamp)
        .map(|r_ts| (r_ts - now_ts).round().max(0.0) as i64);
    let wk_reset_in = pool
        .weekly_reset_at
        .as_deref()
        .and_then(parse_iso_timestamp)
        .map(|w_ts| (w_ts - now_ts).round().max(0.0) as i64);
    pool.five_hour_reset_in_sec = fh_reset_in;
    pool.weekly_reset_in_sec = wk_reset_in;

    let calc_window_burn = |is_5h: bool,
                            cur_pct: Option<f64>,
                            max_reset_horizon_sec: Option<f64>|
     -> (Option<f64>, Option<i64>) {
        let mut pts: Vec<(f64, f64, &str)> = Vec::new();
        for s in samples {
            let val_opt = if is_5h { s.five_hour_pct } else { s.weekly_pct };
            let Some(v) = val_opt else {
                continue;
            };
            if !v.is_finite() {
                continue;
            }
            let rst = if is_5h {
                s.five_hour_reset.as_str()
            } else {
                s.weekly_reset.as_str()
            };
            if let Some(max_h) = max_reset_horizon_sec {
                if !rst.is_empty() {
                    if let Some(r_chk) = parse_iso_timestamp(rst) {
                        if (r_chk - s.ts) > max_h {
                            continue;
                        }
                    }
                }
            }
            pts.push((s.ts, v, rst));
        }
        if pts.len() < 2 {
            return (None, None);
        }
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));

        let mut seg_rev: Vec<(f64, f64, &str)> = vec![pts[pts.len() - 1]];
        let mut anchor_r = pts[pts.len() - 1].2;
        for i in (0..pts.len() - 1).rev() {
            let newer_v = seg_rev.last().unwrap().1;
            let (_ot, older_v, older_r) = pts[i];
            if newer_v > older_v + 0.20 {
                break;
            }
            if !older_r.is_empty() {
                if !anchor_r.is_empty() && anchor_r != older_r {
                    let t_new_r = parse_iso_timestamp(anchor_r);
                    let t_old_r = parse_iso_timestamp(older_r);
                    match (t_new_r, t_old_r) {
                        (Some(tn), Some(to)) if (tn - to).abs() <= 120.0 => {}
                        _ => break,
                    }
                } else if anchor_r.is_empty() {
                    anchor_r = older_r;
                }
            }
            seg_rev.push(pts[i]);
        }
        seg_rev.reverse();
        let seg = seg_rev;
        if seg.len() < 2 {
            return (None, None);
        }
        let (end_ts, end_v, _) = seg[seg.len() - 1];
        let win60: Vec<(f64, f64, &str)> = seg
            .iter()
            .copied()
            .filter(|p| p.0 >= end_ts - 3600.0)
            .collect();
        let span60 = if win60.len() >= 2 {
            win60.last().unwrap().0 - win60.first().unwrap().0
        } else {
            0.0
        };
        let chosen = if win60.len() < 2 || span60 < 300.0 {
            let win120: Vec<(f64, f64, &str)> = seg
                .iter()
                .copied()
                .filter(|p| p.0 >= end_ts - 7200.0)
                .collect();
            let span120 = if win120.len() >= 2 {
                win120.last().unwrap().0 - win120.first().unwrap().0
            } else {
                0.0
            };
            if win120.len() >= 2 && span120 > span60 {
                win120
            } else {
                win60
            }
        } else {
            win60
        };
        if chosen.len() < 2 {
            return (None, None);
        }
        let (start_ts, start_v, _) = chosen[0];
        let dt = end_ts - start_ts;
        if dt < 60.0 {
            return (None, None);
        }
        let delta = (start_v - end_v).max(0.0);
        if delta < 0.01 {
            return (Some(0.0), None);
        }
        let burn = round_n(delta / (dt / 3600.0), 2);
        if burn <= 0.0 {
            return (Some(0.0), None);
        }
        let eff_cur = cur_pct.unwrap_or(end_v).max(0.0);
        let eta = ((eff_cur / burn) * 3600.0).round().clamp(0.0, 7.0 * 86400.0) as i64;
        (Some(burn), Some(eta))
    };

    let cur_fh_hi = pool
        .five_hour_fraction
        .map(|f| f * 100.0)
        .or(pool.five_hour_pct);
    let cur_wk_hi = pool.weekly_fraction.map(|f| f * 100.0).or(pool.weekly_pct);

    let fh_is_clamped_fallback = fh_reset_in
        .map_or(false, |sec| (sec as f64) > FIVE_HOUR_MAX_RESET_WINDOW_SEC);
    if fh_is_clamped_fallback {
        pool.burn_pct_per_hour = None;
        pool.eta_exhaust_sec = None;
        pool.will_exhaust_before_reset = false;
    } else {
        let (burn_5h, eta_5h) =
            calc_window_burn(true, cur_fh_hi, Some(FIVE_HOUR_MAX_RESET_WINDOW_SEC));
        pool.burn_pct_per_hour = burn_5h;
        pool.eta_exhaust_sec = eta_5h;
        pool.will_exhaust_before_reset = match (eta_5h, fh_reset_in) {
            (Some(eta), Some(rst)) => {
                rst > 0 && (rst as f64) <= FIVE_HOUR_MAX_RESET_WINDOW_SEC && eta < rst
            }
            _ => false,
        };
    }

    let (burn_wk, eta_wk) = calc_window_burn(false, cur_wk_hi, None);
    pool.weekly_burn_pct_per_hour = burn_wk;
    pool.weekly_eta_exhaust_sec = eta_wk;

    let mut wk_pace: Option<f64> = None;
    if let (Some(wk_hi), Some(wk_rst)) = (cur_wk_hi, wk_reset_in) {
        let wk_rem = (wk_rst as f64).clamp(0.0, 7.0 * 86400.0);
        let elapsed = (7.0 * 86400.0 - wk_rem).max(0.0);
        if elapsed >= 1800.0 && wk_hi < 99.5 {
            let used_frac = ((100.0 - wk_hi) / 100.0).max(0.0);
            let time_frac = elapsed / (7.0 * 86400.0);
            if time_frac > 0.0 {
                wk_pace = Some(round_n(used_frac / time_frac, 2));
            }
        } else if let Some(bw) = burn_wk {
            if bw > 0.0 {
                // Consistent dimension with post-30m cumulative ratio: current burn rate / 168h even pace (0.595%/h)
                wk_pace = Some(round_n(bw / (100.0 / 168.0), 2));
            }
        }
    }
    pool.weekly_pace_ratio = wk_pace;
}

fn classify_model_pool(label: &str, model_id: &str) -> &'static str {
    let low = format!("{label} {model_id}").to_ascii_lowercase();
    if low.contains("claude")
        || low.contains("fable")
        || low.contains("opus")
        || low.contains("sonnet")
        || low.contains("gpt")
    {
        "3p"
    } else {
        "gemini"
    }
}

fn sync_account_active_pool(info: &mut AccountQuotaInfo, active_family: &str) {
    info.quota_family = active_family.to_string();
    let (tl, ts) = resolve_tier_display(&info.tier);
    info.tier_label = tl.to_string();
    info.tier_short = ts.to_string();

    let chosen = info
        .pools
        .get(active_family)
        .or_else(|| info.pools.get("gemini"))
        .or_else(|| info.pools.get("3p"))
        .or_else(|| info.pools.values().next())
        .cloned();
    if let Some(p) = chosen {
        if !p.pool_name.is_empty() {
            info.quota_family = p.pool_name.clone();
        }
        info.five_hour_pct = p.five_hour_pct;
        info.weekly_pct = p.weekly_pct;
        info.five_hour_reset_at = p.five_hour_reset_at;
        info.weekly_reset_at = p.weekly_reset_at;
        info.five_hour_reset_in_sec = p.five_hour_reset_in_sec;
        info.weekly_reset_in_sec = p.weekly_reset_in_sec;
        info.burn_pct_per_hour = p.burn_pct_per_hour;
        info.eta_exhaust_sec = p.eta_exhaust_sec;
        info.will_exhaust_before_reset = p.will_exhaust_before_reset;
        info.weekly_pace_ratio = p.weekly_pace_ratio;
    } else {
        info.five_hour_pct = None;
        info.weekly_pct = None;
        info.five_hour_reset_at = None;
        info.weekly_reset_at = None;
        info.five_hour_reset_in_sec = None;
        info.weekly_reset_in_sec = None;
        info.burn_pct_per_hour = None;
        info.eta_exhaust_sec = None;
        info.will_exhaust_before_reset = false;
        info.weekly_pace_ratio = None;
    }
}

fn file_stamp_2(p: &Path) -> FileStamp2 {
    match fs::metadata(p) {
        Ok(st) => {
            let mtime_ns = st
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i128)
                .unwrap_or(0);
            FileStamp2 {
                size: st.len(),
                mtime_ns,
            }
        }
        Err(_) => FileStamp2 {
            size: 0,
            mtime_ns: 0,
        },
    }
}

fn sql_val_to_f64(val: &SqlValue) -> Option<f64> {
    match val {
        SqlValue::Integer(i) => Some(*i as f64),
        SqlValue::Real(f) if f.is_finite() => Some(*f),
        SqlValue::Text(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn sql_val_to_json(val: &SqlValue) -> JsonValue {
    match val {
        SqlValue::Null => JsonValue::Null,
        SqlValue::Integer(i) => JsonValue::from(*i),
        SqlValue::Real(f) => {
            if f.is_finite() {
                JsonValue::from(*f)
            } else {
                JsonValue::Null
            }
        }
        SqlValue::Text(s) => JsonValue::String(s.clone()),
        SqlValue::Blob(b) => JsonValue::String(String::from_utf8_lossy(b).into_owned()),
    }
}

fn sql_val_to_string(val: &SqlValue) -> String {
    match val {
        SqlValue::Null => String::new(),
        SqlValue::Integer(i) => i.to_string(),
        SqlValue::Real(f) => f.to_string(),
        SqlValue::Text(s) => s.clone(),
        SqlValue::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

pub struct QuotaPoller {
    daemon_dir: PathBuf,
    cockpit_quota_db: PathBuf,

    account_cache: AccountQuotaInfo,
    last_account_poll: f64,
    last_account_rpc_ok_ts: f64,
    account_rpc_fail_count: usize,
    any_hub_pid_alive: bool,

    active_hub_pid: u32,
    active_hub_port: u16,
    active_hub_token: String,
    active_hub_creation_ft: u64,

    last_weekly_email: String,
    last_weekly_poll_ts: f64,
    last_weekly_ok_ts: f64,
    last_weekly_pools: HashMap<String, CachedWeeklyPool>,

    last_titles_poll_ts: f64,
    hub_titles: Arc<HashMap<String, String>>,
    hub_titles_order: VecDeque<String>,

    model_enum_map: HashMap<String, String>,
    model_enum_order: VecDeque<String>,
    model_enum_map_version: u64,

    quota_sample_rings: HashMap<(String, String), VecDeque<QuotaSample>>,
    quota_ring_order: VecDeque<(String, String)>,

    cockpit_weekly_cache_key: Option<CockpitCacheKey>,
    cockpit_weekly_cache_rows: HashMap<String, CockpitMetricRow>,
}

impl QuotaPoller {
    pub fn new(daemon_dir: PathBuf, cockpit_quota_db: PathBuf) -> Self {
        Self {
            daemon_dir,
            cockpit_quota_db,
            account_cache: AccountQuotaInfo::default(),
            last_account_poll: 0.0,
            last_account_rpc_ok_ts: 0.0,
            account_rpc_fail_count: 0,
            any_hub_pid_alive: false,
            active_hub_pid: 0,
            active_hub_port: 0,
            active_hub_token: String::new(),
            active_hub_creation_ft: 0,
            last_weekly_email: String::new(),
            last_weekly_poll_ts: 0.0,
            last_weekly_ok_ts: 0.0,
            last_weekly_pools: HashMap::new(),
            last_titles_poll_ts: 0.0,
            hub_titles: Arc::new(HashMap::new()),
            hub_titles_order: VecDeque::new(),
            model_enum_map: HashMap::new(),
            model_enum_order: VecDeque::new(),
            model_enum_map_version: 0,
            quota_sample_rings: HashMap::new(),
            quota_ring_order: VecDeque::new(),
            cockpit_weekly_cache_key: None,
            cockpit_weekly_cache_rows: HashMap::new(),
        }
    }

    pub fn active_hub_port(&self) -> u16 {
        self.active_hub_port
    }

    pub fn model_enum_map_version(&self) -> u64 {
        self.model_enum_map_version
    }

    pub fn is_cached_hub_still_same_process(&self) -> bool {
        let pid = self.active_hub_pid;
        if pid == 0 {
            return false;
        }
        let (alive, _exe, cft) = inspect_windows_pid(pid);
        if !alive {
            return false;
        }
        if self.active_hub_creation_ft > 0 {
            return cft > 0 && cft == self.active_hub_creation_ft;
        }
        true
    }

    /// Lightweight <3ms check of the cached Hub's current masked email without full hub scan.
    pub fn probe_active_hub_account_fast(&self) -> Option<String> {
        if self.active_hub_port == 0
            || self.active_hub_token.is_empty()
            || !self.is_cached_hub_still_same_process()
        {
            return None;
        }
        let body = localhost_rpc_post(
            self.active_hub_port,
            RPC_GET_USER_STATUS,
            &self.active_hub_token,
            800,
        )
        .ok()?;
        let payload: JsonValue = serde_json::from_str(&body).ok()?;
        let email = payload
            .get("userStatus")
            .and_then(|u| u.get("email"))
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        if email.is_empty() {
            None
        } else {
            Some(short_email_label(email))
        }
    }

    /// Unified account/quota poll returning a named [`QuotaPollResult`].
    pub fn poll(
        &mut self,
        now_ts: f64,
        force: bool,
        active_family: &str,
    ) -> QuotaPollResult {
        let fam = if active_family.eq_ignore_ascii_case("3p") {
            "3p"
        } else {
            "gemini"
        };

        let hub_dropped = (self.account_cache.online || self.any_hub_pid_alive)
            && self.active_hub_pid > 0
            && !self.is_cached_hub_still_same_process();

        let need_poll = force
            || hub_dropped
            || self.last_account_poll <= 0.0
            || (now_ts - self.last_account_poll) >= 5.0;

        if need_poll {
            self.refresh_account_cache(now_ts, fam);
        } else if self.account_cache.online {
            let mut cached = self.account_cache.clone();
            if !cached.pools.is_empty() {
                self.record_and_compute_quota_velocity(&mut cached, now_ts, false);
                sync_account_active_pool(&mut cached, fam);
            } else {
                let (tl, ts) = resolve_tier_display(&cached.tier);
                cached.tier_label = tl.to_string();
                cached.tier_short = ts.to_string();
                cached.quota_family = fam.to_string();
            }
            self.account_cache = cached;
        }

        let hub_alive = self.account_cache.online || self.any_hub_pid_alive;
        QuotaPollResult {
            account: self.account_cache.clone(),
            hub_pid_alive: hub_alive,
            model_enum_map: self.model_enum_map.clone(),
            hub_titles: Arc::clone(&self.hub_titles),
        }
    }

    fn refresh_account_cache(&mut self, now_ts: f64, active_family: &str) {
        let (probed, any_alive) = self.poll_account_and_quota(now_ts, active_family);
        self.last_account_poll = now_ts;

        if probed.online {
            self.account_cache = probed;
            self.account_rpc_fail_count = 0;
            self.last_account_rpc_ok_ts = now_ts;
            self.any_hub_pid_alive = true;
            return;
        }

        if !any_alive {
            // Zero-debounce immediate offline transition when no alive Antigravity Hub exists
            self.active_hub_pid = 0;
            self.active_hub_port = 0;
            self.active_hub_token.clear();
            self.active_hub_creation_ft = 0;
            self.last_weekly_email.clear();
            self.last_weekly_poll_ts = 0.0;
            self.last_weekly_ok_ts = 0.0;
            self.last_weekly_pools.clear();
            self.any_hub_pid_alive = false;
            self.account_rpc_fail_count = 0;
            self.account_cache = AccountQuotaInfo {
                quota_family: active_family.to_string(),
                online: false,
                ..Default::default()
            };
            return;
        }

        // Live Hub PID detected: protect cached weekly data & debounce transient RPC blips
        let cached_hub_dead =
            self.active_hub_pid > 0 && !self.is_cached_hub_still_same_process();
        if cached_hub_dead {
            self.active_hub_pid = 0;
            self.active_hub_port = 0;
            self.active_hub_token.clear();
            self.active_hub_creation_ft = 0;
        }
        self.any_hub_pid_alive = true;
        self.account_rpc_fail_count += 1;

        let within_grace = !cached_hub_dead
            && self.account_cache.online
            && self.last_account_rpc_ok_ts > 0.0
            && self.account_rpc_fail_count < 3
            && (now_ts - self.last_account_rpc_ok_ts) < 15.0;

        if within_grace {
            if self.account_cache.quota_family != active_family {
                if !self.account_cache.pools.is_empty() {
                    sync_account_active_pool(&mut self.account_cache, active_family);
                } else {
                    self.account_cache.quota_family = active_family.to_string();
                }
            }
        } else {
            self.account_cache = AccountQuotaInfo {
                quota_family: active_family.to_string(),
                online: false,
                ..Default::default()
            };
        }
    }

    fn insert_model_enum_lru(&mut self, key: String, label: String) {
        if self.model_enum_map.get(&key).map(String::as_str) != Some(label.as_str()) {
            self.model_enum_map_version = self.model_enum_map_version.wrapping_add(1);
        }
        self.model_enum_map.insert(key.clone(), label);
        if let Some(pos) = self.model_enum_order.iter().position(|k| k == &key) {
            self.model_enum_order.remove(pos);
        }
        self.model_enum_order.push_back(key);
        while self.model_enum_map.len() > MAX_MODEL_ENUM_CACHE {
            if let Some(oldest) = self.model_enum_order.pop_front() {
                self.model_enum_map.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn touch_ring_lru(&mut self, rkey: &(String, String)) {
        if let Some(pos) = self.quota_ring_order.iter().position(|k| k == rkey) {
            self.quota_ring_order.remove(pos);
        }
        self.quota_ring_order.push_back(rkey.clone());
        while self.quota_sample_rings.len() > MAX_RING_KEYS {
            if let Some(oldest) = self.quota_ring_order.pop_front() {
                self.quota_sample_rings.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn record_and_compute_quota_velocity(
        &mut self,
        info: &mut AccountQuotaInfo,
        now_ts: f64,
        record_sample: bool,
    ) {
        let acct_low = if info.online {
            info.short_label.trim().to_ascii_lowercase()
        } else {
            String::new()
        };
        let valid_acct = !acct_low.is_empty()
            && !matches!(acct_low.as_str(), "离线" | "离***" | "offline" | "unknown");

        let pool_names: Vec<String> = info.pools.keys().cloned().collect();
        for pname in pool_names {
            let Some(pool) = info.pools.get_mut(&pname) else {
                continue;
            };
            let mut samples_vec: Vec<QuotaSample> = Vec::new();
            if valid_acct {
                let rkey = (acct_low.clone(), pname.clone());
                self.quota_sample_rings
                    .entry(rkey.clone())
                    .or_insert_with(|| VecDeque::with_capacity(MAX_RING_SAMPLES));
                self.touch_ring_lru(&rkey);

                if let Some(ring) = self.quota_sample_rings.get_mut(&rkey) {
                    if record_sample {
                        let fh_clamped = is_reset_beyond_five_hour_window(
                            pool.five_hour_reset_at.as_deref(),
                            now_ts,
                        );
                        let fh_hi = if fh_clamped {
                            None
                        } else {
                            pool.five_hour_fraction
                                .map(|f| round_n(f * 100.0, 6))
                                .or(pool.five_hour_pct)
                        };
                        let wk_hi = pool
                            .weekly_fraction
                            .map(|f| round_n(f * 100.0, 6))
                            .or(pool.weekly_pct);
                        let fh_rst = if fh_clamped {
                            String::new()
                        } else {
                            pool.five_hour_reset_at.clone().unwrap_or_default()
                        };
                        let wk_rst = pool.weekly_reset_at.clone().unwrap_or_default();

                        if fh_hi.is_some() || wk_hi.is_some() {
                            let should_add = match ring.back() {
                                None => true,
                                Some(last) => {
                                    if now_ts >= last.ts {
                                        (now_ts - last.ts) >= 15.0
                                            || fh_hi.map_or(false, |v| {
                                                last.five_hour_pct
                                                    .map_or(true, |lv| (v - lv).abs() >= 0.005)
                                            })
                                            || wk_hi.map_or(false, |v| {
                                                last.weekly_pct
                                                    .map_or(true, |lv| (v - lv).abs() >= 0.005)
                                            })
                                            || (!fh_rst.is_empty() && fh_rst != last.five_hour_reset)
                                            || (!wk_rst.is_empty() && wk_rst != last.weekly_reset)
                                    } else {
                                        false
                                    }
                                }
                            };
                            if should_add {
                                if ring.len() >= MAX_RING_SAMPLES {
                                    ring.pop_front();
                                }
                                ring.push_back(QuotaSample {
                                    ts: now_ts,
                                    five_hour_pct: fh_hi,
                                    weekly_pct: wk_hi,
                                    five_hour_reset: fh_rst,
                                    weekly_reset: wk_rst,
                                });
                            }
                        }
                    }
                    samples_vec = ring.iter().cloned().collect();
                }
            }
            compute_quota_pool_velocity(pool, &samples_vec, now_ts);
        }
    }

    /// Lazily fetch live Hub trajectory titles only when summaries.db and annotations miss.
    pub fn ensure_hub_titles(&mut self, now_ts: f64) -> Arc<HashMap<String, String>> {
        if self.active_hub_port > 0
            && !self.active_hub_token.is_empty()
            && (self.last_titles_poll_ts == 0.0 || (now_ts - self.last_titles_poll_ts) >= 15.0)
        {
            let port = self.active_hub_port;
            let token = self.active_hub_token.clone();
            self.poll_hub_titles(port, &token);
            self.last_titles_poll_ts = now_ts;
        }
        Arc::clone(&self.hub_titles)
    }

    fn poll_hub_titles(&mut self, port: u16, token: &str) {
        #[derive(serde::Deserialize)]
        struct TrajEntryMin {
            #[serde(default)]
            summary: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct TrajRespMin {
            #[serde(rename = "trajectorySummaries", default)]
            trajectory_summaries: HashMap<String, TrajEntryMin>,
        }
        let Ok(body) = localhost_rpc_post(port, RPC_GET_ALL_TRAJECTORIES, token, 1200) else {
            return;
        };
        let Ok(data) = serde_json::from_str::<TrajRespMin>(&body) else {
            return;
        };
        drop(body);
        let titles_map = Arc::make_mut(&mut self.hub_titles);
        for (cid, entry) in data.trajectory_summaries {
            let Some(summary) = entry
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let is_new = !titles_map.contains_key(&cid);
            titles_map.insert(cid.clone(), summary.to_string());
            if is_new {
                self.hub_titles_order.push_back(cid);
                while self.hub_titles_order.len() > MAX_HUB_TITLES_CACHE {
                    if let Some(old_cid) = self.hub_titles_order.pop_front() {
                        titles_map.remove(&old_cid);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_hub_endpoint(
        &mut self,
        pid: u32,
        port: u16,
        token: &str,
        _now_ts: f64,
        active_family: &str,
        prev_active_pid: u32,
        prev_active_cft: u64,
        allow_alive_fallback: bool,
        timeout_ms: u32,
        probed_endpoints: &mut HashSet<(u32, u16, String)>,
        http_probes_used: &mut usize,
        any_hub_pid_alive: &mut bool,
        info: &mut AccountQuotaInfo,
        live_email: &mut String,
    ) -> bool {
        if port < 1 || token.is_empty() || token.contains('\r') || token.contains('\n') {
            return false;
        }
        let ep = (pid, port, token.to_string());
        if !probed_endpoints.insert(ep) {
            return false;
        }
        *http_probes_used += 1;

        let body = match localhost_rpc_post(port, RPC_GET_USER_STATUS, token, timeout_ms) {
            Ok(b) => b,
            Err(_) => {
                if allow_alive_fallback
                    && !*any_hub_pid_alive
                    && is_hub_language_server_pid(pid, prev_active_pid, prev_active_cft)
                {
                    *any_hub_pid_alive = true;
                }
                return false;
            }
        };

        let Ok(payload) = serde_json::from_str::<JsonValue>(&body) else {
            if allow_alive_fallback
                && !*any_hub_pid_alive
                && is_hub_language_server_pid(pid, prev_active_pid, prev_active_cft)
            {
                *any_hub_pid_alive = true;
            }
            return false;
        };
        if !payload.is_object() {
            return false;
        }

        let status = payload
            .get("userStatus")
            .and_then(JsonValue::as_object);

        let email = status
            .and_then(|s| s.get("email"))
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();
        *live_email = email.clone();

        info.email_masked = mask_email(&email);
        info.short_label = short_email_label(&email);
        info.raw_email_lower = email.to_ascii_lowercase();
        info.tier = status
            .and_then(|s| s.get("userTier"))
            .and_then(|t| t.get("id"))
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();
        let (tl, ts) = resolve_tier_display(&info.tier);
        info.tier_label = tl.to_string();
        info.tier_short = ts.to_string();

        let plan_info = status
            .and_then(|s| s.get("planStatus"))
            .and_then(|p| p.get("planInfo"))
            .and_then(JsonValue::as_object);
        let plan_name = plan_info
            .and_then(|p| p.get("planName"))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .unwrap_or("");
        let teams_tier = plan_info
            .and_then(|p| p.get("teamsTier"))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .unwrap_or("");
        info.plan_status = if !plan_name.is_empty()
            && !teams_tier.is_empty()
            && !plan_name
                .to_ascii_lowercase()
                .contains(&teams_tier.to_ascii_lowercase())
        {
            format!("{plan_name} ({teams_tier})")
        } else if !plan_name.is_empty() {
            plan_name.to_string()
        } else {
            teams_tier.to_string()
        };

        info.online = true;
        *any_hub_pid_alive = true;
        self.active_hub_pid = pid;
        self.active_hub_port = port;
        self.active_hub_token = token.to_string();
        self.active_hub_creation_ft = get_windows_pid_creation_ft(pid);

        let mut pools: HashMap<String, QuotaPoolInfo> = HashMap::new();
        if let Some(configs) = status
            .and_then(|s| s.get("cascadeModelConfigData"))
            .and_then(|c| c.get("clientModelConfigs"))
            .and_then(JsonValue::as_array)
        {
            for cfg in configs {
                let Some(cfg_obj) = cfg.as_object() else {
                    continue;
                };
                let lbl = cfg_obj
                    .get("label")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                let mid = cfg_obj
                    .get("modelOrAlias")
                    .and_then(|m| m.get("model"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                if !mid.is_empty() && !lbl.is_empty() {
                    self.insert_model_enum_lru(
                        mid.trim().to_ascii_uppercase(),
                        lbl.trim().to_string(),
                    );
                }
                let Some(qinfo) = cfg_obj.get("quotaInfo").and_then(JsonValue::as_object) else {
                    continue;
                };
                let frac_val = qinfo.get("remainingFraction");
                let reset_raw = qinfo.get("resetTime");
                if frac_val.map_or(true, JsonValue::is_null)
                    && reset_raw.map_or(true, |v| v.is_null() || v.as_str() == Some(""))
                {
                    continue;
                }
                let pool_name = classify_model_pool(lbl, mid).to_string();
                let pool = pools
                    .entry(pool_name.clone())
                    .or_insert_with(|| QuotaPoolInfo {
                        pool_name,
                        ..Default::default()
                    });
                pool.model_count += 1;
                let norm_reset = reset_raw.and_then(normalize_reset_time);

                let parsed_frac = frac_val
                    .filter(|v| !v.is_boolean())
                    .and_then(|v| {
                        v.as_f64().or_else(|| {
                            v.as_str().and_then(|s| s.trim().parse::<f64>().ok())
                        })
                    })
                    .filter(|f| f.is_finite());

                if let Some(raw_f) = parsed_frac {
                    let fval = round_n(raw_f.clamp(0.0, 1.0), 8);
                    let pct_val = round_n(fval * 100.0, 2);
                    match pool.five_hour_fraction {
                        None => {
                            pool.five_hour_fraction = Some(fval);
                            pool.five_hour_pct = Some(pct_val);
                            if let Some(nr) = norm_reset {
                                pool.five_hour_reset_at = Some(nr);
                            }
                        }
                        Some(cur_f) if fval < cur_f => {
                            pool.five_hour_fraction = Some(fval);
                            pool.five_hour_pct = Some(pct_val);
                            // Always replace with the winning (lowest) model's own reset time so another model's
                            // <6h resetTime never leaks onto a weekly-clamped model and breaks clamping detection.
                            pool.five_hour_reset_at = norm_reset;
                        }
                        Some(cur_f) if (fval - cur_f).abs() == 0.0 => {
                            if let Some(nr) = norm_reset {
                                match pool.five_hour_reset_at.as_deref() {
                                    None => pool.five_hour_reset_at = Some(nr),
                                    Some(cur_iso) => {
                                        let cur_rts = parse_iso_timestamp(cur_iso);
                                        let new_rts = parse_iso_timestamp(&nr);
                                        if let Some(nt) = new_rts {
                                            if cur_rts.map_or(true, |ct| nt < ct) {
                                                pool.five_hour_reset_at = Some(nr);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                } else if pool.five_hour_reset_at.is_none() {
                    if let Some(nr) = norm_reset {
                        pool.five_hour_reset_at = Some(nr);
                    }
                }
            }
        }

        info.pools = pools;
        sync_account_active_pool(info, active_family);

        let email_changed = !live_email.eq_ignore_ascii_case(&self.last_weekly_email);
        if email_changed {
            self.last_titles_poll_ts = 0.0;
            Arc::make_mut(&mut self.hub_titles).clear();
            self.hub_titles_order.clear();
        }
        true
    }

    fn poll_account_and_quota(
        &mut self,
        now_ts: f64,
        active_family: &str,
    ) -> (AccountQuotaInfo, bool) {
        let mut info = AccountQuotaInfo {
            quota_family: active_family.to_string(),
            ..Default::default()
        };
        let mut live_email = String::new();
        let prev_active_pid = self.active_hub_pid;
        let prev_active_port = self.active_hub_port;
        let prev_active_token = self.active_hub_token.clone();
        let prev_active_cft = self.active_hub_creation_ft;

        let mut any_hub_pid_alive = false;
        let mut http_probes_used = 0usize;
        let mut probed_endpoints: HashSet<(u32, u16, String)> = HashSet::new();

        // 1. Fast path: probe cached active Hub first if still the exact same live process
        if prev_active_pid > 0
            && prev_active_port > 0
            && !prev_active_token.is_empty()
            && self.is_cached_hub_still_same_process()
        {
            self.try_hub_endpoint(
                prev_active_pid,
                prev_active_port,
                &prev_active_token,
                now_ts,
                active_family,
                prev_active_pid,
                prev_active_cft,
                true,
                1500,
                &mut probed_endpoints,
                &mut http_probes_used,
                &mut any_hub_pid_alive,
                &mut info,
                &mut live_email,
            );
        }

        // 2. Full scan of daemon_dir/hub_*.json sorted by mtime desc (bounded by MAX_HTTP_PROBES)
        if !info.online && self.daemon_dir.is_dir() {
            let mut hub_entries: Vec<(i128, PathBuf)> = Vec::new();
            if let Ok(read_dir) = fs::read_dir(&self.daemon_dir) {
                for entry in read_dir.flatten() {
                    let hp = entry.path();
                    let Some(fname) = hp.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if !fname.starts_with("hub_") || !fname.ends_with(".json") {
                        continue;
                    }
                    if let Ok(st) = fs::metadata(&hp) {
                        let mtime_ns = st
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos() as i128)
                            .unwrap_or(0);
                        hub_entries.push((mtime_ns, hp));
                    }
                }
            }
            hub_entries.sort_by(|a, b| b.0.cmp(&a.0));

            let my_pid = std::process::id();
            let mut fallback_alive_hubs: Vec<(u32, u16, String)> = Vec::new();

            for (_mtime, hp) in hub_entries {
                let Ok(text) = fs::read_to_string(&hp) else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<JsonValue>(&text) else {
                    continue;
                };
                let Some(hub) = val.as_object() else {
                    continue;
                };
                let pid = hub
                    .get("pid")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let port = hub
                    .get("httpPort")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u16::try_from(v).ok())
                    .unwrap_or(0);
                let token = hub
                    .get("csrfToken")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                if pid == 0 || port < 1 || token.is_empty() {
                    continue;
                }

                let (pid_alive, exe_name, creation_ft) = inspect_windows_pid(pid);
                if !pid_alive {
                    continue;
                }
                let is_ls_proc = (!exe_name.is_empty()
                    && (exe_name.contains("language_server")
                        || exe_name == "antigravity.exe"
                        || exe_name == "antigravity"))
                    || (prev_active_pid > 0
                        && pid == prev_active_pid
                        && ((prev_active_cft > 0
                            && creation_ft > 0
                            && creation_ft == prev_active_cft)
                            || (prev_active_cft == 0 && exe_name.is_empty())));
                let allow_fallback_probe = !is_ls_proc && (pid == my_pid || exe_name.is_empty());

                if is_ls_proc {
                    any_hub_pid_alive = true;
                    if http_probes_used < MAX_HTTP_PROBES {
                        if self.try_hub_endpoint(
                            pid,
                            port,
                            &token,
                            now_ts,
                            active_family,
                            prev_active_pid,
                            prev_active_cft,
                            true,
                            1500,
                            &mut probed_endpoints,
                            &mut http_probes_used,
                            &mut any_hub_pid_alive,
                            &mut info,
                            &mut live_email,
                        ) {
                            break;
                        }
                    } else {
                        break;
                    }
                } else if allow_fallback_probe && fallback_alive_hubs.len() < MAX_HTTP_PROBES {
                    fallback_alive_hubs.push((pid, port, token));
                }
            }

            // 3. Short fallback HTTP probe only for same-PID test servers or access-denied unnamed PIDs
            if !info.online {
                for (pid, port, token) in fallback_alive_hubs {
                    if http_probes_used >= MAX_HTTP_PROBES {
                        break;
                    }
                    if self.try_hub_endpoint(
                        pid,
                        port,
                        &token,
                        now_ts,
                        active_family,
                        prev_active_pid,
                        prev_active_cft,
                        false,
                        250,
                        &mut probed_endpoints,
                        &mut http_probes_used,
                        &mut any_hub_pid_alive,
                        &mut info,
                        &mut live_email,
                    ) {
                        break;
                    }
                }
            }
        }

        // 4. Enrich weekly quota: native RetrieveUserQuotaSummary first, Cockpit read-only SQLite fallback
        if info.online && !live_email.is_empty() {
            let email_low = live_email.to_ascii_lowercase();
            let same_email = email_low == self.last_weekly_email.to_ascii_lowercase();

            let is_weekly_clamped_hint = info
                .pools
                .values()
                .any(|pl| is_reset_beyond_five_hour_window(pl.five_hour_reset_at.as_deref(), now_ts))
                || (same_email
                    && self.last_weekly_pools.values().any(|ct| {
                        matches!((ct.weekly_pct, ct.five_hour_pct), (Some(w), Some(f)) if w + 1.0 < f)
                    }));
            let summary_refresh_interval = if is_weekly_clamped_hint { 10.0 } else { 30.0 };

            let mut has_expired_cached_reset = false;
            if same_email && !self.last_weekly_pools.is_empty() {
                'outer: for ct in self.last_weekly_pools.values() {
                    for r_iso in [ct.weekly_reset_at.as_deref(), ct.five_hour_reset_at.as_deref()] {
                        if let Some(iso) = r_iso {
                            if let Some(r_ts) = parse_iso_timestamp(iso) {
                                if r_ts <= now_ts {
                                    has_expired_cached_reset = true;
                                    break 'outer;
                                }
                            }
                        }
                    }
                }
            }

            let need_summary_refresh = !same_email
                || has_expired_cached_reset
                || (now_ts - self.last_weekly_poll_ts) >= summary_refresh_interval;
            let mut use_cached_overlay = !need_summary_refresh;

            if need_summary_refresh {
                let mut got_live_weekly = false;
                let mut got_cockpit_weekly = false;
                if self.active_hub_port > 0 && !self.active_hub_token.is_empty() {
                    got_live_weekly = self.poll_live_quota_summary(
                        self.active_hub_port,
                        &self.active_hub_token.clone(),
                        &mut info,
                        now_ts,
                    );
                }
                if !got_live_weekly && self.cockpit_quota_db.is_file() {
                    got_cockpit_weekly =
                        self.enrich_weekly_from_cockpit(&mut info, &live_email, now_ts);
                }

                if got_live_weekly || got_cockpit_weekly {
                    self.last_weekly_email = email_low;
                    self.last_weekly_poll_ts = now_ts;
                    self.last_weekly_ok_ts = now_ts;
                    self.last_weekly_pools = info
                        .pools
                        .iter()
                        .map(|(pn, pl)| {
                            (
                                pn.clone(),
                                CachedWeeklyPool {
                                    weekly_pct: pl.weekly_pct,
                                    weekly_reset_at: pl.weekly_reset_at.clone(),
                                    five_hour_pct: pl.five_hour_pct,
                                    five_hour_reset_at: pl.five_hour_reset_at.clone(),
                                    weekly_fraction: pl.weekly_fraction,
                                    five_hour_fraction: pl.five_hour_fraction,
                                },
                            )
                        })
                        .collect();
                } else {
                    if same_email
                        && !self.last_weekly_pools.is_empty()
                        && self.last_weekly_ok_ts > 0.0
                        && (now_ts - self.last_weekly_ok_ts) <= 120.0
                    {
                        use_cached_overlay = true;
                    } else {
                        self.last_weekly_email = email_low;
                        self.last_weekly_pools.clear();
                        self.last_weekly_ok_ts = 0.0;
                    }
                    self.last_weekly_poll_ts = now_ts - summary_refresh_interval + 5.0;
                }
            }

            if use_cached_overlay {
                for (pn, ct) in &self.last_weekly_pools {
                    let fh_rst_expired = ct
                        .five_hour_reset_at
                        .as_deref()
                        .and_then(parse_iso_timestamp)
                        .map_or(false, |ts| ts <= now_ts);
                    let eff_fh_pct = if fh_rst_expired { None } else { ct.five_hour_pct };
                    let eff_fh_frac = if fh_rst_expired {
                        None
                    } else {
                        ct.five_hour_fraction
                    };
                    let eff_fh_rst = if fh_rst_expired {
                        None
                    } else {
                        ct.five_hour_reset_at.clone()
                    };

                    if !info.pools.contains_key(pn)
                        && (ct.weekly_pct.is_some() || eff_fh_pct.is_some())
                    {
                        info.pools.insert(
                            pn.clone(),
                            QuotaPoolInfo {
                                pool_name: pn.clone(),
                                ..Default::default()
                            },
                        );
                    }
                    if let Some(pool) = info.pools.get_mut(pn) {
                        if let Some(wp) = ct.weekly_pct {
                            pool.weekly_pct = Some(wp);
                        }
                        if pool.weekly_fraction.is_none() {
                            if let Some(wf) = ct.weekly_fraction {
                                pool.weekly_fraction = Some(wf);
                            }
                        }
                        if let Some(ref wr) = ct.weekly_reset_at {
                            pool.weekly_reset_at = Some(wr.clone());
                        }
                        let clamped_5h = is_five_hour_clamped_by_weekly(
                            pool,
                            now_ts,
                            eff_fh_pct,
                            eff_fh_rst.as_deref(),
                        );
                        if clamped_5h {
                            if let Some(fp) = eff_fh_pct {
                                pool.five_hour_pct = Some(fp);
                                pool.five_hour_fraction = eff_fh_frac;
                                if let Some(fr) = eff_fh_rst {
                                    pool.five_hour_reset_at = Some(fr);
                                } else if is_reset_beyond_five_hour_window(
                                    pool.five_hour_reset_at.as_deref(),
                                    now_ts,
                                ) || is_reset_matching_weekly(
                                    pool.five_hour_reset_at.as_deref(),
                                    pool.weekly_reset_at.as_deref(),
                                ) {
                                    pool.five_hour_reset_at = None;
                                }
                            }
                        } else {
                            if pool.five_hour_pct.is_none() {
                                if let Some(fp) = eff_fh_pct {
                                    pool.five_hour_pct = Some(fp);
                                }
                            }
                            if pool.five_hour_fraction.is_none() {
                                if let Some(ff) = eff_fh_frac {
                                    pool.five_hour_fraction = Some(ff);
                                }
                            }
                            if pool.five_hour_reset_at.is_none() {
                                if let Some(fr) = eff_fh_rst {
                                    pool.five_hour_reset_at = Some(fr);
                                }
                            }
                        }
                    }
                }
            }

            self.record_and_compute_quota_velocity(&mut info, now_ts, true);
            sync_account_active_pool(&mut info, active_family);
        } else if info.online && !info.pools.is_empty() {
            self.record_and_compute_quota_velocity(&mut info, now_ts, true);
            sync_account_active_pool(&mut info, active_family);
        }

        let any_alive = info.online || any_hub_pid_alive;
        (info, any_alive)
    }

    fn poll_live_quota_summary(
        &self,
        port: u16,
        token: &str,
        info: &mut AccountQuotaInfo,
        now_ts: f64,
    ) -> bool {
        let Ok(body) = localhost_rpc_post(port, RPC_RETRIEVE_QUOTA_SUMMARY, token, 1500) else {
            return false;
        };
        let Ok(payload) = serde_json::from_str::<JsonValue>(&body) else {
            return false;
        };
        let root = payload
            .get("response")
            .filter(|v| v.is_object())
            .unwrap_or(&payload);
        let Some(groups) = root.get("groups").and_then(JsonValue::as_array) else {
            return false;
        };

        let mut parsed_weekly: HashMap<String, (Option<f64>, Option<f64>, Option<String>)> =
            HashMap::new();
        let mut parsed_5h: HashMap<String, (Option<f64>, Option<f64>, Option<String>)> =
            HashMap::new();

        for grp in groups {
            let Some(grp_obj) = grp.as_object() else {
                continue;
            };
            let g_name = grp_obj
                .get("displayName")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let Some(buckets) = grp_obj.get("buckets").and_then(JsonValue::as_array) else {
                continue;
            };
            for bkt in buckets {
                let Some(bkt_obj) = bkt.as_object() else {
                    continue;
                };
                let bid = bkt_obj
                    .get("bucketId")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let win = bkt_obj
                    .get("window")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let pool_name = if bid.contains("gemini") || g_name.contains("gemini") {
                    "gemini"
                } else if bid.contains("3p") || g_name.contains("claude") || g_name.contains("gpt")
                {
                    "3p"
                } else {
                    continue;
                };
                let is_weekly = win == "weekly" || bid.contains("weekly");
                let is_5h = win == "5h" || bid.contains("5h");
                if !is_weekly && !is_5h {
                    continue;
                }
                let mut frac_val: Option<f64> = None;
                let mut pct_val: Option<f64> = None;
                if let Some(frac) = bkt_obj.get("remainingFraction") {
                    if !frac.is_boolean() {
                        let parsed = frac.as_f64().or_else(|| {
                            frac.as_str().and_then(|s| s.trim().parse::<f64>().ok())
                        });
                        if let Some(fval) = parsed.filter(|f| f.is_finite()) {
                            let fv = round_n(fval.clamp(0.0, 1.0), 8);
                            frac_val = Some(fv);
                            pct_val = Some(round_n(fv * 100.0, 2));
                        }
                    }
                }
                let reset_iso = bkt_obj.get("resetTime").and_then(normalize_reset_time);
                if pct_val.is_none() && reset_iso.is_none() {
                    continue;
                }
                if is_weekly {
                    parsed_weekly.insert(pool_name.to_string(), (pct_val, frac_val, reset_iso));
                } else {
                    parsed_5h.insert(pool_name.to_string(), (pct_val, frac_val, reset_iso));
                }
            }
        }

        // Apply weekly buckets first so 5h clamping checks compare against live weekly buckets
        let mut got_weekly = false;
        for (pool_name, (pct_val, frac_val, reset_iso)) in parsed_weekly {
            let pool = info
                .pools
                .entry(pool_name.clone())
                .or_insert_with(|| QuotaPoolInfo {
                    pool_name,
                    ..Default::default()
                });
            if let Some(pv) = pct_val {
                pool.weekly_pct = Some(pv);
                pool.weekly_fraction = frac_val;
                got_weekly = true;
            }
            if let Some(ri) = reset_iso {
                pool.weekly_reset_at = Some(ri);
            }
        }

        for (pool_name, (pct_val, frac_val, reset_iso)) in parsed_5h {
            let pool = info
                .pools
                .entry(pool_name.clone())
                .or_insert_with(|| QuotaPoolInfo {
                    pool_name,
                    ..Default::default()
                });
            let clamped_5h = is_five_hour_clamped_by_weekly(
                pool,
                now_ts,
                pct_val,
                reset_iso.as_deref(),
            );
            if pool.five_hour_pct.is_none() || clamped_5h {
                if let Some(pv) = pct_val {
                    pool.five_hour_pct = Some(pv);
                    pool.five_hour_fraction = frac_val;
                    if let Some(ri) = reset_iso {
                        pool.five_hour_reset_at = Some(ri);
                    } else if clamped_5h
                        && (is_reset_beyond_five_hour_window(
                            pool.five_hour_reset_at.as_deref(),
                            now_ts,
                        ) || is_reset_matching_weekly(
                            pool.five_hour_reset_at.as_deref(),
                            pool.weekly_reset_at.as_deref(),
                        ))
                    {
                        pool.five_hour_reset_at = None;
                    }
                } else if !clamped_5h && pool.five_hour_reset_at.is_none() {
                    if let Some(ri) = reset_iso {
                        pool.five_hour_reset_at = Some(ri);
                    }
                }
            } else if pool.five_hour_reset_at.is_none() {
                if let Some(ri) = reset_iso {
                    pool.five_hour_reset_at = Some(ri);
                }
            }
        }

        got_weekly
    }

    fn enrich_weekly_from_cockpit(
        &mut self,
        info: &mut AccountQuotaInfo,
        raw_email: &str,
        now_ts: f64,
    ) -> bool {
        let Some(cockpit_dir) = self.cockpit_quota_db.parent() else {
            return false;
        };
        let acc_db = cockpit_dir.join("antigravity_accounts.sqlite");
        let accounts_json = cockpit_dir.join("accounts.json");
        let cockpit_wal = PathBuf::from(format!("{}-wal", self.cockpit_quota_db.display()));
        let acc_wal = PathBuf::from(format!("{}-wal", acc_db.display()));
        let email_low = raw_email.to_ascii_lowercase();

        let cache_key = CockpitCacheKey {
            email_low: email_low.clone(),
            quota_db: file_stamp_2(&self.cockpit_quota_db),
            quota_wal: file_stamp_2(&cockpit_wal),
            acc_db: file_stamp_2(&acc_db),
            acc_wal: file_stamp_2(&acc_wal),
            acc_json: file_stamp_2(&accounts_json),
        };

        let first_rows = if self.cockpit_weekly_cache_key.as_ref() == Some(&cache_key) {
            self.cockpit_weekly_cache_rows.clone()
        } else {
            let mut bound_acc_id = String::new();
            let mut acc_db_err = false;

            // 1. Exact email match in Cockpit's read-only antigravity_accounts.sqlite
            if acc_db.is_file() {
                match open_sqlite_readonly(&acc_db, 300) {
                    Ok(aconn) => {
                        let res: rusqlite::Result<Option<SqlValue>> = aconn
                            .query_row(
                                "SELECT account_id FROM summaries WHERE LOWER(email) = LOWER(?1) LIMIT 1",
                                params![raw_email],
                                |row| row.get::<_, SqlValue>(0),
                            )
                            .optional();
                        match res {
                            Ok(Some(v)) => {
                                let id_str = sql_val_to_string(&v);
                                if !id_str.trim().is_empty() {
                                    bound_acc_id = id_str;
                                }
                            }
                            Ok(None) => {}
                            Err(_) => acc_db_err = true,
                        }
                    }
                    Err(_) => acc_db_err = true,
                }
            }

            // 2. Exact email match in Cockpit accounts.json
            if bound_acc_id.is_empty() && accounts_json.is_file() {
                if let Ok(text) = fs::read_to_string(&accounts_json) {
                    if let Ok(data) = serde_json::from_str::<JsonValue>(&text) {
                        if let Some(arr) = data.get("accounts").and_then(JsonValue::as_array) {
                            for acc in arr {
                                let Some(obj) = acc.as_object() else {
                                    continue;
                                };
                                let em = obj
                                    .get("email")
                                    .and_then(JsonValue::as_str)
                                    .unwrap_or("")
                                    .to_ascii_lowercase();
                                if em == email_low {
                                    let id_s = obj
                                        .get("id")
                                        .or_else(|| obj.get("account_id"))
                                        .and_then(JsonValue::as_str)
                                        .unwrap_or("");
                                    if !id_s.is_empty() {
                                        bound_acc_id = id_s.to_string();
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let mut rows_out: HashMap<String, CockpitMetricRow> = HashMap::new();
            let mut db_ok = !(acc_db_err && bound_acc_id.is_empty());

            // Strict privacy/isolation: NEVER fall back to an unrelated account_id
            if !bound_acc_id.is_empty() {
                match open_sqlite_readonly(&self.cockpit_quota_db, 300) {
                    Ok(conn) => {
                        if let Err(_) = self.query_cockpit_observations(
                            &conn,
                            &bound_acc_id,
                            info,
                            now_ts,
                            &mut rows_out,
                        ) {
                            db_ok = false;
                        }
                    }
                    Err(_) => db_ok = false,
                }
            }

            if db_ok {
                self.cockpit_weekly_cache_key = Some(cache_key);
                self.cockpit_weekly_cache_rows = rows_out.clone();
            }
            rows_out
        };

        let stale_cutoff_sec = now_ts - 7.0 * 86400.0;
        let mut got_weekly_cockpit = false;

        for pool_name in ["gemini", "3p"] {
            for kind in ["weekly", "5h"] {
                let key = format!("{pool_name}-{kind}");
                let Some(row) = first_rows.get(&key) else {
                    continue;
                };
                let obs_sec = if row.observed_at > 1e11 {
                    row.observed_at / 1000.0
                } else {
                    row.observed_at
                };
                if obs_sec > 0.0 && obs_sec < stale_cutoff_sec {
                    continue;
                }
                let raw_pct = row.remaining.clamp(0.0, 100.0);
                let val = round_n(raw_pct, 2);
                let frac_hi = round_n(raw_pct / 100.0, 8);
                let reset_iso = normalize_reset_time(&row.reset_val);

                let pool = info
                    .pools
                    .entry(pool_name.to_string())
                    .or_insert_with(|| QuotaPoolInfo {
                        pool_name: pool_name.to_string(),
                        ..Default::default()
                    });

                if kind == "weekly" {
                    pool.weekly_pct = Some(val);
                    pool.weekly_fraction = Some(frac_hi);
                    got_weekly_cockpit = true;
                    if let Some(ri) = reset_iso {
                        pool.weekly_reset_at = Some(ri);
                    }
                } else {
                    let rst_expired = reset_iso
                        .as_deref()
                        .and_then(parse_iso_timestamp)
                        .map_or(false, |rts| rts <= now_ts);
                    let clamped_5h = is_five_hour_clamped_by_weekly(
                        pool,
                        now_ts,
                        Some(val),
                        if rst_expired { None } else { reset_iso.as_deref() },
                    );
                    if pool.five_hour_pct.is_none() {
                        pool.five_hour_pct = Some(val);
                        pool.five_hour_fraction = Some(frac_hi);
                        if !rst_expired && pool.five_hour_reset_at.is_none() {
                            if let Some(ri) = reset_iso {
                                pool.five_hour_reset_at = Some(ri);
                            }
                        }
                    } else if clamped_5h {
                        if rst_expired
                            || !(obs_sec > 0.0
                                && (now_ts - obs_sec) >= 0.0
                                && (now_ts - obs_sec) <= 1800.0)
                        {
                            continue;
                        }
                        pool.five_hour_pct = Some(val);
                        pool.five_hour_fraction = Some(frac_hi);
                        if let Some(ri) = reset_iso {
                            pool.five_hour_reset_at = Some(ri);
                        } else if is_reset_beyond_five_hour_window(
                            pool.five_hour_reset_at.as_deref(),
                            now_ts,
                        ) || is_reset_matching_weekly(
                            pool.five_hour_reset_at.as_deref(),
                            pool.weekly_reset_at.as_deref(),
                        ) {
                            pool.five_hour_reset_at = None;
                        }
                    } else if !rst_expired && pool.five_hour_reset_at.is_none() {
                        if obs_sec > 0.0 && (now_ts - obs_sec) > 1800.0 {
                            continue;
                        }
                        if let Some(ri) = reset_iso {
                            pool.five_hour_reset_at = Some(ri);
                        }
                    }
                }
            }
        }

        got_weekly_cockpit
    }

    fn query_cockpit_observations(
        &mut self,
        conn: &Connection,
        bound_acc_id: &str,
        info: &AccountQuotaInfo,
        now_ts: f64,
        first_rows: &mut HashMap<String, CockpitMetricRow>,
    ) -> rusqlite::Result<()> {
        let mut cols: HashSet<String> = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(quota_observations)")?;
            let iter = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for c in iter.flatten() {
                cols.insert(c.to_ascii_lowercase());
            }
        }
        if cols.is_empty() {
            return Ok(());
        }
        let has_reset_col = cols.contains("reset_at");
        let has_pk_prefix = cols.contains("platform") && cols.contains("account_created_at");
        let reset_expr = if has_reset_col { "reset_at" } else { "NULL" };
        let metrics_4 = ["gemini-weekly", "gemini-5h", "3p-weekly", "3p-5h"];

        let mut created_vals: Vec<SqlValue> = Vec::new();
        if has_pk_prefix {
            {
                let mut stmt = conn.prepare(
                    "SELECT DISTINCT account_created_at FROM quota_observations \
                     WHERE platform = 'antigravity' AND account_id = ?1",
                )?;
                let iter = stmt.query_map(params![bound_acc_id], |row| row.get::<_, SqlValue>(0))?;
                for v in iter.flatten() {
                    created_vals.push(v);
                }
            }
            let pk_sql = format!(
                "SELECT remaining, observed_at, {reset_expr} FROM quota_observations \
                 WHERE platform = 'antigravity' AND account_id = ?1 AND account_created_at = ?2 AND metric = ?3 \
                 ORDER BY observed_at DESC LIMIT 1"
            );
            let mut stmt = conn.prepare(&pk_sql)?;
            for m_name in metrics_4 {
                let mut best_row: Option<CockpitMetricRow> = None;
                for ca in &created_vals {
                    let row_opt = stmt
                        .query_row(params![bound_acc_id, ca, m_name], |row| {
                            Ok((
                                row.get::<_, SqlValue>(0)?,
                                row.get::<_, SqlValue>(1)?,
                                row.get::<_, SqlValue>(2)?,
                            ))
                        })
                        .optional()?;
                    if let Some((rem_v, obs_v, rst_v)) = row_opt {
                        let Some(rem_f) = sql_val_to_f64(&rem_v) else {
                            continue;
                        };
                        let obs_f = sql_val_to_f64(&obs_v).unwrap_or(0.0);
                        if best_row.as_ref().map_or(true, |b| obs_f > b.observed_at) {
                            best_row = Some(CockpitMetricRow {
                                remaining: rem_f,
                                observed_at: obs_f,
                                reset_val: sql_val_to_json(&rst_v),
                            });
                        }
                    }
                }
                if let Some(br) = best_row {
                    first_rows.insert(m_name.to_string(), br);
                }
            }
        } else {
            // WITHOUT ROWID safe fallback (never touches rowid)
            let sel_sql = format!(
                "SELECT metric, remaining, observed_at, {reset_expr} FROM quota_observations \
                 WHERE account_id = ?1 AND metric IN ('gemini-weekly','gemini-5h','3p-weekly','3p-5h') \
                 ORDER BY observed_at DESC"
            );
            let mut stmt = conn.prepare(&sel_sql)?;
            let mut rows = stmt.query(params![bound_acc_id])?;
            while let Some(row) = rows.next()? {
                let m_name = row.get::<_, String>(0).unwrap_or_default();
                if m_name.is_empty() || first_rows.contains_key(&m_name) {
                    continue;
                }
                let rem_v = row.get::<_, SqlValue>(1)?;
                let Some(rem_f) = sql_val_to_f64(&rem_v) else {
                    continue;
                };
                let obs_f = sql_val_to_f64(&row.get::<_, SqlValue>(2)?).unwrap_or(0.0);
                let rst_v = row.get::<_, SqlValue>(3)?;
                first_rows.insert(
                    m_name,
                    CockpitMetricRow {
                        remaining: rem_f,
                        observed_at: obs_f,
                        reset_val: sql_val_to_json(&rst_v),
                    },
                );
                if first_rows.len() >= 4 {
                    break;
                }
            }
        }

        // Optional read-only 2h velocity ring preheat (reuses the same SQLite connection)
        let acct_low_ph = info.short_label.trim().to_ascii_lowercase();
        let valid_ph = !acct_low_ph.is_empty()
            && !matches!(acct_low_ph.as_str(), "离线" | "离***" | "offline" | "unknown");
        if !valid_ph {
            return Ok(());
        }

        let need_pools: Vec<&str> = ["gemini", "3p"]
            .into_iter()
            .filter(|&pn| {
                let rkey = (acct_low_ph.clone(), pn.to_string());
                match self.quota_sample_rings.get(&rkey) {
                    Some(dq) if dq.len() >= 2 => {
                        (dq.back().unwrap().ts - dq.front().unwrap().ts) < 120.0
                    }
                    _ => true,
                }
            })
            .collect();

        if need_pools.is_empty() {
            return Ok(());
        }

        let cutoff_2h = now_ts - 7200.0;
        let mut raw_preheat: Vec<(String, SqlValue, f64, SqlValue)> = Vec::new();

        if has_pk_prefix {
            let ph_sql = format!(
                "SELECT remaining, observed_at, {reset_expr} FROM quota_observations \
                 WHERE platform = 'antigravity' AND account_id = ?1 AND account_created_at = ?2 AND metric = ?3 \
                 ORDER BY observed_at DESC LIMIT 32"
            );
            let mut stmt = conn.prepare(&ph_sql)?;
            for &pn in &need_pools {
                for kind in ["5h", "weekly"] {
                    let m_name = format!("{pn}-{kind}");
                    for ca in &created_vals {
                        let mut rows = stmt.query(params![bound_acc_id, ca, &m_name])?;
                        while let Some(r) = rows.next()? {
                            let rem_v = r.get::<_, SqlValue>(0)?;
                            let obs_f = sql_val_to_f64(&r.get::<_, SqlValue>(1)?).unwrap_or(0.0);
                            let rst_v = r.get::<_, SqlValue>(2)?;
                            raw_preheat.push((m_name.clone(), rem_v, obs_f, rst_v));
                        }
                    }
                }
            }
        } else {
            let ph_sql = format!(
                "SELECT metric, remaining, observed_at, {reset_expr} FROM quota_observations \
                 WHERE account_id = ?1 AND metric IN ('gemini-weekly','gemini-5h','3p-weekly','3p-5h') \
                 ORDER BY observed_at DESC LIMIT 64"
            );
            let mut stmt = conn.prepare(&ph_sql)?;
            let mut rows = stmt.query(params![bound_acc_id])?;
            while let Some(r) = rows.next()? {
                let m_name = r.get::<_, String>(0).unwrap_or_default();
                let rem_v = r.get::<_, SqlValue>(1)?;
                let obs_f = sql_val_to_f64(&r.get::<_, SqlValue>(2)?).unwrap_or(0.0);
                let rst_v = r.get::<_, SqlValue>(3)?;
                raw_preheat.push((m_name, rem_v, obs_f, rst_v));
            }
        }

        let mut by_pool_ts: HashMap<String, BTreeMap<i64, QuotaSample>> = HashMap::new();
        for (m_name, rem_raw, obs_raw, rst_raw) in raw_preheat {
            let Some((pn, kind)) = m_name.split_once('-') else {
                continue;
            };
            if !need_pools.contains(&pn) || !matches!(kind, "5h" | "weekly") {
                continue;
            }
            let obs_sec = if obs_raw > 1e11 {
                obs_raw / 1000.0
            } else {
                obs_raw
            };
            if !(cutoff_2h..=now_ts + 5.0).contains(&obs_sec) {
                continue;
            }
            let Some(pct_raw) = sql_val_to_f64(&rem_raw) else {
                continue;
            };
            let pct_f = round_n(pct_raw.clamp(0.0, 100.0), 6);
            let rst_iso = normalize_reset_time(&sql_val_to_json(&rst_raw)).unwrap_or_default();
            let ts_bucket = obs_sec.round() as i64;

            let slot = by_pool_ts
                .entry(pn.to_string())
                .or_default()
                .entry(ts_bucket)
                .or_insert_with(|| QuotaSample {
                    ts: obs_sec,
                    five_hour_pct: None,
                    weekly_pct: None,
                    five_hour_reset: String::new(),
                    weekly_reset: String::new(),
                });

            if kind == "5h" {
                if slot.five_hour_pct.is_none() {
                    slot.five_hour_pct = Some(pct_f);
                    if !rst_iso.is_empty() {
                        slot.five_hour_reset = rst_iso;
                    }
                }
            } else if slot.weekly_pct.is_none() {
                slot.weekly_pct = Some(pct_f);
                if !rst_iso.is_empty() {
                    slot.weekly_reset = rst_iso;
                }
            }
        }

        for (pn, ts_map) in by_pool_ts {
            let rkey = (acct_low_ph.clone(), pn);
            self.quota_sample_rings
                .entry(rkey.clone())
                .or_insert_with(|| VecDeque::with_capacity(MAX_RING_SAMPLES));
            self.touch_ring_lru(&rkey);

            if let Some(ring) = self.quota_sample_rings.get_mut(&rkey) {
                let existing_first_ts = ring.front().map_or(f64::INFINITY, |s| s.ts);
                let mut pre_items: Vec<QuotaSample> = ts_map
                    .into_values()
                    .filter(|s| s.ts < existing_first_ts)
                    .collect();
                if pre_items.len() > 32 {
                    pre_items = pre_items.split_off(pre_items.len() - 32);
                }
                if !pre_items.is_empty() {
                    let mut combined = pre_items;
                    combined.extend(ring.iter().cloned());
                    if combined.len() > MAX_RING_SAMPLES {
                        combined = combined.split_off(combined.len() - MAX_RING_SAMPLES);
                    }
                    ring.clear();
                    ring.extend(combined);
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn five_hour_clamped_by_weekly_detection() {
        let now_ts = parse_iso_timestamp("2026-12-08T10:00:00Z").unwrap();
        let mut pool = QuotaPoolInfo {
            pool_name: "gemini".to_string(),
            five_hour_pct: Some(16.0),
            five_hour_reset_at: Some("2026-12-11T23:00:00Z".to_string()), // >6h => clamped by weekly
            weekly_pct: Some(16.0),
            weekly_reset_at: Some("2026-12-11T23:00:00Z".to_string()),
            ..Default::default()
        };
        assert!(is_reset_beyond_five_hour_window(
            pool.five_hour_reset_at.as_deref(),
            now_ts
        ));
        assert!(is_five_hour_clamped_by_weekly(
            &pool,
            now_ts,
            Some(98.0),
            Some("2026-12-08T14:36:00Z")
        ));

        // When GetUserStatus already reports an independent 5h reset inside 5h window, do NOT treat as clamped
        pool.five_hour_reset_at = Some("2026-12-08T14:36:00Z".to_string());
        pool.five_hour_pct = Some(17.0);
        assert!(!is_five_hour_clamped_by_weekly(
            &pool,
            now_ts,
            Some(98.0),
            Some("2026-12-08T14:36:00Z")
        ));
    }

    #[test]
    fn quota_velocity_and_cockpit_strict_email_isolation() {
        let now_ts = parse_iso_timestamp("2026-12-08T12:00:00Z").unwrap();
        let mut pool = QuotaPoolInfo {
            pool_name: "gemini".to_string(),
            five_hour_pct: Some(60.0),
            five_hour_fraction: Some(0.60),
            five_hour_reset_at: Some("2026-12-08T15:00:00Z".to_string()), // 3h left
            weekly_pct: Some(70.0),
            weekly_fraction: Some(0.70),
            weekly_reset_at: Some("2026-12-12T12:00:00Z".to_string()), // 4d left => 3d elapsed
            ..Default::default()
        };
        let samples = vec![
            QuotaSample {
                ts: now_ts - 1800.0, // 30 min ago: 80% -> dropped 20% in 0.5h => 40%/h burn
                five_hour_pct: Some(80.0),
                weekly_pct: Some(72.0),
                five_hour_reset: "2026-12-08T15:00:00Z".to_string(),
                weekly_reset: "2026-12-12T12:00:00Z".to_string(),
            },
            QuotaSample {
                ts: now_ts,
                five_hour_pct: Some(60.0),
                weekly_pct: Some(70.0),
                five_hour_reset: "2026-12-08T15:00:00Z".to_string(),
                weekly_reset: "2026-12-12T12:00:00Z".to_string(),
            },
        ];
        compute_quota_pool_velocity(&mut pool, &samples, now_ts);
        assert_eq!(pool.burn_pct_per_hour, Some(40.0));
        // 60% / 40%/h = 1.5h = 5400s < 3h (10800s) => will_exhaust_before_reset = true
        assert_eq!(pool.eta_exhaust_sec, Some(5400));
        assert!(pool.will_exhaust_before_reset);
        assert!(pool.weekly_pace_ratio.is_some());

        // Cockpit SQLite WITHOUT ROWID strict email matching test
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("agy_quota_{}_{}", std::process::id(), nonce));
        fs::create_dir_all(&td).unwrap();
        let quota_db = td.join("platform-quota-history-v1.sqlite");
        let acc_db = td.join("antigravity_accounts.sqlite");

        {
            let ac = Connection::open(&acc_db).unwrap();
            ac.execute(
                "CREATE TABLE summaries (account_id TEXT PRIMARY KEY, email TEXT)",
                [],
            )
            .unwrap();
            ac.execute(
                "INSERT INTO summaries (account_id, email) VALUES ('acc-1', 'Alice@Example.com')",
                [],
            )
            .unwrap();
        }
        {
            let qc = Connection::open(&quota_db).unwrap();
            qc.execute(
                "CREATE TABLE quota_observations (
                    platform TEXT NOT NULL,
                    account_id TEXT NOT NULL,
                    account_created_at INTEGER NOT NULL,
                    metric TEXT NOT NULL,
                    observed_at REAL NOT NULL,
                    remaining REAL NOT NULL,
                    reset_at TEXT,
                    PRIMARY KEY (platform, account_id, account_created_at, metric, observed_at)
                ) WITHOUT ROWID",
                [],
            )
            .unwrap();
            qc.execute(
                "INSERT INTO quota_observations VALUES ('antigravity', 'acc-1', 1000, 'gemini-weekly', ?1, 42.5, '2026-12-14T00:00:00Z')",
                params![now_ts - 60.0],
            )
            .unwrap();
        }

        let mut poller = QuotaPoller::new(td.join("daemon"), quota_db);

        // Unrelated email must NEVER match acc-1 (zero cross-account pollution)
        let mut other_info = AccountQuotaInfo {
            online: true,
            short_label: "bo***b".to_string(),
            ..Default::default()
        };
        assert!(!poller.enrich_weekly_from_cockpit(&mut other_info, "bob@example.com", now_ts));
        assert!(other_info.pools.is_empty());

        // Exact case-insensitive email matches acc-1 cleanly
        let mut alice_info = AccountQuotaInfo {
            online: true,
            short_label: "al***e".to_string(),
            ..Default::default()
        };
        assert!(poller.enrich_weekly_from_cockpit(&mut alice_info, "alice@example.com", now_ts));
        assert_eq!(alice_info.pools["gemini"].weekly_pct, Some(42.5));
        assert_eq!(
            alice_info.pools["gemini"].weekly_reset_at.as_deref(),
            Some("2026-12-14T00:00:00Z")
        );

        let _ = fs::remove_dir_all(&td);
    }
}
