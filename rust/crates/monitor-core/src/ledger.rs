//! Privacy-safe local account switch timeline, tier cache, daily profiles, and UTC hourly buckets.
//!
//! 100% schema-compatible with Python `core/account_ledger.py` (`account_ledger.json`, `"version": 1`):
//! - Top-level keys: `version`, `events`, `account_tiers`, `daily_step_profiles`,
//!   `hourly_step_buckets`, `rule_change_timestamps`.
//! - `hourly_step_buckets` reads and writes both compact bare integers (no degradation/metadata)
//!   and detailed short-key objects (`s/d/at/dk/m/sub/lt/p3/uc`), while also reading long keys.
//! - Privacy red line: NEVER persists raw email addresses — all account labels pass through
//!   `formatting::mask_short_account`.
//! - `read_only = true` strictly performs zero disk writes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{Map, Value};

use crate::config::atomic_write_bytes;
use crate::constants::deg_kind_rank;
use crate::formatting::{
    mask_short_account, normalize_tier_norm, parse_iso_timestamp, round_n,
};

const MIN_VALID_UTC_HOUR: i64 = 262_968;
const MAX_VALID_UTC_HOUR: i64 = 1_139_568;
const MIN_VALID_RULE_TS: f64 = 946_684_800.0; // 2000-01-01T00:00:00Z
const MAX_VALID_RULE_TS: f64 = 4_102_444_800.0; // 2100-01-01T00:00:00Z
const MAX_EVENTS: usize = 120;
const MAX_ACCOUNTS: usize = 32;
const MAX_DAILY_DAYS: usize = 30;
const MAX_HOURLY_BUCKETS: usize = 384;
const MAX_RULE_TIMESTAMPS: usize = 64;
const MAX_COCKPIT_LOG_FILES: usize = 12;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HourlyBucket {
    pub steps: usize,
    pub degraded: bool,
    pub degraded_at: Option<usize>,
    pub deg_kind: String,
    /// Degradation credibility source: 0=legacy, 1=verified(503/429/t3), 2=infer_timeout, 3=non_inference.
    pub deg_src: u8,
    pub main_steps: usize,
    pub sub_steps: usize,
    pub light_steps: usize,
    pub third_party_steps: usize,
    pub uncached_k: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DailyStepProfile {
    pub safe_steps: usize,
    pub max_steps: usize,
    pub degraded_at: Option<usize>,
}

#[derive(Debug, Clone)]
struct TierRecord {
    tier: String,
    updated_at: i64,
}

type CockpitFileStamp = (i128, u64);
type CockpitCacheMap = HashMap<PathBuf, (CockpitFileStamp, Vec<(f64, String)>)>;

fn cockpit_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?(?:Z|[+-][0-9]{2}:?[0-9]{2})?)[ \t]+INFO[ \t]+\[Antigravity[^\]]*\][ \t]+",
        )
        .unwrap()
    })
}

fn is_valid_date_str(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[8..10].iter().all(|c| c.is_ascii_digit())
}

pub fn tier_deg_min(norm_tier: &str) -> usize {
    match norm_tier {
        "pro" => 50,
        "free" => 30,
        _ => 400,
    }
}

pub fn normalize_degraded_kind(raw: &str) -> String {
    let low = raw.trim().to_ascii_lowercase();
    match low.as_str() {
        "t1_single" | "t1_multi" | "t2" | "t3" => low,
        _ => String::new(),
    }
}

pub fn is_major_degraded_kind(kind: &str) -> bool {
    matches!(kind, "t1_multi" | "t2" | "t3")
}

pub fn merge_degraded_kind(a: &str, b: &str, is_major_degraded: bool) -> String {
    let mut ka = normalize_degraded_kind(a);
    let mut kb = normalize_degraded_kind(b);
    if is_major_degraded {
        if ka == "t1_single" {
            ka.clear();
        }
        if kb == "t1_single" {
            kb.clear();
        }
    }
    if deg_kind_rank(&ka) >= deg_kind_rank(&kb) {
        ka
    } else {
        kb
    }
}

pub fn merge_deg_src(a: u8, b: u8) -> u8 {
    let rank = |v: u8| -> u8 {
        match v {
            1 => 4, // verified 503/429/t3
            2 => 3, // verified inference timeout
            0 => 2, // legacy
            3 => 1, // non-inference
            _ => 0,
        }
    };
    if rank(a) >= rank(b) { a } else { b }
}

pub fn pick_preferred_deg_at(
    a: Option<usize>,
    b: Option<usize>,
    deg_min: usize,
) -> Option<usize> {
    let va = a.filter(|&v| v > 0);
    let vb = b.filter(|&v| v > 0);
    match (va, vb) {
        (None, None) => None,
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (Some(x), Some(y)) => {
            let th = deg_min.max(1);
            let x_high = x >= th;
            let y_high = y >= th;
            if x_high && y_high {
                Some(x.min(y))
            } else if x_high {
                Some(x)
            } else if y_high {
                Some(y)
            } else {
                Some(x.min(y))
            }
        }
    }
}

fn parse_strict_i64(val: &Value) -> Option<i64> {
    match val {
        Value::Bool(_) => None,
        Value::Number(n) => n.as_i64(),
        Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                t.parse::<i64>().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_strict_usize(val: &Value) -> Option<usize> {
    let v = parse_strict_i64(val)?;
    if v < 0 {
        None
    } else {
        usize::try_from(v).ok()
    }
}

fn parse_nonneg_usize(val: &Value) -> Option<usize> {
    match val {
        Value::Bool(_) | Value::Null => None,
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                usize::try_from(u).ok()
            } else if let Some(i) = n.as_i64() {
                Some(i.max(0) as usize)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Some(f.trunc().max(0.0) as usize)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if let Ok(i) = t.parse::<i64>() {
                Some(i.max(0) as usize)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_optional_bucket_usize(
    obj: &Map<String, Value>,
    short_k: &str,
    long_k: &str,
    max_v: usize,
) -> usize {
    let raw = obj.get(short_k).or_else(|| obj.get(long_k));
    let Some(v) = raw else {
        return 0;
    };
    parse_strict_usize(v).map(|n| n.min(max_v)).unwrap_or(0)
}

fn file_mtime_ns_and_size(path: &Path) -> Option<(i128, u64, f64)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    let mtime_ns = dur.as_nanos() as i128;
    let mtime_sec = dur.as_secs_f64();
    Some((mtime_ns, meta.len(), mtime_sec))
}

fn parse_cockpit_switch_line(line: &str) -> Option<(f64, String)> {
    if !line.contains("写入系统凭据:") {
        return None;
    }
    let cap = cockpit_prefix_re().captures(line)?;
    let full = cap.get(0)?;
    let rest = line[full.end()..].strip_prefix("写入系统凭据:")?;
    let raw_acct = rest.trim_start().split_whitespace().next()?;
    let ts_raw = cap.get(1)?.as_str();
    let ts = parse_iso_timestamp(ts_raw)?;
    let lbl = mask_short_account(raw_acct);
    if lbl.is_empty() {
        return None;
    }
    Some((ts, lbl))
}

pub struct AccountSwitchLedger {
    ledger_path: PathBuf,
    cockpit_logs_dir: PathBuf,
    global_rules_path: PathBuf,
    read_only: bool,
    own_events: Vec<(f64, String)>,
    daily_step_profiles: HashMap<String, HashMap<String, DailyStepProfile>>,
    hourly_step_buckets: HashMap<String, HashMap<i64, HourlyBucket>>,
    account_tiers: HashMap<String, TierRecord>,
    adaptive_anchors: HashMap<String, (usize, f64)>,
    rule_change_timestamps: Vec<f64>,
    hist_backfill_until_h: i64,
    cockpit_cache: Mutex<CockpitCacheMap>,
    last_observed_rules_mtime_ns: Option<i128>,
    dirty: bool,
    load_failed: bool,
}

impl AccountSwitchLedger {
    pub fn new(
        ledger_path: PathBuf,
        cockpit_logs_dir: PathBuf,
        global_rules_path: PathBuf,
        read_only: bool,
    ) -> Self {
        let mut ledger = Self {
            ledger_path,
            cockpit_logs_dir,
            global_rules_path,
            read_only,
            own_events: Vec::new(),
            daily_step_profiles: HashMap::new(),
            hourly_step_buckets: HashMap::new(),
            account_tiers: HashMap::new(),
            adaptive_anchors: HashMap::new(),
            rule_change_timestamps: Vec::new(),
            hist_backfill_until_h: 0,
            cockpit_cache: Mutex::new(HashMap::new()),
            last_observed_rules_mtime_ns: None,
            dirty: false,
            load_failed: false,
        };
        ledger.load_own();
        ledger
    }

    fn load_own(&mut self) {
        if !self.ledger_path.is_file() {
            return;
        }
        // Retry briefly on transient sharing violations; if a non-empty file still fails to parse,
        // back it up as `.corrupt.<ts>` and enter load_failed guard so save_own never wipes 14d history.
        let mut parsed_opt: Option<Value> = None;
        for attempt in 0..3 {
            if let Ok(raw_text) = fs::read_to_string(&self.ledger_path) {
                let trimmed = raw_text.trim_start_matches('\u{feff}');
                if trimmed.trim().is_empty() {
                    return;
                }
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    if v.is_object() {
                        parsed_opt = Some(v);
                        break;
                    }
                }
            }
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        let Some(data) = parsed_opt else {
            self.load_failed = true;
            if !self.read_only {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let backup = self
                    .ledger_path
                    .with_extension(format!("json.corrupt.{ts}"));
                let _ = fs::copy(&self.ledger_path, &backup);
            }
            return;
        };
        let Some(root) = data.as_object() else {
            return;
        };

        // 1. events
        let mut events: Vec<(f64, String)> = Vec::new();
        if let Some(arr) = root.get("events").and_then(Value::as_array) {
            for item in arr {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(ts_val) = obj.get("ts") else {
                    continue;
                };
                if ts_val.is_boolean() {
                    continue;
                }
                let Some(ts) = ts_val.as_f64().filter(|v| v.is_finite() && *v > 0.0) else {
                    continue;
                };
                let raw_lbl = obj.get("label").and_then(Value::as_str).unwrap_or("");
                let lbl = mask_short_account(raw_lbl);
                if !lbl.is_empty() {
                    events.push((ts, lbl));
                }
            }
        }
        events.sort_by(|a, b| a.0.total_cmp(&b.0));
        if events.len() > MAX_EVENTS {
            events = events.split_off(events.len() - MAX_EVENTS);
        }
        self.own_events = events;

        // 2. daily_step_profiles
        let mut profiles: HashMap<String, HashMap<String, DailyStepProfile>> = HashMap::new();
        let mut prof_canon: HashMap<String, String> = HashMap::new();
        if let Some(raw_profiles) = root.get("daily_step_profiles").and_then(Value::as_object) {
            for (raw_acct, days_val) in raw_profiles {
                let lbl = mask_short_account(raw_acct);
                if lbl.is_empty() {
                    continue;
                }
                let Some(days_map) = days_val.as_object() else {
                    continue;
                };
                let low = lbl.to_ascii_lowercase();
                let canon_lbl = prof_canon.entry(low).or_insert_with(|| lbl.clone()).clone();
                let target_days = profiles.entry(canon_lbl).or_default();
                for (day_k, rec_val) in days_map {
                    if !is_valid_date_str(day_k) {
                        continue;
                    }
                    let Some(rec) = rec_val.as_object() else {
                        continue;
                    };
                    let raw_safe = rec.get("safe_steps");
                    let raw_max = rec.get("max_steps").or(raw_safe);
                    let raw_deg = rec.get("degraded_at");
                    if raw_safe.map_or(false, Value::is_boolean)
                        || raw_max.map_or(false, Value::is_boolean)
                        || raw_deg.map_or(false, Value::is_boolean)
                    {
                        continue;
                    }
                    let Some(mut safe_s) = raw_safe.map_or(Some(0), parse_nonneg_usize) else {
                        continue;
                    };
                    let Some(max_raw) = raw_max.map_or(Some(safe_s), parse_nonneg_usize) else {
                        continue;
                    };
                    let max_s = safe_s.max(max_raw);
                    let deg_at = match raw_deg {
                        None | Some(Value::Null) => None,
                        Some(v) => match parse_nonneg_usize(v) {
                            Some(d) if d > 0 => {
                                safe_s = safe_s.min(d.saturating_sub(1));
                                Some(d)
                            }
                            _ => continue,
                        },
                    };
                    match target_days.get_mut(day_k) {
                        None => {
                            target_days.insert(
                                day_k.clone(),
                                DailyStepProfile {
                                    safe_steps: safe_s,
                                    max_steps: max_s,
                                    degraded_at: deg_at,
                                },
                            );
                        }
                        Some(prev) => {
                            let merged_deg = match (prev.degraded_at, deg_at) {
                                (Some(a), Some(b)) => Some(a.min(b)),
                                (Some(a), None) => Some(a),
                                (None, Some(b)) => Some(b),
                                (None, None) => None,
                            };
                            let mut merged_safe = prev.safe_steps.max(safe_s);
                            if let Some(d) = merged_deg {
                                merged_safe = merged_safe.min(d.saturating_sub(1));
                            }
                            prev.safe_steps = merged_safe;
                            prev.max_steps = prev.max_steps.max(max_s).max(merged_safe);
                            prev.degraded_at = merged_deg;
                        }
                    }
                }
            }
        }
        let mut active_daily: Vec<(String, String)> = profiles
            .iter()
            .filter_map(|(lbl, dmap)| {
                dmap.keys().max().map(|last_d| (last_d.clone(), lbl.clone()))
            })
            .collect();
        active_daily.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let keep_daily_start = active_daily.len().saturating_sub(MAX_ACCOUNTS);
        let mut trimmed_daily = HashMap::new();
        for (_last_d, lbl) in &active_daily[keep_daily_start..] {
            if let Some(dmap) = profiles.remove(lbl) {
                let mut keys: Vec<String> = dmap.keys().cloned().collect();
                keys.sort();
                let start_k = keys.len().saturating_sub(MAX_DAILY_DAYS);
                let mut kept = HashMap::new();
                for k in &keys[start_k..] {
                    if let Some(v) = dmap.get(k) {
                        kept.insert(k.clone(), v.clone());
                    }
                }
                trimmed_daily.insert(lbl.clone(), kept);
            }
        }
        self.daily_step_profiles = trimmed_daily;

        // 3. rule_change_timestamps
        let mut parsed_rules: Vec<f64> = Vec::new();
        if let Some(arr) = root.get("rule_change_timestamps").and_then(Value::as_array) {
            for x in arr {
                if x.is_boolean() {
                    continue;
                }
                if let Some(val) = x.as_f64() {
                    if val.is_finite() && (MIN_VALID_RULE_TS..=MAX_VALID_RULE_TS).contains(&val) {
                        parsed_rules.push(val);
                    }
                }
            }
        }
        parsed_rules.sort_by(|a, b| a.total_cmp(b));
        let mut dedup_rules: Vec<f64> = Vec::new();
        for val in parsed_rules {
            if let Some(&last) = dedup_rules.last() {
                if (val - last) <= 1.0 {
                    continue;
                }
            }
            dedup_rules.push(val);
        }
        if dedup_rules.len() > MAX_RULE_TIMESTAMPS {
            dedup_rules = dedup_rules.split_off(dedup_rules.len() - MAX_RULE_TIMESTAMPS);
        }
        self.rule_change_timestamps = dedup_rules;

        // 4. account_tiers (load BEFORE hourly_step_buckets so tier_deg_min is available)
        let mut tiers: HashMap<String, TierRecord> = HashMap::new();
        let mut tier_canon: HashMap<String, String> = HashMap::new();
        if let Some(raw_tiers) = root.get("account_tiers").and_then(Value::as_object) {
            for (raw_acct, rec_val) in raw_tiers {
                let lbl = mask_short_account(raw_acct);
                if lbl.is_empty() {
                    continue;
                }
                let Some(rec) = rec_val.as_object() else {
                    continue;
                };
                let Some(raw_tid) = rec.get("tier").and_then(Value::as_str) else {
                    continue;
                };
                let clean_tid: String = raw_tid.trim().chars().take(64).collect();
                if clean_tid.is_empty() || normalize_tier_norm(&clean_tid).is_empty() {
                    continue;
                }
                let raw_upd = rec.get("updated_at");
                if raw_upd.map_or(false, Value::is_boolean) {
                    continue;
                }
                let upd_ts = raw_upd
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|v| v.round() as i64)
                    .unwrap_or(0);
                let low = lbl.to_ascii_lowercase();
                let canon = tier_canon.entry(low).or_insert_with(|| lbl.clone()).clone();
                let replace = tiers
                    .get(&canon)
                    .map_or(true, |prev| upd_ts >= prev.updated_at);
                if replace {
                    tiers.insert(
                        canon,
                        TierRecord {
                            tier: clean_tid,
                            updated_at: upd_ts,
                        },
                    );
                }
            }
        }
        if tiers.len() > MAX_ACCOUNTS {
            let mut items: Vec<(String, TierRecord)> = tiers.into_iter().collect();
            items.sort_by(|a, b| a.1.updated_at.cmp(&b.1.updated_at).then_with(|| a.0.cmp(&b.0)));
            let start = items.len().saturating_sub(MAX_ACCOUNTS);
            tiers = items.into_iter().skip(start).collect();
        }
        self.account_tiers = tiers;

        // 5. hourly_step_buckets (supports both bare integers and compact/full objects)
        let mut hourly: HashMap<String, HashMap<i64, HourlyBucket>> = HashMap::new();
        let mut hourly_canon: HashMap<String, String> = HashMap::new();
        if let Some(raw_hourly) = root.get("hourly_step_buckets").and_then(Value::as_object) {
            for (raw_acct, hmap_val) in raw_hourly {
                let lbl = mask_short_account(raw_acct);
                if lbl.is_empty() {
                    continue;
                }
                let Some(hmap_raw) = hmap_val.as_object() else {
                    continue;
                };
                let low = lbl.to_ascii_lowercase();
                let canon = hourly_canon.entry(low).or_insert_with(|| lbl.clone()).clone();
                let acct_deg_min = tier_deg_min(&self.account_tier(&canon));
                let target_hours = hourly.entry(canon).or_default();

                for (hk_str, val) in hmap_raw {
                    let trimmed_hk = hk_str.trim();
                    if trimmed_hk.is_empty() || !trimmed_hk.bytes().all(|b| b.is_ascii_digit()) {
                        continue;
                    }
                    let Ok(hk) = trimmed_hk.parse::<i64>() else {
                        continue;
                    };
                    if !(MIN_VALID_UTC_HOUR..=MAX_VALID_UTC_HOUR).contains(&hk) {
                        continue;
                    }

                    let parsed = match val {
                        Value::Number(n) => {
                            let Some(s_i64) = n.as_i64() else {
                                continue;
                            };
                            if !(0..=500_000).contains(&s_i64) {
                                continue;
                            }
                            HourlyBucket {
                                steps: s_i64 as usize,
                                ..Default::default()
                            }
                        }
                        Value::Object(obj) => {
                            let raw_s = obj.get("steps").or_else(|| obj.get("s"));
                            let steps = match raw_s {
                                Some(v) => match parse_strict_usize(v) {
                                    Some(s) if s <= 500_000 => s,
                                    _ => continue,
                                },
                                None => 0,
                            };
                            let degraded = obj
                                .get("degraded")
                                .or_else(|| obj.get("d"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            // Parse dk unconditionally so t1_single (d=false, dk="t1_single") loads cleanly
                            let raw_dk = obj
                                .get("dk")
                                .or_else(|| obj.get("degraded_kind"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let dk = normalize_degraded_kind(raw_dk);
                            let deg_at = if degraded {
                                obj.get("degraded_24h_at")
                                    .or_else(|| obj.get("at"))
                                    .and_then(parse_strict_usize)
                                    .filter(|&v| (1..=500_000).contains(&v))
                            } else {
                                None
                            };
                            let deg_src = obj
                                .get("src")
                                .or_else(|| obj.get("deg_src"))
                                .and_then(parse_strict_usize)
                                .map(|v| (v.min(3)) as u8)
                                .unwrap_or(0);
                            let m_cnt = parse_optional_bucket_usize(obj, "m", "main_steps", 500_000);
                            let sub_cnt =
                                parse_optional_bucket_usize(obj, "sub", "sub_steps", 500_000);
                            let lt_cnt =
                                parse_optional_bucket_usize(obj, "lt", "light_steps", 500_000);
                            let p3_cnt = parse_optional_bucket_usize(
                                obj,
                                "p3",
                                "third_party_steps",
                                500_000,
                            );
                            let uc_k = parse_optional_bucket_usize(
                                obj,
                                "uc",
                                "uncached_k",
                                500_000_000,
                            );
                            HourlyBucket {
                                steps,
                                degraded,
                                degraded_at: deg_at,
                                deg_kind: dk,
                                deg_src,
                                main_steps: m_cnt,
                                sub_steps: sub_cnt,
                                light_steps: lt_cnt,
                                third_party_steps: p3_cnt,
                                uncached_k: uc_k,
                            }
                        }
                        _ => continue,
                    };

                    if parsed.steps == 0 && !parsed.degraded && parsed.deg_kind.is_empty() {
                        continue;
                    }
                    match target_hours.get_mut(&hk) {
                        None => {
                            target_hours.insert(hk, parsed);
                        }
                        Some(prev) => {
                            let merged_deg = prev.degraded || parsed.degraded;
                            let merged_at = if merged_deg {
                                pick_preferred_deg_at(
                                    prev.degraded_at,
                                    parsed.degraded_at,
                                    acct_deg_min,
                                )
                            } else {
                                None
                            };
                            prev.steps = prev.steps.max(parsed.steps);
                            prev.degraded = merged_deg;
                            prev.degraded_at = merged_at;
                            prev.deg_kind =
                                merge_degraded_kind(&prev.deg_kind, &parsed.deg_kind, merged_deg);
                            prev.deg_src = if merged_deg {
                                merge_deg_src(prev.deg_src, parsed.deg_src)
                            } else {
                                0
                            };
                            prev.main_steps = prev.main_steps.max(parsed.main_steps);
                            prev.sub_steps = prev.sub_steps.max(parsed.sub_steps);
                            prev.light_steps = prev.light_steps.max(parsed.light_steps);
                            prev.third_party_steps =
                                prev.third_party_steps.max(parsed.third_party_steps);
                            prev.uncached_k = prev.uncached_k.max(parsed.uncached_k);
                        }
                    }
                }
            }
        }

        let mut active_hourly: Vec<(i64, String)> = hourly
            .iter()
            .filter_map(|(lbl, hmap)| hmap.keys().max().map(|&last_h| (last_h, lbl.clone())))
            .collect();
        active_hourly.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let keep_h_start = active_hourly.len().saturating_sub(MAX_ACCOUNTS);
        let mut trimmed_hourly = HashMap::new();
        for (_last_h, lbl) in &active_hourly[keep_h_start..] {
            if let Some(hmap) = hourly.remove(lbl) {
                let mut keys: Vec<i64> = hmap.keys().copied().collect();
                keys.sort();
                let start_k = keys.len().saturating_sub(MAX_HOURLY_BUCKETS);
                let mut kept = HashMap::new();
                for &k in &keys[start_k..] {
                    if let Some(v) = hmap.get(&k) {
                        kept.insert(k, v.clone());
                    }
                }
                trimmed_hourly.insert(lbl.clone(), kept);
            }
        }
        self.hourly_step_buckets = trimmed_hourly;

        // 6. adaptive_anchors (v3 persisted anchor_alert per account for asymmetric anti-drop ratchet)
        let mut anchors: HashMap<String, (usize, f64)> = HashMap::new();
        let mut anchor_canon: HashMap<String, String> = HashMap::new();
        if let Some(raw_anchors) = root.get("adaptive_anchors").and_then(Value::as_object) {
            for (raw_acct, rec_val) in raw_anchors {
                let lbl = mask_short_account(raw_acct);
                if lbl.is_empty() {
                    continue;
                }
                let Some(rec) = rec_val.as_object() else {
                    continue;
                };
                let Some(a_val) = rec.get("a").and_then(parse_strict_usize).filter(|&v| v > 0 && v <= 500_000) else {
                    continue;
                };
                let Some(ts_val) = rec.get("ts").and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0) else {
                    continue;
                };
                let low = lbl.to_ascii_lowercase();
                let canon = anchor_canon.entry(low).or_insert_with(|| lbl.clone()).clone();
                let replace = anchors.get(&canon).map_or(true, |prev| ts_val >= prev.1);
                if replace {
                    anchors.insert(canon, (a_val, ts_val));
                }
            }
        }
        self.adaptive_anchors = anchors;

        // 7. hist_backfill_until_h (settled UTC hour watermark up to which 15d history is already persisted)
        if let Some(v) = root.get("hist_backfill_until_h") {
            if !v.is_boolean() {
                if let Some(h) = v.as_i64() {
                    if (MIN_VALID_UTC_HOUR..=MAX_VALID_UTC_HOUR).contains(&h) {
                        self.hist_backfill_until_h = h;
                    }
                }
            }
        }
    }

    fn save_own(&mut self) {
        if self.read_only || self.load_failed {
            return;
        }
        let mut out_obj = Map::new();
        out_obj.insert("version".to_string(), Value::from(1));

        // 1. events
        let ev_start = self.own_events.len().saturating_sub(MAX_EVENTS);
        let events_json: Vec<Value> = self.own_events[ev_start..]
            .iter()
            .map(|(ts, lbl)| {
                let mut m = Map::new();
                m.insert("ts".to_string(), Value::from(round_n(*ts, 3)));
                m.insert("label".to_string(), Value::from(mask_short_account(lbl)));
                Value::Object(m)
            })
            .collect();
        out_obj.insert("events".to_string(), Value::Array(events_json));

        // 2. account_tiers
        if !self.account_tiers.is_empty() {
            let mut sorted_tiers: Vec<(&String, &TierRecord)> = self.account_tiers.iter().collect();
            sorted_tiers.sort_by(|a, b| a.1.updated_at.cmp(&b.1.updated_at).then_with(|| a.0.cmp(b.0)));
            let start = sorted_tiers.len().saturating_sub(MAX_ACCOUNTS);
            let mut tiers_map = Map::new();
            for (lbl, rec) in &sorted_tiers[start..] {
                let masked = mask_short_account(lbl);
                if masked.is_empty() || rec.tier.is_empty() {
                    continue;
                }
                let mut item = Map::new();
                item.insert("tier".to_string(), Value::from(rec.tier.clone()));
                item.insert("updated_at".to_string(), Value::from(rec.updated_at));
                tiers_map.insert(masked, Value::Object(item));
            }
            if !tiers_map.is_empty() {
                out_obj.insert("account_tiers".to_string(), Value::Object(tiers_map));
            }
        }

        // 3. daily_step_profiles
        if !self.daily_step_profiles.is_empty() {
            let mut active: Vec<(String, String)> = self
                .daily_step_profiles
                .iter()
                .filter_map(|(lbl, dmap)| {
                    dmap.keys().max().map(|last_d| (last_d.clone(), lbl.clone()))
                })
                .collect();
            active.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let start = active.len().saturating_sub(MAX_ACCOUNTS);
            let mut prof_out = Map::new();
            for (_last_d, lbl) in &active[start..] {
                let masked = mask_short_account(lbl);
                if masked.is_empty() {
                    continue;
                }
                if let Some(dmap) = self.daily_step_profiles.get(lbl) {
                    let mut days: Vec<&String> = dmap.keys().collect();
                    days.sort();
                    let d_start = days.len().saturating_sub(MAX_DAILY_DAYS);
                    let mut d_out = Map::new();
                    for dk in &days[d_start..] {
                        if let Some(rec) = dmap.get(*dk) {
                            let mut item = Map::new();
                            item.insert("safe_steps".to_string(), Value::from(rec.safe_steps));
                            item.insert("max_steps".to_string(), Value::from(rec.max_steps));
                            item.insert(
                                "degraded_at".to_string(),
                                match rec.degraded_at {
                                    Some(v) => Value::from(v),
                                    None => Value::Null,
                                },
                            );
                            d_out.insert((*dk).clone(), Value::Object(item));
                        }
                    }
                    if !d_out.is_empty() {
                        prof_out.insert(masked, Value::Object(d_out));
                    }
                }
            }
            if !prof_out.is_empty() {
                out_obj.insert("daily_step_profiles".to_string(), Value::Object(prof_out));
            }
        }

        // 4. hourly_step_buckets
        if !self.hourly_step_buckets.is_empty() {
            let mut active: Vec<(i64, String)> = self
                .hourly_step_buckets
                .iter()
                .filter_map(|(lbl, hmap)| hmap.keys().max().map(|&last_h| (last_h, lbl.clone())))
                .collect();
            active.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let start = active.len().saturating_sub(MAX_ACCOUNTS);
            let mut hourly_out = Map::new();
            for (_last_h, lbl) in &active[start..] {
                let masked = mask_short_account(lbl);
                if masked.is_empty() {
                    continue;
                }
                if let Some(hmap) = self.hourly_step_buckets.get(lbl) {
                    let mut hks: Vec<i64> = hmap.keys().copied().collect();
                    hks.sort();
                    let h_start = hks.len().saturating_sub(MAX_HOURLY_BUCKETS);
                    let mut acct_out = Map::new();
                    for &hk in &hks[h_start..] {
                        let Some(rec) = hmap.get(&hk) else {
                            continue;
                        };
                        let steps = rec.steps.min(500_000);
                        let degraded = rec.degraded;
                        let dk = normalize_degraded_kind(&rec.deg_kind);
                        let deg_src = if degraded { rec.deg_src.min(3) } else { 0 };
                        let m_cnt = rec.main_steps.min(500_000);
                        let sub_cnt = rec.sub_steps.min(500_000);
                        let lt_cnt = rec.light_steps.min(500_000);
                        let p3_cnt = rec.third_party_steps.min(500_000);
                        let uc_k = rec.uncached_k.min(500_000_000);
                        let has_extra = !dk.is_empty()
                            || deg_src > 0
                            || m_cnt > 0
                            || sub_cnt > 0
                            || lt_cnt > 0
                            || p3_cnt > 0
                            || uc_k > 0;
                        if degraded || has_extra {
                            let mut item = Map::new();
                            item.insert("s".to_string(), Value::from(steps));
                            if degraded {
                                item.insert("d".to_string(), Value::Bool(true));
                                if let Some(at) = rec.degraded_at {
                                    if (1..=500_000).contains(&at) {
                                        item.insert("at".to_string(), Value::from(at));
                                    }
                                }
                                if deg_src > 0 {
                                    item.insert("src".to_string(), Value::from(deg_src));
                                }
                            }
                            if !dk.is_empty() {
                                item.insert("dk".to_string(), Value::from(dk));
                            }
                            if m_cnt > 0 {
                                item.insert("m".to_string(), Value::from(m_cnt));
                            }
                            if sub_cnt > 0 {
                                item.insert("sub".to_string(), Value::from(sub_cnt));
                            }
                            if lt_cnt > 0 {
                                item.insert("lt".to_string(), Value::from(lt_cnt));
                            }
                            if p3_cnt > 0 {
                                item.insert("p3".to_string(), Value::from(p3_cnt));
                            }
                            if uc_k > 0 {
                                item.insert("uc".to_string(), Value::from(uc_k));
                            }
                            acct_out.insert(hk.to_string(), Value::Object(item));
                        } else if steps > 0 {
                            // Compact legacy format: bare int for pure step counts
                            acct_out.insert(hk.to_string(), Value::from(steps));
                        }
                    }
                    if !acct_out.is_empty() {
                        hourly_out.insert(masked, Value::Object(acct_out));
                    }
                }
            }
            if !hourly_out.is_empty() {
                out_obj.insert("hourly_step_buckets".to_string(), Value::Object(hourly_out));
            }
        }

        // 5. rule_change_timestamps
        if !self.rule_change_timestamps.is_empty() {
            let start = self
                .rule_change_timestamps
                .len()
                .saturating_sub(MAX_RULE_TIMESTAMPS);
            let arr: Vec<Value> = self.rule_change_timestamps[start..]
                .iter()
                .map(|&ts| Value::from(round_n(ts, 3)))
                .collect();
            out_obj.insert("rule_change_timestamps".to_string(), Value::Array(arr));
        }

        // 6. adaptive_anchors
        if !self.adaptive_anchors.is_empty() {
            let mut sorted_a: Vec<(&String, &(usize, f64))> = self.adaptive_anchors.iter().collect();
            sorted_a.sort_by(|a, b| a.1 .1.total_cmp(&b.1 .1).then_with(|| a.0.cmp(b.0)));
            let start = sorted_a.len().saturating_sub(MAX_ACCOUNTS);
            let mut a_map = Map::new();
            for (lbl, &(anchor_a, anchor_ts)) in &sorted_a[start..] {
                let masked = mask_short_account(lbl);
                if masked.is_empty() || anchor_a == 0 {
                    continue;
                }
                let mut item = Map::new();
                item.insert("a".to_string(), Value::from(anchor_a));
                item.insert("ts".to_string(), Value::from(round_n(anchor_ts, 3)));
                a_map.insert(masked, Value::Object(item));
            }
            if !a_map.is_empty() {
                out_obj.insert("adaptive_anchors".to_string(), Value::Object(a_map));
            }
        }

        // 7. hist_backfill_until_h
        if (MIN_VALID_UTC_HOUR..=MAX_VALID_UTC_HOUR).contains(&self.hist_backfill_until_h) {
            out_obj.insert(
                "hist_backfill_until_h".to_string(),
                Value::from(self.hist_backfill_until_h),
            );
        }

        let mut payload =
            serde_json::to_string_pretty(&Value::Object(out_obj)).unwrap_or_else(|_| "{}".into());
        payload.push('\n');
        if atomic_write_bytes(&self.ledger_path, payload.as_bytes()).is_ok() {
            self.dirty = false;
        }
    }

    /// Flush ledger to disk only when mutated (strictly no-op when `read_only = true` or clean).
    pub fn flush(&mut self) {
        if self.read_only || !self.dirty {
            return;
        }
        self.save_own();
    }

    /// Record an observed online account switch and/or tier update (throttled & privacy-masked).
    pub fn record_online_account(
        &mut self,
        masked: &str,
        raw_tier: &str,
        now_ts: f64,
        cold_hint_ts: Option<f64>,
    ) {
        if !now_ts.is_finite() || now_ts <= 0.0 {
            return;
        }
        let lbl = mask_short_account(masked);
        if lbl.is_empty() {
            return;
        }

        let mut changed = false;

        // 1. Account switch timeline observation (preserve latest pre-cutoff anchor so steady accounts never lose origin)
        let cutoff = now_ts - 10.0 * 86400.0;
        let last_pre_cutoff = self
            .own_events
            .iter()
            .filter(|(ts, _)| *ts < cutoff)
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .cloned();
        self.own_events.retain(|(ts, _)| *ts >= cutoff);
        if self.own_events.is_empty() {
            if let Some(anchor_ev) = last_pre_cutoff {
                self.own_events.push(anchor_ev);
            }
        }
        let already_latest = self
            .own_events
            .last()
            .map_or(false, |(_, prev_lbl)| prev_lbl.eq_ignore_ascii_case(&lbl));
        if !already_latest {
            let prev_own_ts = self.own_events.last().map_or(0.0, |(ts, _)| *ts);
            let cockpit_evs = self.read_cockpit_switches(now_ts - 2.0 * 86400.0);
            let mut anchored_cockpit = false;
            if let Some((last_ck_ts, last_ck_lbl)) = cockpit_evs.last() {
                if last_ck_lbl.eq_ignore_ascii_case(&lbl)
                    && (now_ts - *last_ck_ts).abs() <= 180.0
                    && *last_ck_ts > prev_own_ts
                {
                    self.own_events.push((*last_ck_ts, lbl.clone()));
                    anchored_cockpit = true;
                }
            }
            if !anchored_cockpit {
                let mut rec_ts = now_ts;
                if let Some(hint) = cold_hint_ts {
                    if hint.is_finite() && (now_ts - 60.0) <= hint && hint <= now_ts {
                        let prev_ts = prev_own_ts
                            .max(cockpit_evs.last().map_or(0.0, |(t, _)| *t));
                        if hint > prev_ts {
                            rec_ts = hint;
                        }
                    }
                }
                self.own_events.push((rec_ts, lbl.clone()));
            }
            self.own_events.sort_by(|a, b| a.0.total_cmp(&b.0));
            if self.own_events.len() > MAX_EVENTS {
                let start = self.own_events.len() - MAX_EVENTS;
                self.own_events = self.own_events.split_off(start);
            }
            changed = true;
        }

        // 2. Account tier observation (throttled: write only on change or >=24h)
        if !self.read_only {
            let clean_tid: String = raw_tier.trim().chars().take(64).collect();
            if !clean_tid.is_empty() && !normalize_tier_norm(&clean_tid).is_empty() {
                let canon_key = self
                    .account_tiers
                    .keys()
                    .find(|k| k.eq_ignore_ascii_case(&lbl))
                    .cloned()
                    .unwrap_or_else(|| lbl.clone());
                let need_tier_update = match self.account_tiers.get(&canon_key) {
                    None => true,
                    Some(prev) => {
                        prev.tier != clean_tid || (now_ts - (prev.updated_at as f64)) >= 86400.0
                    }
                };
                if need_tier_update {
                    self.account_tiers.insert(
                        canon_key.clone(),
                        TierRecord {
                            tier: clean_tid,
                            updated_at: now_ts.round() as i64,
                        },
                    );
                    while self.account_tiers.len() > MAX_ACCOUNTS {
                        let oldest = self
                            .account_tiers
                            .iter()
                            .filter(|(k, _)| *k != &canon_key)
                            .min_by_key(|(_, rec)| rec.updated_at)
                            .map(|(k, _)| k.clone());
                        match oldest {
                            Some(k) => {
                                self.account_tiers.remove(&k);
                            }
                            None => break,
                        }
                    }
                    changed = true;
                }
            }
        }

        if changed {
            self.dirty = true;
            if !self.read_only {
                self.save_own();
            }
        }
    }

    /// Lightweight O(1) stat check on `global_rules_path` (`GEMINI.md`) mtime.
    pub fn record_rule_change_if_modified(&mut self, now_ts: f64) {
        if let Some((mtime_ns, _size, mtime_sec)) = file_mtime_ns_and_size(&self.global_rules_path) {
            if self.last_observed_rules_mtime_ns != Some(mtime_ns) {
                self.record_rule_change(mtime_sec, now_ts);
                if mtime_sec <= now_ts + 300.0 {
                    self.last_observed_rules_mtime_ns = Some(mtime_ns);
                }
            }
        }
    }

    /// Record a global rule-file modification timestamp (updates memory even when `read_only = true`).
    pub fn record_rule_change(&mut self, mtime_ts: f64, now_ts: f64) -> bool {
        if !mtime_ts.is_finite() || !now_ts.is_finite() {
            return false;
        }
        let cutoff = now_ts - 14.0 * 86400.0;
        if mtime_ts <= 0.0
            || mtime_ts < cutoff
            || mtime_ts > now_ts + 300.0
            || !(MIN_VALID_RULE_TS..=MAX_VALID_RULE_TS).contains(&mtime_ts)
        {
            return false;
        }
        if self
            .rule_change_timestamps
            .iter()
            .any(|&t| (t - mtime_ts).abs() <= 1.0)
        {
            return false;
        }
        let mut updated: Vec<f64> = self
            .rule_change_timestamps
            .iter()
            .copied()
            .filter(|&t| t >= cutoff)
            .collect();
        updated.push(mtime_ts);
        updated.sort_by(|a, b| a.total_cmp(b));
        if updated.len() > MAX_RULE_TIMESTAMPS {
            updated = updated.split_off(updated.len() - MAX_RULE_TIMESTAMPS);
        }
        if !updated.iter().any(|&t| (t - mtime_ts).abs() < 1e-9) {
            return false;
        }
        self.rule_change_timestamps = updated;
        self.dirty = true;
        if !self.read_only {
            self.save_own();
        }
        true
    }

    pub fn rule_change_timestamps(&self) -> Vec<f64> {
        let mut out = self.rule_change_timestamps.clone();
        out.sort_by(|a, b| a.total_cmp(b));
        out
    }

    pub fn get_rule_change_timestamps_since(&self, since_ts: f64) -> Vec<f64> {
        let mut out: Vec<f64> = self
            .rule_change_timestamps
            .iter()
            .copied()
            .filter(|&t| t >= since_ts)
            .collect();
        out.sort_by(|a, b| a.total_cmp(b));
        out
    }

    fn read_cockpit_switches(&self, since_ts: f64) -> Vec<(f64, String)> {
        if !self.cockpit_logs_dir.is_dir() {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(&self.cockpit_logs_dir) else {
            return Vec::new();
        };
        let mut dated: Vec<(i128, u64, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !name.starts_with("app.log.") {
                continue;
            }
            if let Some((mtime_ns, size, _)) = file_mtime_ns_and_size(&p) {
                dated.push((mtime_ns, size, p));
            }
        }
        dated.sort_by(|a, b| b.0.cmp(&a.0));
        dated.truncate(MAX_COCKPIT_LOG_FILES);

        let valid_keys: HashSet<PathBuf> = dated.iter().map(|(_, _, p)| p.clone()).collect();
        let mut cache = self.cockpit_cache.lock().unwrap();
        cache.retain(|k, _| valid_keys.contains(k));

        let mut merged: Vec<(f64, String)> = Vec::new();
        for (mtime_ns, size, lp) in dated {
            let stamp = (mtime_ns, size);
            let rows = if let Some((cached_stamp, cached_rows)) = cache.get(&lp) {
                if *cached_stamp == stamp {
                    cached_rows.clone()
                } else {
                    let parsed = parse_cockpit_log_file(&lp);
                    cache.insert(lp, (stamp, parsed.clone()));
                    parsed
                }
            } else {
                let parsed = parse_cockpit_log_file(&lp);
                cache.insert(lp, (stamp, parsed.clone()));
                parsed
            };
            for (ts, lbl) in rows {
                if ts >= since_ts {
                    merged.push((ts, lbl));
                }
            }
        }
        drop(cache);

        merged.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut deduped: Vec<(f64, String)> = Vec::new();
        let mut seen: HashSet<(i64, String)> = HashSet::new();
        for (ts, lbl) in merged {
            let sig = ((ts * 1000.0).round() as i64, lbl.to_ascii_lowercase());
            if seen.insert(sig) {
                deduped.push((ts, lbl));
            }
        }
        deduped
    }

    pub fn get_timeline(&self, since_ts: f64) -> Vec<(f64, String)> {
        let lookback = (since_ts - 48.0 * 3600.0).max(0.0);
        let mut raw: Vec<(f64, String)> = Vec::new();
        // Carry-forward anchor: always include the last own event strictly before `lookback`
        // so switching after >72h of continuous use never attributes the old account's 24h steps to the new one.
        if let Some(anchor_ev) = self
            .own_events
            .iter()
            .filter(|(ts, _)| *ts < lookback)
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .cloned()
        {
            raw.push(anchor_ev);
        }
        raw.extend(
            self.own_events
                .iter()
                .filter(|(ts, _)| *ts >= lookback)
                .cloned(),
        );
        raw.extend(self.read_cockpit_switches(lookback));
        raw.sort_by(|a, b| a.0.total_cmp(&b.0));

        let mut dedup: Vec<(f64, String)> = Vec::new();
        for (ts, lbl) in raw {
            if let Some((_, prev_lbl)) = dedup.last() {
                if prev_lbl.eq_ignore_ascii_case(&lbl) {
                    continue;
                }
            }
            dedup.push((ts, lbl));
        }
        dedup
    }

    pub fn account_for_timestamp_in(
        &self,
        ts: f64,
        timeline: &[(f64, String)],
        fallback_label: &str,
    ) -> Option<String> {
        if timeline.is_empty() {
            let fb = mask_short_account(fallback_label);
            return if fb.is_empty() { None } else { Some(fb) };
        }
        // Exact timestamp lookup (no +2.0s shift, preventing pre-switch 429/503 from blaming the incoming account)
        let idx = timeline.partition_point(|(t, _)| *t <= ts);
        if idx > 0 {
            return Some(timeline[idx - 1].1.clone());
        }
        let first_low = timeline[0].1.to_ascii_lowercase();
        if timeline
            .iter()
            .skip(1)
            .all(|(_, l)| l.to_ascii_lowercase() == first_low)
        {
            Some(timeline[0].1.clone())
        } else {
            None
        }
    }

    pub fn account_for_timestamp(&self, ts: f64) -> Option<String> {
        let tl = self.get_timeline(0.0);
        self.account_for_timestamp_in(ts, &tl, "")
    }

    pub fn switch_timestamps(&self) -> Vec<f64> {
        let tl = self.get_timeline(0.0);
        if tl.len() < 2 {
            return Vec::new();
        }
        tl[1..].iter().map(|(ts, _)| *ts).collect()
    }

    pub fn get_switch_timestamps_since(&self, since_ts: f64) -> Vec<f64> {
        let tl = self.get_timeline(since_ts);
        if tl.len() < 2 {
            return Vec::new();
        }
        tl[1..]
            .iter()
            .filter_map(|(ts, _)| if *ts >= since_ts { Some(*ts) } else { None })
            .collect()
    }

    pub fn list_known_accounts(&self, since_ts: f64, current_label: &str) -> Vec<String> {
        let tl = self.get_timeline(since_ts);
        let mut ordered = Vec::new();
        let mut seen_low = HashSet::new();
        let cur_clean = mask_short_account(current_label);
        if !cur_clean.is_empty() {
            seen_low.insert(cur_clean.to_ascii_lowercase());
            ordered.push(cur_clean);
        }
        for (_ts, lbl) in tl.iter().rev() {
            let low = lbl.to_ascii_lowercase();
            if !low.is_empty() && seen_low.insert(low) {
                ordered.push(lbl.clone());
            }
        }
        ordered
    }

    pub fn available_accounts(&self) -> Vec<String> {
        self.list_known_accounts(0.0, "")
    }

    pub fn account_tier(&self, masked: &str) -> String {
        let lbl = mask_short_account(masked);
        if lbl.is_empty() {
            return String::new();
        }
        for (k, rec) in &self.account_tiers {
            if k.eq_ignore_ascii_case(&lbl) {
                return normalize_tier_norm(&rec.tier).to_string();
            }
        }
        String::new()
    }

    pub fn all_account_tiers(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for (k, rec) in &self.account_tiers {
            let norm = normalize_tier_norm(&rec.tier);
            if !norm.is_empty() {
                out.insert(k.clone(), norm.to_string());
            }
        }
        out
    }

    pub fn adaptive_anchor_for(&self, masked: &str) -> Option<(usize, f64)> {
        let lbl = mask_short_account(masked);
        if lbl.is_empty() {
            return None;
        }
        self.adaptive_anchors
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&lbl))
            .map(|(_, &v)| v)
    }

    pub fn upsert_adaptive_anchor(&mut self, masked: &str, anchor_alert: usize, now_ts: f64) {
        self.upsert_adaptive_anchor_guarded(masked, anchor_alert, now_ts, false);
    }

    pub fn upsert_adaptive_anchor_guarded(
        &mut self,
        masked: &str,
        anchor_alert: usize,
        now_ts: f64,
        rate_limited_hold: bool,
    ) {
        if self.read_only
            || rate_limited_hold
            || anchor_alert == 0
            || !now_ts.is_finite()
            || now_ts <= 0.0
        {
            return;
        }
        let lbl = mask_short_account(masked);
        if lbl.is_empty() {
            return;
        }
        let canon = self
            .adaptive_anchors
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&lbl))
            .cloned()
            .unwrap_or_else(|| lbl.clone());
        let need_write = match self.adaptive_anchors.get(&canon) {
            None => true,
            Some(&(prev_a, prev_ts)) => {
                prev_a != anchor_alert || (now_ts - prev_ts) >= 3600.0
            }
        };
        if !need_write {
            return;
        }
        self.adaptive_anchors.insert(canon.clone(), (anchor_alert.min(500_000), now_ts));
        while self.adaptive_anchors.len() > MAX_ACCOUNTS {
            let oldest = self
                .adaptive_anchors
                .iter()
                .filter(|(k, _)| *k != &canon)
                .min_by(|a, b| a.1 .1.total_cmp(&b.1 .1))
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    self.adaptive_anchors.remove(&k);
                }
                None => break,
            }
        }
        self.dirty = true;
        self.save_own();
    }

    pub fn hourly_buckets_for(&self, masked: &str) -> HashMap<i64, HourlyBucket> {
        let lbl = mask_short_account(masked);
        if lbl.is_empty() {
            return HashMap::new();
        }
        let acct_deg_min = tier_deg_min(&self.account_tier(&lbl));
        let mut merged: HashMap<i64, HourlyBucket> = HashMap::new();
        for (k, hmap) in &self.hourly_step_buckets {
            if !k.eq_ignore_ascii_case(&lbl) {
                continue;
            }
            for (&hk, rec) in hmap {
                match merged.get_mut(&hk) {
                    None => {
                        merged.insert(
                            hk,
                            HourlyBucket {
                                deg_kind: normalize_degraded_kind(&rec.deg_kind),
                                ..rec.clone()
                            },
                        );
                    }
                    Some(prev) => {
                        let m_deg = prev.degraded || rec.degraded;
                        let m_at = if m_deg {
                            pick_preferred_deg_at(prev.degraded_at, rec.degraded_at, acct_deg_min)
                        } else {
                            None
                        };
                        prev.steps = prev.steps.max(rec.steps);
                        prev.degraded = m_deg;
                        prev.degraded_at = m_at;
                        prev.deg_kind =
                            merge_degraded_kind(&prev.deg_kind, &rec.deg_kind, m_deg);
                        prev.deg_src = if m_deg {
                            merge_deg_src(prev.deg_src, rec.deg_src)
                        } else {
                            0
                        };
                        prev.main_steps = prev.main_steps.max(rec.main_steps);
                        prev.sub_steps = prev.sub_steps.max(rec.sub_steps);
                        prev.light_steps = prev.light_steps.max(rec.light_steps);
                        prev.third_party_steps =
                            prev.third_party_steps.max(rec.third_party_steps);
                        prev.uncached_k = prev.uncached_k.max(rec.uncached_k);
                    }
                }
            }
        }
        merged
    }

    pub fn all_hourly_buckets(&self) -> HashMap<String, HashMap<i64, HourlyBucket>> {
        let mut out = HashMap::new();
        for (acct, hmap) in &self.hourly_step_buckets {
            if !hmap.is_empty() {
                out.insert(acct.clone(), hmap.clone());
            }
        }
        out
    }

    pub fn hist_backfill_until_h(&self) -> i64 {
        self.hist_backfill_until_h
    }

    pub fn set_hist_backfill_until_h(&mut self, utc_hour: i64) {
        if self.read_only || !(MIN_VALID_UTC_HOUR..=MAX_VALID_UTC_HOUR).contains(&utc_hour) {
            return;
        }
        if utc_hour > self.hist_backfill_until_h {
            self.hist_backfill_until_h = utc_hour;
            self.dirty = true;
        }
    }

    /// Batch-merge settled historical hourly buckets across ALL accounts (including peers)
    /// into the persisted ledger without triggering per-bucket disk writes; caller calls `flush()`.
    pub fn merge_settled_history_buckets(
        &mut self,
        hist_map: &HashMap<String, HashMap<i64, HourlyBucket>>,
        settled_end_h: i64,
        now_ts: f64,
    ) {
        if self.read_only || !now_ts.is_finite() {
            return;
        }
        for (acct_lbl, hmap) in hist_map {
            for (&hk, bucket) in hmap {
                if hk > settled_end_h {
                    continue;
                }
                if bucket.steps == 0 && !bucket.degraded && bucket.deg_kind.is_empty() {
                    continue;
                }
                self.upsert_hourly_bucket_inner(acct_lbl, hk, bucket.clone(), now_ts, false);
            }
        }
    }

    pub fn upsert_hourly_bucket(
        &mut self,
        masked: &str,
        utc_hour: i64,
        bucket: HourlyBucket,
        now_ts: f64,
    ) {
        self.upsert_hourly_bucket_inner(masked, utc_hour, bucket, now_ts, true);
    }

    fn upsert_hourly_bucket_inner(
        &mut self,
        masked: &str,
        utc_hour: i64,
        bucket: HourlyBucket,
        now_ts: f64,
        allow_immediate_save: bool,
    ) {
        if self.read_only || !now_ts.is_finite() {
            return;
        }
        let lbl = mask_short_account(masked);
        if lbl.is_empty() {
            return;
        }
        let cur_h = (now_ts / 3600.0).floor() as i64;
        let min_valid_h = cur_h - (MAX_HOURLY_BUCKETS as i64);
        let max_valid_h = cur_h + 1;
        if !(MIN_VALID_UTC_HOUR..=MAX_VALID_UTC_HOUR).contains(&utc_hour)
            || utc_hour < min_valid_h
            || utc_hour > max_valid_h
        {
            return;
        }

        let eff_deg_min = tier_deg_min(&self.account_tier(&lbl));
        let cur_steps = bucket.steps.min(500_000);
        let cur_dk = normalize_degraded_kind(&bucket.deg_kind);
        let is_deg = bucket.degraded || is_major_degraded_kind(&cur_dk);
        let cur_deg_src = if is_deg { bucket.deg_src.min(3) } else { 0 };
        let cur_at = if is_deg {
            bucket.degraded_at.filter(|&v| (1..=500_000).contains(&v))
        } else {
            None
        };
        let cur_m = bucket.main_steps.min(500_000);
        let cur_sub = bucket.sub_steps.min(500_000);
        let cur_lt = bucket.light_steps.min(500_000);
        let cur_p3 = bucket.third_party_steps.min(500_000);
        let cur_uc = bucket.uncached_k.min(500_000_000);

        let canon_key = self
            .hourly_step_buckets
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&lbl))
            .cloned()
            .unwrap_or_else(|| lbl.clone());

        let (updated_bucket, mem_changed, flush_now) = match self
            .hourly_step_buckets
            .get(&canon_key)
            .and_then(|m| m.get(&utc_hour))
        {
            None => {
                let new_dk = merge_degraded_kind("", &cur_dk, is_deg);
                if cur_steps == 0 && !is_deg && new_dk.is_empty() {
                    return;
                }
                (
                    HourlyBucket {
                        steps: cur_steps,
                        degraded: is_deg,
                        degraded_at: cur_at,
                        deg_kind: new_dk,
                        deg_src: cur_deg_src,
                        main_steps: cur_m,
                        sub_steps: cur_sub,
                        light_steps: cur_lt,
                        third_party_steps: cur_p3,
                        uncached_k: cur_uc,
                    },
                    true,
                    true,
                )
            }
            Some(prev) => {
                let prev_steps = prev.steps;
                let prev_deg = prev.degraded;
                let prev_at = if prev_deg { prev.degraded_at } else { None };
                let prev_dk = normalize_degraded_kind(&prev.deg_kind);
                let prev_m = prev.main_steps;
                let prev_sub = prev.sub_steps;
                let prev_lt = prev.light_steps;
                let prev_p3 = prev.third_party_steps;
                let prev_uc = prev.uncached_k;

                let new_steps = prev_steps.max(cur_steps);
                let new_deg = prev_deg || is_deg;
                let new_at = if new_deg {
                    pick_preferred_deg_at(prev_at, cur_at, eff_deg_min)
                } else {
                    None
                };
                let new_dk = merge_degraded_kind(&prev_dk, &cur_dk, new_deg);
                let new_deg_src = if new_deg {
                    merge_deg_src(prev.deg_src, cur_deg_src)
                } else {
                    0
                };
                let new_m = prev_m.max(cur_m);
                let new_sub = prev_sub.max(cur_sub);
                let new_lt = prev_lt.max(cur_lt);
                let new_p3 = prev_p3.max(cur_p3);
                let new_uc = prev_uc.max(cur_uc);

                if new_steps == 0 && !new_deg && new_dk.is_empty() {
                    return;
                }

                let prev_has_meta =
                    prev_m > 0 || prev_sub > 0 || prev_lt > 0 || prev_p3 > 0 || prev_uc > 0;
                let new_has_meta =
                    new_m > 0 || new_sub > 0 || new_lt > 0 || new_p3 > 0 || new_uc > 0;
                let dk_upgraded = deg_kind_rank(&new_dk) > deg_kind_rank(&prev_dk);

                let candidate = HourlyBucket {
                    steps: new_steps,
                    degraded: new_deg,
                    degraded_at: new_at,
                    deg_kind: new_dk,
                    deg_src: new_deg_src,
                    main_steps: new_m,
                    sub_steps: new_sub,
                    light_steps: new_lt,
                    third_party_steps: new_p3,
                    uncached_k: new_uc,
                };
                let changed = candidate != *prev;
                let should_write = new_steps.saturating_sub(prev_steps) >= 25
                    || (new_deg && !prev_deg)
                    || new_at != prev_at
                    || new_deg_src != prev.deg_src
                    || dk_upgraded
                    || (new_has_meta && !prev_has_meta)
                    || new_p3.saturating_sub(prev_p3) >= 25
                    || new_lt.saturating_sub(prev_lt) >= 10
                    || new_uc.saturating_sub(prev_uc) >= 500;

                (candidate, changed, should_write)
            }
        };

        if !mem_changed {
            return;
        }

        let hmap = self
            .hourly_step_buckets
            .entry(canon_key.clone())
            .or_default();
        hmap.insert(utc_hour, updated_bucket);
        hmap.retain(|&hk, _| hk >= min_valid_h);
        if hmap.len() > MAX_HOURLY_BUCKETS {
            let mut keys: Vec<i64> = hmap.keys().copied().collect();
            keys.sort();
            let remove_n = keys.len() - MAX_HOURLY_BUCKETS;
            for &old_hk in &keys[..remove_n] {
                hmap.remove(&old_hk);
            }
        }
        while self.hourly_step_buckets.len() > MAX_ACCOUNTS {
            let oldest = self
                .hourly_step_buckets
                .iter()
                .filter(|(k, _)| *k != &canon_key)
                .min_by_key(|(_, m)| m.keys().max().copied().unwrap_or(-1))
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    self.hourly_step_buckets.remove(&k);
                }
                None => break,
            }
        }

        self.dirty = true;
        if allow_immediate_save && flush_now {
            self.save_own();
        }
    }

    pub fn daily_profiles_for(&self, masked: &str) -> BTreeMap<String, DailyStepProfile> {
        let lbl = mask_short_account(masked);
        let mut out = BTreeMap::new();
        if lbl.is_empty() {
            return out;
        }
        for (k, dmap) in &self.daily_step_profiles {
            if k.eq_ignore_ascii_case(&lbl) {
                for (dk, dv) in dmap {
                    out.insert(dk.clone(), dv.clone());
                }
                break;
            }
        }
        out
    }

    pub fn upsert_daily_profile(
        &mut self,
        masked: &str,
        date_str: &str,
        steps: usize,
        degraded: bool,
        degraded_at: Option<usize>,
    ) {
        if self.read_only || steps == 0 || !is_valid_date_str(date_str) {
            return;
        }
        let lbl = mask_short_account(masked);
        if lbl.is_empty() {
            return;
        }
        let canon_key = self
            .daily_step_profiles
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&lbl))
            .cloned()
            .unwrap_or_else(|| lbl.clone());

        let prev = self
            .daily_step_profiles
            .get(&canon_key)
            .and_then(|m| m.get(date_str))
            .cloned();

        let prev_safe = prev.as_ref().map_or(0, |p| p.safe_steps);
        let prev_max = prev.as_ref().map_or(0, |p| p.max_steps);
        let prev_deg = prev.as_ref().and_then(|p| p.degraded_at);

        let new_max = prev_max.max(steps);
        let mut new_deg = prev_deg;
        if degraded {
            let eff_deg = degraded_at.filter(|&v| v > 0).unwrap_or(steps);
            new_deg = Some(match prev_deg {
                Some(pd) => pd.min(eff_deg),
                None => eff_deg,
            });
        }
        let mut new_safe = prev_safe;
        if let Some(d) = new_deg {
            new_safe = new_safe.min(d.saturating_sub(1));
        } else {
            new_safe = new_safe.max(steps);
        }

        let dirty = match prev {
            None => new_safe >= 50 || new_deg.is_some() || new_max >= 50,
            Some(_) => {
                new_deg != prev_deg
                    || new_safe.saturating_sub(prev_safe) >= 25
                    || new_max.saturating_sub(prev_max) >= 50
            }
        };
        if !dirty {
            return;
        }

        let dmap = self
            .daily_step_profiles
            .entry(canon_key.clone())
            .or_default();
        dmap.insert(
            date_str.to_string(),
            DailyStepProfile {
                safe_steps: new_safe,
                max_steps: new_max,
                degraded_at: new_deg,
            },
        );
        if dmap.len() > MAX_DAILY_DAYS {
            let mut keys: Vec<String> = dmap.keys().cloned().collect();
            keys.sort();
            let remove_n = keys.len() - MAX_DAILY_DAYS;
            for old_k in &keys[..remove_n] {
                dmap.remove(old_k);
            }
        }
        while self.daily_step_profiles.len() > MAX_ACCOUNTS {
            let oldest = self
                .daily_step_profiles
                .iter()
                .filter(|(k, _)| *k != &canon_key)
                .min_by(|(_, a), (_, b)| {
                    let am = a.keys().max().map(String::as_str).unwrap_or("");
                    let bm = b.keys().max().map(String::as_str).unwrap_or("");
                    am.cmp(bm)
                })
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    self.daily_step_profiles.remove(&k);
                }
                None => break,
            }
        }

        self.dirty = true;
        self.save_own();
    }
}

fn parse_cockpit_log_file(path: &Path) -> Vec<(f64, String)> {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    const MAX_COCKPIT_TAIL_BYTES: u64 = 4 * 1024 * 1024;
    let Ok(mut fh) = fs::File::open(path) else {
        return Vec::new();
    };
    let size = fh.metadata().map(|m| m.len()).unwrap_or(0);
    let mut skip_first = false;
    if size > MAX_COCKPIT_TAIL_BYTES {
        if fh.seek(SeekFrom::Start(size - MAX_COCKPIT_TAIL_BYTES)).is_ok() {
            skip_first = true;
        }
    }
    let mut reader = BufReader::with_capacity(64 * 1024, fh);
    let mut rows = Vec::new();
    let mut line_buf = Vec::with_capacity(512);
    loop {
        line_buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line_buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        if skip_first {
            skip_first = false;
            continue;
        }
        let line = String::from_utf8_lossy(&line_buf);
        if let Some(ev) = parse_cockpit_switch_line(line.trim_end_matches(&['\r', '\n'][..])) {
            rows.push(ev);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("agy_ledger_{tag}_{}_{}", std::process::id(), nonce));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_and_writes_both_bare_int_and_object_hourly_buckets_with_privacy() {
        let td = make_temp_dir("compat");
        let ledger_path = td.join("account_ledger.json");
        let now_ts: f64 = 1_760_000_000.0;
        let cur_h = (now_ts / 3600.0).floor() as i64;
        let h_bare = cur_h - 5;
        let h_obj = cur_h - 4;
        let h_single = cur_h - 3;

        let mut hourly_acct = Map::new();
        hourly_acct.insert(h_bare.to_string(), Value::from(120));
        hourly_acct.insert(
            h_obj.to_string(),
            serde_json::json!({"s": 450, "d": true, "at": 880, "dk": "t2", "m": 300, "sub": 150, "lt": 50, "p3": 20, "uc": 9000}),
        );
        hourly_acct.insert(
            h_single.to_string(),
            serde_json::json!({"s": 60, "dk": "t1_single"}),
        );
        let mut hourly_root = Map::new();
        hourly_root.insert("alice123@example.com".to_string(), Value::Object(hourly_acct));

        let seed = serde_json::json!({
            "version": 1,
            "events": [
                {"ts": now_ts - 3600.0, "label": "alice123@example.com"}
            ],
            "account_tiers": {
                "alice123@example.com": {"tier": "g1-ultra-tier", "updated_at": now_ts as i64}
            },
            "hourly_step_buckets": Value::Object(hourly_root),
            "daily_step_profiles": {
                "al***3": {
                    "2026-10-01": {"safe_steps": 1400, "max_steps": 1400, "degraded_at": null}
                }
            },
            "rule_change_timestamps": [now_ts - 1000.0]
        });
        fs::write(&ledger_path, serde_json::to_string_pretty(&seed).unwrap()).unwrap();

        let mut ledger = AccountSwitchLedger::new(
            ledger_path.clone(),
            td.join("cockpit_logs"),
            td.join("GEMINI.md"),
            false,
        );

        assert_eq!(ledger.account_tier("al***3"), "ultra");
        let buckets = ledger.hourly_buckets_for("al***3");
        assert_eq!(buckets[&h_bare].steps, 120);
        assert!(!buckets[&h_bare].degraded);

        assert_eq!(buckets[&h_obj].steps, 450);
        assert!(buckets[&h_obj].degraded);
        assert_eq!(buckets[&h_obj].degraded_at, Some(880));
        assert_eq!(buckets[&h_obj].deg_kind, "t2");
        assert_eq!(buckets[&h_obj].main_steps, 300);
        assert_eq!(buckets[&h_obj].third_party_steps, 20);
        assert_eq!(buckets[&h_obj].uncached_k, 9000);

        // t1_single loads with degraded=false and dk="t1_single"
        assert!(!buckets[&h_single].degraded);
        assert_eq!(buckets[&h_single].deg_kind, "t1_single");

        // Upsert pure bare bucket and flush; verify raw email NEVER appears on disk
        ledger.upsert_hourly_bucket(
            "alice123@example.com",
            cur_h - 2,
            HourlyBucket {
                steps: 77,
                ..Default::default()
            },
            now_ts,
        );
        ledger.flush();

        let on_disk = fs::read_to_string(&ledger_path).unwrap();
        assert!(!on_disk.contains("alice123@example.com"));
        let parsed: Value = serde_json::from_str(&on_disk).unwrap();
        assert_eq!(parsed["version"], 1);
        // Compact bare integer serialized for pure step bucket
        assert_eq!(
            parsed["hourly_step_buckets"]["al***3"][(cur_h - 2).to_string()],
            Value::from(77)
        );
        // Detailed object serialized for degraded bucket
        assert_eq!(
            parsed["hourly_step_buckets"]["al***3"][h_obj.to_string()]["d"],
            Value::Bool(true)
        );

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn merges_cockpit_switch_logs_and_respects_read_only() {
        let td = make_temp_dir("cockpit_ro");
        let logs_dir = td.join("cockpit_logs");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::write(
            logs_dir.join("app.log.2026-12-08"),
            "2026-12-08T10:00:00.123456789+08:00 INFO [Antigravity] 写入系统凭据: bob999@example.com\n\
             2026-12-08T11:00:00+08:00 INFO [Antigravity-Core] 写入系统凭据: carol88@example.com\n",
        )
        .unwrap();

        let ledger_path = td.join("account_ledger.json");
        let mut ro = AccountSwitchLedger::new(
            ledger_path.clone(),
            logs_dir,
            td.join("GEMINI.md"),
            true,
        );

        let t_bob = parse_iso_timestamp("2026-12-08T10:30:00+08:00").unwrap();
        let t_carol = parse_iso_timestamp("2026-12-08T11:30:00+08:00").unwrap();
        assert_eq!(ro.account_for_timestamp(t_bob).as_deref(), Some("bo***9"));
        assert_eq!(ro.account_for_timestamp(t_carol).as_deref(), Some("ca***8"));
        assert_eq!(ro.switch_timestamps().len(), 1);
        assert_eq!(ro.available_accounts(), vec!["ca***8".to_string(), "bo***9".to_string()]);

        // read_only=true must NEVER create or write ledger_path
        ro.record_online_account("dave77@example.com", "g1-pro-tier", t_carol + 60.0, None);
        ro.upsert_hourly_bucket(
            "da***7",
            (t_carol / 3600.0).floor() as i64,
            HourlyBucket {
                steps: 100,
                ..Default::default()
            },
            t_carol + 60.0,
        );
        ro.flush();
        assert!(!ledger_path.exists());

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn v812_carry_forward_anchor_corrupt_backup_and_small_bucket_memory_update() {
        let td = make_temp_dir("v812_ledger");
        let ledger_path = td.join("account_ledger.json");

        // 1. Corrupt ledger must be backed up to `.corrupt.<ts>` and refuse blind overwrite
        fs::write(&ledger_path, "{broken json!!!").unwrap();
        let mut bad = AccountSwitchLedger::new(
            ledger_path.clone(),
            td.join("no_logs"),
            td.join("GEMINI.md"),
            false,
        );
        bad.record_online_account("al***3", "g1-ultra-tier", 1_760_000_000.0, None);
        bad.flush();
        assert_eq!(fs::read_to_string(&ledger_path).unwrap(), "{broken json!!!");
        let has_backup = fs::read_dir(&td)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt."));
        assert!(has_backup, "corrupt ledger should leave a .corrupt. backup");

        // 2. Carry-forward pre-cutoff anchor across >10d retention & immediate in-memory small-delta update
        let good_path = td.join("good_ledger.json");
        let mut led = AccountSwitchLedger::new(
            good_path.clone(),
            td.join("no_logs"),
            td.join("GEMINI.md"),
            false,
        );
        let t0 = 1_760_000_000.0;
        led.record_online_account("al***3", "g1-ultra-tier", t0, None);
        // 15 days later still on same account: anchor from t0 must survive prune!
        let t_later = t0 + 15.0 * 86_400.0;
        led.record_online_account("al***3", "g1-ultra-tier", t_later, None);
        assert_eq!(led.account_for_timestamp(t_later - 86_400.0).as_deref(), Some("al***3"));

        // Small step increments (<25) must immediately reflect in memory even before flush throttle
        let hk = (t_later / 3600.0).floor() as i64;
        led.upsert_hourly_bucket("al***3", hk, HourlyBucket { steps: 10, ..Default::default() }, t_later);
        led.upsert_hourly_bucket("al***3", hk, HourlyBucket { steps: 14, ..Default::default() }, t_later + 2.0);
        let buckets = led.hourly_buckets_for("al***3");
        assert_eq!(buckets.get(&hk).map(|b| b.steps), Some(14));

        // 3. Batch-merge settled historical buckets & hist_backfill_until_h persistence
        let settled_h = hk - 24;
        let mut hist_map: HashMap<String, HashMap<i64, HourlyBucket>> = HashMap::new();
        hist_map.entry("pe***1".to_string()).or_default().insert(
            settled_h - 10,
            HourlyBucket {
                steps: 120,
                main_steps: 100,
                sub_steps: 20,
                ..Default::default()
            },
        );
        led.merge_settled_history_buckets(&hist_map, settled_h, t_later);
        led.set_hist_backfill_until_h(settled_h);
        led.flush();

        let reloaded = AccountSwitchLedger::new(
            good_path.clone(),
            td.join("no_logs"),
            td.join("GEMINI.md"),
            true,
        );
        assert_eq!(reloaded.hist_backfill_until_h(), settled_h);
        assert_eq!(
            reloaded.hourly_buckets_for("pe***1").get(&(settled_h - 10)).map(|b| b.steps),
            Some(120)
        );

        let _ = fs::remove_dir_all(&td);
    }
}
