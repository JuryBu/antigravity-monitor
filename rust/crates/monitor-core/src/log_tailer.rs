//! Incremental tailer and error/proxy-outage state machine for Antigravity Language Server logs.
//! 1:1 port of `core/monitor/log_tailer.py`.

use crate::constants::{
    account_ban_403_matches, attempt_num_re, explicit_http_503_re, full_ts_re,
    hard_403_re, http_503_re, oauth_token_503_re, proxy_eof_re, quota_429_re, retry_re,
    stream_timeout_re, tos_403_re, verify_challenge_403_re, CONTENT_ECHO_IGNORED_SOURCES,
    EXTERNAL_TOOL_IGNORED_SOURCES, LOG_FAST_KEYWORDS, NETWORK_DISCONNECT_MARKERS,
    NON_INFERENCE_403_POLL_MARKERS, NON_INFERENCE_IGNORED_SOURCES, NON_INFERENCE_RPC_MARKERS,
    PROXY_IGNORED_SOURCES, VERIFIED_INFERENCE_SOURCES,
};
use crate::formatting::{mask_email, parse_duration_to_sec, parse_iso_timestamp};
use crate::models::LogEvent;
use chrono::{Datelike, Local, NaiveDate, NaiveTime, TimeZone};
use regex::Regex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::OnceLock;

const DEFAULT_MAX_EVENTS: usize = 1500;
const COLD_START_TAIL_BYTES: u64 = 2 * 1024 * 1024;
const COLD_START_HEAD_PROBE_BYTES: usize = 65_536;
const IGNORED_GID_LRU_CAP: usize = 128;

/// Four-tier log source classification separating inference errors from background watchers/echoes.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceClass {
    ContentEcho = 0,
    NonInference = 1,
    VerifiedInference = 2,
    UnknownSource = 3,
}

/// Compact 1-byte orthogonal timeout attribution stored alongside `LogEvent` (zero String bloat).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeoutKind {
    #[default]
    InferenceServer = 0,
    HeavyMedia = 1,
    ProxyOutage = 2,
    NetworkDisconnect = 3,
    NonInference = 4,
    UnverifiedSource = 5,
}

impl TimeoutKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TimeoutKind::InferenceServer => "inference_server",
            TimeoutKind::HeavyMedia => "heavy_media",
            TimeoutKind::ProxyOutage => "proxy_outage",
            TimeoutKind::NetworkDisconnect => "network_disconnect",
            TimeoutKind::NonInference => "non_inference",
            TimeoutKind::UnverifiedSource => "unverified_source",
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => TimeoutKind::InferenceServer,
            1 => TimeoutKind::HeavyMedia,
            2 => TimeoutKind::ProxyOutage,
            3 => TimeoutKind::NetworkDisconnect,
            4 => TimeoutKind::NonInference,
            5 => TimeoutKind::UnverifiedSource,
            _ => TimeoutKind::UnverifiedSource,
        }
    }

    pub fn counts_toward_server_t2(self) -> bool {
        matches!(self, TimeoutKind::InferenceServer)
    }
}

fn parse_gid_u64(gid: &str) -> Option<u64> {
    if gid.is_empty() {
        return None;
    }
    gid.parse::<u64>().ok()
}

fn is_network_disconnect_text(body: &str, body_low: &str) -> bool {
    contains_any(body_low, NETWORK_DISCONNECT_MARKERS)
        || (body_low.contains("eof")
            || body_low.contains("forcibly closed")
            || body_low.contains("connection reset")
            || body_low.contains("broken pipe")
            || body_low.contains("tls handshake timeout"))
            && proxy_eof_re().is_match(body)
}

fn is_timeout_context_line(is_err_sev: bool, body_low: &str) -> bool {
    is_err_sev
        || body_low.contains("timeout")
        || body_low.contains("timed out")
        || body_low.contains("deadline")
        || body_low.contains("stream ended")
        || body_low.contains("watch")
}

/// Public pure classifier exposed for Wave B diagnostics and unit tests.
pub fn classify_source_class(
    src_base: &str,
    src_low: &str,
    body_low: &str,
    body_low_head80: &str,
) -> SourceClass {
    let is_content_echo = CONTENT_ECHO_IGNORED_SOURCES
        .iter()
        .any(|&ign| src_low.contains(ign) || body_low_head80.contains(ign))
        || body_low.contains("monitor sir_")
        || body_low.contains("llm monitor");
    let is_external_tool = EXTERNAL_TOOL_IGNORED_SOURCES
        .iter()
        .any(|&ign| src_low.contains(ign) || body_low_head80.contains(ign));
    if is_content_echo || is_external_tool {
        return SourceClass::ContentEcho;
    }

    let has_explicit_inference_rpc =
        body_low.contains("streamgeneratecontent") || body_low.contains("generatecontent");
    let is_non_inf_src = NON_INFERENCE_IGNORED_SOURCES
        .iter()
        .any(|&ign| src_low.contains(ign) || body_low_head80.contains(ign));
    let is_non_inf_rpc =
        !has_explicit_inference_rpc && contains_any(body_low, NON_INFERENCE_RPC_MARKERS);
    if is_non_inf_src || is_non_inf_rpc {
        return SourceClass::NonInference;
    }

    if has_explicit_inference_rpc || VERIFIED_INFERENCE_SOURCES.contains(&src_base) {
        return SourceClass::VerifiedInference;
    }
    SourceClass::UnknownSource
}

#[derive(Debug, Clone)]
enum TsToken {
    Glog {
        mm: u32,
        dd: u32,
        h: u32,
        mi: u32,
        s: u32,
        usec: u32,
    },
}

/// Compact bounded LRU map backed by `Vec<(K, V)>` for small caps (<=128).
#[derive(Debug, Clone)]
struct BoundedLru<K, V> {
    entries: Vec<(K, V)>,
    cap: usize,
}

impl<K: PartialEq, V> BoundedLru<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            entries: Vec::new(),
            cap: cap.max(1),
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn contains_key(&self, key: &K) -> bool {
        self.entries.iter().any(|(k, _)| k == key)
    }

    fn insert(&mut self, key: K, val: V) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        }
        self.entries.push((key, val));
        while self.entries.len() > self.cap {
            self.entries.remove(0);
        }
    }
}

/// Incremental seek(offset) tailer with rotation, partial-line, goroutine dedup,
/// 429 block isolation, and cross-endpoint proxy EOF/TLS burst tracking.
pub struct LanguageServerLogTailer {
    log_path: PathBuf,
    max_events: usize,
    offset: u64,
    events: VecDeque<LogEvent>,
    /// Parallel 1-byte timeout metadata strictly aligned with `events` (zero `models.rs` changes in Wave A).
    event_timeout_kinds: VecDeque<TimeoutKind>,
    initialized: bool,
    last_seen_ts: Option<f64>,
    last_seen_ts_token: Option<TsToken>,
    cached_fallback_ts: f64,
    cached_fallback_year: Option<i32>,
    ignored_goroutines: BoundedLru<u64, f64>,
    ignored_timeout_gids: BoundedLru<u64, f64>,
    ignored_non_inference_403_gids: BoundedLru<u64, f64>,
    recent_error_sigs: BoundedLru<(String, String), (f64, String, String, String)>,
    last_event_by_cat: HashMap<String, (f64, String, String)>,
    last_header_gid: String,
    last_header_src: String,
    last_header_content_echo: bool,
    last_header_ignored_non_inf: bool,
    last_header_is_err_context: bool,
    block_emitted_cats: HashSet<String>,
    block_is_quota_429: bool,
    skip_continuation_lines: usize,
    skip_brace_depth: i32,
    skip_allow_ban_403: bool,
    proxy_eof_events: VecDeque<(f64, String, String)>,
    proxy_tls_events: VecDeque<(f64, String, String)>,
    proxy_eof_dedup: BoundedLru<(String, String, i64), f64>,
    proxy_bucket_last_ts: BoundedLru<String, f64>,
    proxy_eof_gid_ts: BoundedLru<String, f64>,
    session_start_ts: f64,
}

fn prefix_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn fnv1a_16(text: &str) -> u16 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in text.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    ((hash ^ (hash >> 16)) & 0xFFFF) as u16
}

fn normalize_timeout_dur_label(raw_dur: &str) -> String {
    if raw_dur.is_empty() {
        return String::new();
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?-u)^(\d+h)?(\d+m)0s$").unwrap());
    let mut norm = if let Some(cap) = re.captures(raw_dur) {
        format!(
            "{}{}",
            cap.get(1).map_or("", |m| m.as_str()),
            &cap[2]
        )
    } else {
        raw_dur.to_string()
    };
    if norm.ends_with("h0m") {
        norm.truncate(norm.len() - 2);
    }
    norm
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|&n| haystack.contains(n))
}

fn is_ignored_log_source(src_low: &str) -> bool {
    contains_any(src_low, CONTENT_ECHO_IGNORED_SOURCES)
        || contains_any(src_low, EXTERNAL_TOOL_IGNORED_SOURCES)
        || contains_any(src_low, NON_INFERENCE_IGNORED_SOURCES)
}

fn has_ban_keyword(low: &str) -> bool {
    low.contains("tos_violation")
        || low.contains("suspended")
        || low.contains("disabled")
        || low.contains("banned")
}

impl LanguageServerLogTailer {
    pub fn new(log_path: PathBuf) -> Self {
        Self::with_max_events(log_path, DEFAULT_MAX_EVENTS)
    }

    pub fn with_max_events(log_path: PathBuf, max_events: usize) -> Self {
        Self {
            log_path,
            max_events: max_events.max(20),
            offset: 0,
            events: VecDeque::with_capacity(max_events.clamp(20, DEFAULT_MAX_EVENTS)),
            event_timeout_kinds: VecDeque::with_capacity(max_events.clamp(20, DEFAULT_MAX_EVENTS)),
            initialized: false,
            last_seen_ts: None,
            last_seen_ts_token: None,
            cached_fallback_ts: -1.0,
            cached_fallback_year: None,
            ignored_goroutines: BoundedLru::new(IGNORED_GID_LRU_CAP),
            ignored_timeout_gids: BoundedLru::new(IGNORED_GID_LRU_CAP),
            ignored_non_inference_403_gids: BoundedLru::new(IGNORED_GID_LRU_CAP),
            recent_error_sigs: BoundedLru::new(64),
            last_event_by_cat: HashMap::new(),
            last_header_gid: String::new(),
            last_header_src: String::new(),
            last_header_content_echo: false,
            last_header_ignored_non_inf: false,
            last_header_is_err_context: false,
            block_emitted_cats: HashSet::new(),
            block_is_quota_429: false,
            skip_continuation_lines: 0,
            skip_brace_depth: 0,
            skip_allow_ban_403: false,
            proxy_eof_events: VecDeque::new(),
            proxy_tls_events: VecDeque::new(),
            proxy_eof_dedup: BoundedLru::new(128),
            proxy_bucket_last_ts: BoundedLru::new(64),
            proxy_eof_gid_ts: BoundedLru::new(128),
            session_start_ts: 0.0,
        }
    }

    pub fn get_session_start_ts(&self) -> f64 {
        self.session_start_ts
    }

    pub fn query_window(&self, since_ts: f64, until_ts: f64) -> Vec<LogEvent> {
        let hi = until_ts + 2.0;
        self.events
            .iter()
            .filter(|ev| ev.timestamp >= since_ts && ev.timestamp <= hi)
            .cloned()
            .collect()
    }

    /// Return `(LogEvent, TimeoutKind)` pairs within `[since_ts, until_ts + 2.0]` for Wave B diagnostics.
    pub fn query_window_with_meta(
        &self,
        since_ts: f64,
        until_ts: f64,
    ) -> Vec<(LogEvent, TimeoutKind)> {
        let hi = until_ts + 2.0;
        self.events
            .iter()
            .zip(self.event_timeout_kinds.iter())
            .filter(|(ev, _)| ev.timestamp >= since_ts && ev.timestamp <= hi)
            .map(|(ev, &tk)| (ev.clone(), tk))
            .collect()
    }

    /// Lookup the orthogonal `TimeoutKind` recorded for `event_key` (defaults to `UnverifiedSource` if missing).
    pub fn timeout_kind_for_key(&self, event_key: &str) -> TimeoutKind {
        self.events
            .iter()
            .zip(self.event_timeout_kinds.iter())
            .find(|(ev, _)| ev.event_key == event_key)
            .map(|(_, &tk)| tk)
            .unwrap_or(TimeoutKind::UnverifiedSource)
    }

    fn reset_state_on_rotation(&mut self) {
        self.offset = 0;
        self.session_start_ts = 0.0;
        self.events.clear();
        self.event_timeout_kinds.clear();
        self.last_seen_ts = None;
        self.last_seen_ts_token = None;
        self.ignored_goroutines.clear();
        self.ignored_timeout_gids.clear();
        self.ignored_non_inference_403_gids.clear();
        self.recent_error_sigs.clear();
        self.last_event_by_cat.clear();
        self.last_header_gid.clear();
        self.last_header_src.clear();
        self.last_header_content_echo = false;
        self.last_header_ignored_non_inf = false;
        self.last_header_is_err_context = false;
        self.block_emitted_cats.clear();
        self.block_is_quota_429 = false;
        self.skip_continuation_lines = 0;
        self.skip_brace_depth = 0;
        self.skip_allow_ban_403 = false;
        self.proxy_eof_events.clear();
        self.proxy_tls_events.clear();
        self.proxy_eof_dedup.clear();
        self.proxy_bucket_last_ts.clear();
        self.proxy_eof_gid_ts.clear();
    }

    fn source_base_name(source: &str) -> String {
        let low = source.trim().to_ascii_lowercase();
        match low.split_once(':') {
            Some((head, _)) => head.to_string(),
            None => low,
        }
    }

    fn classify_proxy_bucket(src_base: &str, body_low: &str) -> &'static str {
        // Root-cause OAuth token refresh & non-inference metadata RPCs FIRST so outer callers
        // (including `machine_generate.go` wrapping `loadCodeAssist: EOF`) never spoof "stream".
        if body_low.contains("oauth2.googleapis.com") {
            return "oauth";
        }
        if body_low.contains("listexperiments")
            || body_low.contains("fetchconfig")
            || body_low.contains("loadcodeassist")
            || body_low.contains("fetchavailablemodels")
        {
            return "experiments";
        }
        if body_low.contains("streamgeneratecontent")
            || body_low.contains("generatecontent")
            || body_low.contains("stream reading error")
            || matches!(src_base, "run.go" | "retry.go" | "machine_generate.go")
        {
            return "stream";
        }
        if body_low.contains("googleusercontent.com") {
            return "profile";
        }
        if body_low.contains("fetchuserinfo")
            || body_low.contains("retrieveuserquotasummary")
            || body_low.contains("oauth2/v2/userinfo")
            || body_low.contains("peopleinfo")
            || src_base == "cache.go"
        {
            return "userinfo";
        }
        if src_base == "user_management.go" {
            return "profile";
        }
        if body_low.contains("play.googleapis.com") {
            return "playlog";
        }
        if body_low.contains("recordtrajectoryanalytics")
            || src_base == "telemetry.go"
            || body_low.contains("clearcut")
        {
            return "telemetry";
        }
        "other_google"
    }

    fn push_proxy_event(queue: &mut VecDeque<(f64, String, String)>, item: (f64, String, String)) {
        if queue.len() >= DEFAULT_MAX_EVENTS {
            queue.pop_front();
        }
        queue.push_back(item);
    }

    fn record_proxy_eof_if_matched(
        &mut self,
        ts: f64,
        goroutine_id: &str,
        src_base: &str,
        body: &str,
        body_low: &str,
    ) {
        if src_base == "errorreport.go" {
            return;
        }
        if !(body_low.contains("googleapis.com")
            || body_low.contains("googleusercontent.com")
            || body_low.contains("stream reading error")
            || body_low.contains("streamgeneratecontent")
            || body_low.contains("fetchuserinfo"))
        {
            return;
        }
        if !proxy_eof_re().is_match(body) {
            return;
        }
        let bucket = Self::classify_proxy_bucket(src_base, body_low);
        let gid_tag = if !goroutine_id.is_empty() {
            goroutine_id
        } else {
            src_base
        };

        let dedup_key = if bucket == "stream" {
            let k = ("stream".to_string(), gid_tag.to_string(), ts as i64);
            if self.proxy_eof_dedup.contains_key(&k) {
                return;
            }
            Some(k)
        } else {
            if let Some(&prev_b_ts) = self.proxy_bucket_last_ts.get(&bucket.to_string()) {
                if (ts - prev_b_ts).abs() <= 2.0 {
                    return;
                }
            }
            None
        };

        if !goroutine_id.is_empty() {
            if let Some(&prev_gid_ts) = self.proxy_eof_gid_ts.get(&goroutine_id.to_string()) {
                if (ts - prev_gid_ts).abs() <= 2.0 {
                    return;
                }
            }
        }

        if let Some(k) = dedup_key {
            self.proxy_eof_dedup.insert(k, ts);
        } else {
            self.proxy_bucket_last_ts.insert(bucket.to_string(), ts);
        }
        if !goroutine_id.is_empty() {
            self.proxy_eof_gid_ts.insert(goroutine_id.to_string(), ts);
        }

        Self::push_proxy_event(
            &mut self.proxy_eof_events,
            (ts, bucket.to_string(), gid_tag.to_string()),
        );
        if body_low.contains("tls handshake timeout") {
            Self::push_proxy_event(
                &mut self.proxy_tls_events,
                (ts, bucket.to_string(), gid_tag.to_string()),
            );
        }
    }

    fn mark_ignored_goroutine(&mut self, goroutine_id: &str, ts: f64) {
        if let Some(gid) = parse_gid_u64(goroutine_id) {
            self.ignored_goroutines.insert(gid, ts);
        }
    }

    fn is_recent_ignored_goroutine(&self, goroutine_id: &str, ts: f64, window_sec: f64) -> bool {
        let Some(gid) = parse_gid_u64(goroutine_id) else {
            return false;
        };
        self.ignored_goroutines
            .get(&gid)
            .is_some_and(|&prev| (ts - prev).abs() <= window_sec)
    }

    fn mark_ignored_timeout_goroutine(&mut self, goroutine_id: &str, ts: f64) {
        if let Some(gid) = parse_gid_u64(goroutine_id) {
            self.ignored_timeout_gids.insert(gid, ts);
        }
    }

    fn is_recent_ignored_timeout_goroutine(
        &self,
        goroutine_id: &str,
        ts: f64,
        window_sec: f64,
    ) -> bool {
        let Some(gid) = parse_gid_u64(goroutine_id) else {
            return false;
        };
        self.ignored_timeout_gids
            .get(&gid)
            .is_some_and(|&prev| (ts - prev).abs() <= window_sec)
    }

    fn mark_ignored_403_goroutine(&mut self, goroutine_id: &str, ts: f64) {
        if let Some(gid) = parse_gid_u64(goroutine_id) {
            self.ignored_non_inference_403_gids.insert(gid, ts);
        }
    }

    fn is_recent_ignored_403_goroutine(
        &self,
        goroutine_id: &str,
        ts: f64,
        window_sec: f64,
    ) -> bool {
        let Some(gid) = parse_gid_u64(goroutine_id) else {
            return false;
        };
        self.ignored_non_inference_403_gids
            .get(&gid)
            .is_some_and(|&prev| (ts - prev).abs() <= window_sec)
    }

    fn mark_error_sig(
        &mut self,
        goroutine_id: &str,
        category: &str,
        ts: f64,
        source_base: &str,
        attempt_num: &str,
        body_low_sig: &str,
    ) {
        if !goroutine_id.is_empty() {
            self.recent_error_sigs.insert(
                (goroutine_id.to_string(), category.to_string()),
                (
                    ts,
                    source_base.to_string(),
                    attempt_num.to_string(),
                    body_low_sig.to_string(),
                ),
            );
        }
    }

    fn is_cross_layer_echo(
        &self,
        goroutine_id: &str,
        category: &str,
        ts: f64,
        source_base: &str,
        attempt_num: &str,
        body_low_sig: &str,
        window_sec: f64,
    ) -> bool {
        if goroutine_id.is_empty() {
            return false;
        }
        let Some((prev_ts, prev_src, prev_attempt, prev_body)) = self
            .recent_error_sigs
            .get(&(goroutine_id.to_string(), category.to_string()))
        else {
            return false;
        };
        if (ts - *prev_ts).abs() > window_sec {
            return false;
        }
        if !attempt_num.is_empty() && !prev_attempt.is_empty() && attempt_num != prev_attempt {
            return false;
        }
        if source_base == "errorreport.go" && !prev_src.is_empty() && prev_src != "errorreport.go" {
            return true;
        }
        if !prev_src.is_empty() && !source_base.is_empty() && prev_src != source_base {
            return true;
        }
        // Same-goroutine nested errorreport.go wrapper unwrap echo within 0.5s
        // (e.g. "agent executor error: <err>" followed 5ms later by "<err>").
        // Distinct messages on the same goroutine (e.g. account_disabled vs account banned) never contain each other.
        if source_base == "errorreport.go"
            && prev_src == "errorreport.go"
            && (ts - *prev_ts).abs() <= 0.5
            && !prev_body.is_empty()
            && !body_low_sig.is_empty()
        {
            if prev_body == body_low_sig
                || (body_low_sig.len() >= 24 && prev_body.contains(body_low_sig))
                || (prev_body.len() >= 24 && body_low_sig.contains(prev_body.as_str()))
            {
                return true;
            }
        }
        false
    }

    fn fallback_year(&mut self, fallback_ts: f64) -> Option<i32> {
        if self.cached_fallback_year.is_none() || self.cached_fallback_ts != fallback_ts {
            let sec = fallback_ts.floor() as i64;
            self.cached_fallback_year = Local.timestamp_opt(sec, 0).single().map(|dt| dt.year());
            self.cached_fallback_ts = fallback_ts;
        }
        self.cached_fallback_year
    }

    fn materialize_ts_token(&mut self, token: &TsToken, fallback_ts: f64) -> Option<f64> {
        match *token {
            TsToken::Glog {
                mm,
                dd,
                h,
                mi,
                s,
                usec,
            } => {
                let year = self.fallback_year(fallback_ts)?;
                let time = NaiveTime::from_hms_micro_opt(h, mi, s, usec)?;
                // Handle leap-day 02/29 when reading previous leap year logs in a non-leap year (e.g. 2025-01-01 reading 2024-02-29)
                let (mut date, mut used_prev_year) = match NaiveDate::from_ymd_opt(year, mm, dd) {
                    Some(d) => (d, false),
                    None => (NaiveDate::from_ymd_opt(year - 1, mm, dd)?, true),
                };
                let ndt = date.and_time(time);
                let dt = Local.from_local_datetime(&ndt).earliest()?;
                let mut ts_val =
                    (dt.timestamp() as f64) + (dt.timestamp_subsec_micros() as f64) / 1e6;
                if !used_prev_year && ts_val > fallback_ts + 86_400.0 {
                    date = NaiveDate::from_ymd_opt(year - 1, mm, dd)?;
                    used_prev_year = true;
                    let prev_ndt = date.and_time(time);
                    let prev_dt = Local.from_local_datetime(&prev_ndt).earliest()?;
                    ts_val = (prev_dt.timestamp() as f64)
                        + (prev_dt.timestamp_subsec_micros() as f64) / 1e6;
                }
                let _ = used_prev_year;
                Some(ts_val)
            }
        }
    }

    fn resolve_effective_ts(&mut self, fallback_ts: f64, is_cold_start: bool) -> f64 {
        if self.last_seen_ts.is_none() {
            if let Some(tok) = self.last_seen_ts_token.take() {
                self.last_seen_ts = self.materialize_ts_token(&tok, fallback_ts);
            }
        }
        if let Some(ts) = self.last_seen_ts {
            return ts;
        }
        if is_cold_start {
            0.0
        } else {
            fallback_ts
        }
    }

    /// Returns `(has_header_ts, lazy_token, eager_ts, severity_ch, gid, source, body)`.
    fn split_header_meta_lazy<'a>(
        &mut self,
        line: &'a str,
        fallback_ts: f64,
    ) -> (
        bool,
        Option<TsToken>,
        Option<f64>,
        Option<char>,
        &'a str,
        &'a str,
        &'a str,
    ) {
        let bytes = line.as_bytes();
        // Fast zero-regex ASCII parser for glog header: `[IWEF]mmdd HH:MM:SS[.uuuuuu] gid source] body`
        let work_line = if bytes.starts_with(b"ERROR:") {
            if let Some(pos) = line.find("google.Init:") {
                line[pos + "google.Init:".len()..].trim_start()
            } else {
                line
            }
        } else {
            line
        };
        let wb = work_line.as_bytes();
        if wb.len() >= 18
            && matches!(wb[0], b'I' | b'W' | b'E' | b'F')
            && wb[1].is_ascii_digit()
            && wb[2].is_ascii_digit()
            && wb[3].is_ascii_digit()
            && wb[4].is_ascii_digit()
            && wb[5] == b' '
            && wb[8] == b':'
            && wb[11] == b':'
        {
            let sev = Some(wb[0] as char);
            let d2 = |a: u8, b: u8| -> u32 { ((a - b'0') as u32) * 10 + ((b - b'0') as u32) };
            let mm = d2(wb[1], wb[2]);
            let dd = d2(wb[3], wb[4]);
            let h = if wb[6].is_ascii_digit() && wb[7].is_ascii_digit() { d2(wb[6], wb[7]) } else { 99 };
            let mi = if wb[9].is_ascii_digit() && wb[10].is_ascii_digit() { d2(wb[9], wb[10]) } else { 99 };
            let s = if wb[12].is_ascii_digit() && wb[13].is_ascii_digit() { d2(wb[12], wb[13]) } else { 99 };
            let mut p = 14usize;
            let mut usec = 0u32;
            if p < wb.len() && wb[p] == b'.' {
                p += 1;
                let fstart = p;
                while p < wb.len() && wb[p].is_ascii_digit() {
                    p += 1;
                }
                let flen = (p - fstart).min(6);
                let mut mul = 100_000u32;
                for &b in &wb[fstart..fstart + flen] {
                    usec += ((b - b'0') as u32) * mul;
                    mul /= 10;
                }
            }
            while p < wb.len() && (wb[p] == b' ' || wb[p] == b'\t') {
                p += 1;
            }
            let gid_start = p;
            while p < wb.len() && wb[p].is_ascii_digit() {
                p += 1;
            }
            let gid_end = p;
            if gid_end > gid_start && p < wb.len() && (wb[p] == b' ' || wb[p] == b'\t') {
                while p < wb.len() && (wb[p] == b' ' || wb[p] == b'\t') {
                    p += 1;
                }
                let src_start = p;
                let max_bracket = (src_start + 160).min(wb.len());
                if let Some(rel_br) = wb[src_start..max_bracket].iter().position(|&b| b == b']') {
                    let br_pos = src_start + rel_br;
                    let gid = &work_line[gid_start..gid_end];
                    let source = &work_line[src_start..br_pos];
                    let body = work_line[br_pos + 1..].trim_start_matches(|c| c == ' ' || c == '\t');
                    if (1..=12).contains(&mm)
                        && (1..=31).contains(&dd)
                        && h <= 23
                        && mi <= 59
                        && s <= 59
                    {
                        let tok = TsToken::Glog { mm, dd, h, mi, s, usec };
                        if dd >= 29 && matches!(mm, 2 | 4 | 6 | 9 | 11) {
                            match self.materialize_ts_token(&tok, fallback_ts) {
                                Some(ts_val) => return (true, None, Some(ts_val), sev, gid, source, body),
                                None => return (false, None, None, sev, gid, source, body),
                            }
                        }
                        return (true, Some(tok), None, sev, gid, source, body);
                    }
                    return (false, None, None, sev, gid, source, body);
                }
            }
        }

        // Only check full ISO/Go slash timestamp on lines whose first 36 bytes actually contain a year!
        if bytes.len() >= 19 {
            let probe_end = bytes.len().min(36);
            let has_year = bytes[..probe_end].windows(2).any(|w| w == b"20" || w == b"19");
            if has_year {
                let mut cap_end = bytes.len().min(64);
                while cap_end < bytes.len() && !line.is_char_boundary(cap_end) {
                    cap_end += 1;
                }
                if let Some(cap) = full_ts_re().captures(&line[..cap_end]) {
                    let iso_norm = format!("{}-{}-{}T{}", &cap[1], &cap[2], &cap[3], &cap[4]);
                    let ts_end = cap.get(4).map_or(0, |m| m.end());
                    let body = line[ts_end..].trim_start_matches(|c| c == ' ' || c == '\t');
                    if let Some(parsed) = parse_iso_timestamp(&iso_norm) {
                        return (true, None, Some(parsed), None, "", "", body);
                    }
                    return (false, None, None, None, "", "", body);
                }
            }
        }

        (false, None, None, None, "", "", line)
    }

    pub fn poll(&mut self, now_ts: f64) {
        if !self.log_path.is_file() {
            self.offset = 0;
            self.session_start_ts = 0.0;
            self.initialized = true;
            return;
        }
        let Ok(meta) = fs::metadata(&self.log_path) else {
            return;
        };
        let size = meta.len();

        if size < self.offset {
            self.reset_state_on_rotation();
        }
        if size == self.offset && self.initialized {
            return;
        }

        let is_cold_start = !self.initialized;
        let mut discard_first_partial = false;
        let mut jumped_stream = false;
        const STEADY_MAX_CATCHUP_BYTES: u64 = 4 * 1024 * 1024;
        if is_cold_start && size > COLD_START_TAIL_BYTES {
            self.offset = size - COLD_START_TAIL_BYTES;
            discard_first_partial = true;
            jumped_stream = true;
        } else if !is_cold_start && size.saturating_sub(self.offset) > STEADY_MAX_CATCHUP_BYTES {
            // Bound single-poll steady-state catch-up (e.g. post-sleep / log storm) so GUI RAM stays <25 MB
            self.offset = size - COLD_START_TAIL_BYTES;
            discard_first_partial = true;
            jumped_stream = true;
        }

        if jumped_stream {
            // Break stale multiline continuation context across skipped bytes
            self.last_header_gid.clear();
            self.last_header_src.clear();
            self.last_header_content_echo = false;
            self.last_header_ignored_non_inf = false;
            self.last_header_is_err_context = false;
            self.block_emitted_cats.clear();
            self.block_is_quota_429 = false;
            self.skip_continuation_lines = 0;
            self.skip_brace_depth = 0;
            self.skip_allow_ban_403 = false;
        }

        let mut chunk = Vec::new();
        {
            let Ok(mut fh) = File::open(&self.log_path) else {
                return;
            };
            if is_cold_start && discard_first_partial && self.session_start_ts <= 0.0 {
                let mut head_buf = vec![0u8; COLD_START_HEAD_PROBE_BYTES];
                if let Ok(n) = fh.read(&mut head_buf) {
                    head_buf.truncate(n);
                    let head_text = String::from_utf8_lossy(&head_buf);
                    for h_line in head_text.lines() {
                        if h_line.is_empty() {
                            continue;
                        }
                        let (h_ok, h_tok, h_eager, _, _, _, _) =
                            self.split_header_meta_lazy(h_line, now_ts);
                        if h_ok {
                            let first_ts = h_eager.or_else(|| {
                                h_tok
                                    .as_ref()
                                    .and_then(|t| self.materialize_ts_token(t, now_ts))
                            });
                            if let Some(ts) = first_ts {
                                if ts > 0.0 {
                                    self.session_start_ts = ts;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            // If jumping mid-file, inspect byte at `offset - 1`: if it's already `\n`,
            // `offset` starts cleanly on a line boundary so we must NOT discard the first line!
            if discard_first_partial && self.offset > 0 {
                if fh.seek(SeekFrom::Start(self.offset - 1)).is_ok() {
                    let mut prev_b = [0u8; 1];
                    if fh.read_exact(&mut prev_b).is_ok() && prev_b[0] == b'\n' {
                        discard_first_partial = false;
                    }
                }
            }
            if fh.seek(SeekFrom::Start(self.offset)).is_err() {
                return;
            }
            // Hard cap bytes read per poll to protect RAM under concurrent log growth
            let read_cap = STEADY_MAX_CATCHUP_BYTES + 64 * 1024;
            if fh.take(read_cap).read_to_end(&mut chunk).is_err() {
                return;
            }
        }

        self.initialized = true;
        if chunk.is_empty() {
            return;
        }

        let Some(last_nl) = chunk.iter().rposition(|&b| b == b'\n') else {
            return;
        };
        let mut consumed = &chunk[..=last_nl];
        self.offset += consumed.len() as u64;

        if discard_first_partial {
            let Some(first_nl) = consumed.iter().position(|&b| b == b'\n') else {
                return;
            };
            consumed = &consumed[first_nl + 1..];
        }

        let text = String::from_utf8_lossy(consumed);
        for line in text.lines() {
            if let Some((ev, tk)) = self.parse_line(line, now_ts, is_cold_start) {
                if self.events.len() >= self.max_events {
                    self.events.pop_front();
                    self.event_timeout_kinds.pop_front();
                }
                self.events.push_back(ev);
                self.event_timeout_kinds.push_back(tk);
            }
        }
    }

    fn parse_line(
        &mut self,
        line: &str,
        fallback_ts: f64,
        is_cold_start: bool,
    ) -> Option<(LogEvent, TimeoutKind)> {
        if line.is_empty() {
            return None;
        }
        let low_full = line.to_ascii_lowercase();
        if low_full.contains("tls handshake error")
            || ((low_full.contains("127.0.0.1") || low_full.contains("localhost"))
                && !low_full.contains("googleapis.com")
                && !low_full.contains("googleusercontent.com"))
        {
            if self.session_start_ts <= 0.0 {
                let (h_ok, h_tok, h_eager, _, _, _, _) =
                    self.split_header_meta_lazy(line, fallback_ts);
                if h_ok {
                    let first_ts = h_eager.or_else(|| {
                        h_tok
                            .as_ref()
                            .and_then(|t| self.materialize_ts_token(t, fallback_ts))
                    });
                    if let Some(ts) = first_ts {
                        if ts > 0.0 {
                            self.session_start_ts = ts;
                        }
                    }
                }
            }
            return None;
        }

        let (has_header_ts, ts_token, eager_ts, severity_ch, gid_slice, src_slice, body) =
            self.split_header_meta_lazy(line, fallback_ts);
        let is_continuation = !has_header_ts;
        let goroutine_id: String;
        let source: String;

        if !is_continuation {
            self.last_seen_ts = eager_ts;
            self.last_seen_ts_token = ts_token.clone();
            self.last_header_gid = gid_slice.to_string();
            self.last_header_src = Self::source_base_name(src_slice);
            self.last_header_content_echo = false;
            self.last_header_ignored_non_inf = false;
            self.last_header_is_err_context = false;
            self.block_emitted_cats.clear();
            self.block_is_quota_429 = false;
            self.skip_continuation_lines = 0;
            self.skip_brace_depth = 0;
            self.skip_allow_ban_403 = false;
            if self.session_start_ts <= 0.0 {
                let first_ts = eager_ts.or_else(|| {
                    ts_token
                        .as_ref()
                        .and_then(|t| self.materialize_ts_token(t, fallback_ts))
                });
                if let Some(ts) = first_ts {
                    if ts > 0.0 {
                        self.session_start_ts = ts;
                    }
                }
            }
            goroutine_id = gid_slice.to_string();
            source = src_slice.to_string();
        } else {
            if self.last_header_content_echo {
                return None;
            }
            if self.skip_continuation_lines > 0 {
                self.skip_continuation_lines -= 1;
                let opens = body.bytes().filter(|&b| b == b'{').count() as i32;
                let closes = body.bytes().filter(|&b| b == b'}').count() as i32;
                self.skip_brace_depth += opens - closes;
                let allow_ban_scan = self.skip_allow_ban_403;
                if self.skip_brace_depth <= 0 && body.contains('}') {
                    self.skip_continuation_lines = 0;
                    self.skip_brace_depth = 0;
                    self.skip_allow_ban_403 = false;
                }
                if !(allow_ban_scan && has_ban_keyword(&low_full) && account_ban_403_matches(body))
                {
                    return None;
                }
            } else if self.last_header_ignored_non_inf
                && !(has_ban_keyword(&low_full) && account_ban_403_matches(body))
            {
                return None;
            }
            // Inherit originating goroutine & source base for multi-line JSON error payloads
            goroutine_id = self.last_header_gid.clone();
            source = if src_slice.is_empty() && !self.last_header_src.is_empty() {
                self.last_header_src.clone()
            } else {
                src_slice.to_string()
            };
        }

        let is_err_sev = matches!(severity_ch, Some('E' | 'W' | 'F'));
        let has_event_kw = contains_any(&low_full, LOG_FAST_KEYWORDS);
        if !has_event_kw {
            let src_low_fast = source.to_ascii_lowercase();
            if !is_err_sev
                && (is_continuation || !body.trim_end().ends_with('{'))
                && !contains_any(&low_full, NON_INFERENCE_RPC_MARKERS)
                && (is_continuation || !is_ignored_log_source(&src_low_fast))
                && !low_full.contains("monitor sir_")
                && !low_full.contains("llm monitor")
            {
                return None;
            }
        }

        let src_low = source.to_ascii_lowercase();
        let src_base = Self::source_base_name(&source);
        let body_low = body.to_ascii_lowercase();
        let body_low_head80 = prefix_chars(&body_low, 80);

        let effective_ts = self.resolve_effective_ts(fallback_ts, is_cold_start);

        // Capture cross-endpoint proxy disconnect bursts BEFORE non-inference early returns
        if effective_ts > 0.0
            && !PROXY_IGNORED_SOURCES.contains(&src_base.as_str())
            && !body_low.contains("responseid:")
            && !body_low.contains("context canceled")
            && !body_low.contains("shutting down")
            && (body_low.contains("eof")
                || body_low.contains("forcibly closed")
                || body_low.contains("connection reset")
                || body_low.contains("broken pipe")
                || body_low.contains("tls handshake timeout"))
        {
            self.record_proxy_eof_if_matched(
                effective_ts,
                &goroutine_id,
                &src_base,
                body,
                &body_low,
            );
        }

        let line_err_context = is_err_sev
            || body_low.contains("403")
            || body_low.contains("permission_denied")
            || body_low.contains("error")
            || body_low.contains("failed")
            || body_low.contains("forbidden");
        if !is_continuation {
            self.last_header_is_err_context = line_err_context;
        }
        let is_err_context = line_err_context || (is_continuation && self.last_header_is_err_context);

        let source_class =
            classify_source_class(&src_base, &src_low, &body_low, body_low_head80);
        if source_class == SourceClass::ContentEcho {
            let is_err_like = is_err_sev
                || body_low.contains("error")
                || body_low.contains("failed")
                || body_low.contains("unavailable")
                || body_low.contains("503");
            if !goroutine_id.is_empty() && effective_ts > 0.0 && is_err_like {
                self.mark_ignored_goroutine(&goroutine_id, effective_ts);
            }
            if !goroutine_id.is_empty()
                && effective_ts > 0.0
                && is_timeout_context_line(is_err_sev, &body_low)
            {
                self.mark_ignored_timeout_goroutine(&goroutine_id, effective_ts);
            }
            if !is_continuation {
                self.last_header_content_echo = true;
                if body.trim_end().ends_with('{') {
                    let opens = body.bytes().filter(|&b| b == b'{').count() as i32;
                    let closes = body.bytes().filter(|&b| b == b'}').count() as i32;
                    self.skip_continuation_lines = 64;
                    self.skip_brace_depth = (opens - closes).max(1);
                    self.skip_allow_ban_403 = false;
                }
            }
            return None;
        }

        let is_non_inference_403_poll = src_base == "poll.go"
            && contains_any(&body_low, NON_INFERENCE_403_POLL_MARKERS)
            && (is_err_sev
                || body_low.contains("403")
                || body_low.contains("permission_denied")
                || body_low.contains("failed")
                || body_low.contains("error"))
            && !hard_403_re().is_match(body);

        if is_non_inference_403_poll {
            if !goroutine_id.is_empty() && effective_ts > 0.0 {
                self.mark_ignored_403_goroutine(&goroutine_id, effective_ts);
            }
            if !is_continuation {
                self.last_header_ignored_non_inf = true;
                if body.trim_end().ends_with('{') {
                    let opens = body.bytes().filter(|&b| b == b'{').count() as i32;
                    let closes = body.bytes().filter(|&b| b == b'}').count() as i32;
                    self.skip_continuation_lines = 64;
                    self.skip_brace_depth = (opens - closes).max(1);
                    self.skip_allow_ban_403 = true;
                }
            }
            return None;
        }

        let is_account_ban_403 =
            is_err_context && has_ban_keyword(&body_low) && account_ban_403_matches(body);

        if source_class == SourceClass::NonInference && !is_account_ban_403 {
            let is_err_like = is_err_sev
                || (!body_low.contains("streamgeneratecontent")
                    && !body_low.contains("generatecontent")
                    && contains_any(&body_low, NON_INFERENCE_RPC_MARKERS))
                || body_low.contains("error")
                || body_low.contains("failed")
                || body_low.contains("unavailable")
                || body_low.contains("503")
                || body_low.contains("429")
                || body_low.contains("resource_exhausted")
                || body_low.contains("resourceexhausted");
            if !goroutine_id.is_empty() && effective_ts > 0.0 && is_err_like {
                self.mark_ignored_goroutine(&goroutine_id, effective_ts);
            }
            if !goroutine_id.is_empty()
                && effective_ts > 0.0
                && is_timeout_context_line(is_err_sev, &body_low)
            {
                self.mark_ignored_timeout_goroutine(&goroutine_id, effective_ts);
            }
            if !is_continuation {
                self.last_header_ignored_non_inf = true;
                if body.trim_end().ends_with('{') {
                    let opens = body.bytes().filter(|&b| b == b'{').count() as i32;
                    let closes = body.bytes().filter(|&b| b == b'}').count() as i32;
                    self.skip_continuation_lines = 64;
                    self.skip_brace_depth = (opens - closes).max(1);
                    self.skip_allow_ban_403 = true;
                }
            }
            return None;
        }

        if !has_event_kw {
            return None;
        }

        // Explicit HTTP 429 / user model-quota exhaustion is NOT a server-side 503 / T2 throttling outage.
        if (body_low.contains("429")
            || body_low.contains("exhausted your capacity")
            || body_low.contains("quota will reset"))
            && quota_429_re().is_match(body)
            && !explicit_http_503_re().is_match(body)
        {
            self.block_is_quota_429 = true;
            if !goroutine_id.is_empty() && effective_ts > 0.0 {
                self.mark_ignored_goroutine(&goroutine_id, effective_ts);
            }
        }

        let mut category: Option<&'static str> = None;
        let mut label = String::new();
        let mut parsed_dur_sec: Option<f64> = None;
        let mut is_verify_challenge_403 = false;
        let mut is_proxy_outage_timeout = false;
        let mut timeout_kind = TimeoutKind::InferenceServer;

        let is_net_disconnect = is_network_disconnect_text(body, &body_low);
        let is_retry_line = low_full.contains("attempt ")
            && low_full.contains("failed")
            && retry_re().is_match(line)
            && !body_low.contains("context canceled")
            && !body_low.contains("shutting down");
        let m_to = if body_low.contains("timeout") || body_low.contains("timed out") {
            stream_timeout_re().captures(body)
        } else {
            None
        };

        if (body_low.contains("403")
            || body_low.contains("tos_violation")
            || body_low.contains("permission_denied")
            || body_low.contains("suspended")
            || body_low.contains("disabled")
            || body_low.contains("banned"))
            && tos_403_re().is_match(body)
        {
            category = Some("403");
            if !account_ban_403_matches(body) && verify_challenge_403_re().is_match(body) {
                is_verify_challenge_403 = true;
                label = "403 账号核验挑战 (Verify your account)".to_string();
            } else {
                label = "403 TOS/权限拒绝".to_string();
            }
        } else if is_retry_line && is_net_disconnect {
            // Transport EOF/RST/TLS retries (including `machine_generate.go` EOF retries) are strictly `retry`,
            // never promoted to `timeout` or `503` even if they contain `tls handshake timeout`.
            category = Some("retry");
            label = "代理/EOF 重试".to_string();
        } else if let Some(cap_to) = m_to {
            let is_explicit_stream =
                cap_to.get(1).is_some() || body_low.contains("stream idle timeout");
            let raw_dur = cap_to
                .get(1)
                .or_else(|| cap_to.get(2))
                .map_or("", |m| m.as_str())
                .trim()
                .to_ascii_lowercase();
            let dur_sec = if raw_dur.is_empty() {
                None
            } else {
                parse_duration_to_sec(&raw_dur)
            };
            if !is_explicit_stream && dur_sec.is_some_and(|d| d < 30.0) {
                category = None;
            } else if matches!(source_class, SourceClass::NonInference | SourceClass::ContentEcho) {
                timeout_kind = TimeoutKind::NonInference;
                category = None;
            } else {
                category = Some("timeout");
                parsed_dur_sec = dur_sec;
                let norm_dur = normalize_timeout_dur_label(&raw_dur);
                if is_net_disconnect {
                    timeout_kind = TimeoutKind::NetworkDisconnect;
                    // Mark `is_proxy_outage_timeout` for backward-compatible isolation before Wave B wiring.
                    is_proxy_outage_timeout = true;
                    label = if norm_dur.is_empty() {
                        "网络断连超时".to_string()
                    } else {
                        format!("网络断连超时 ({norm_dur})")
                    };
                } else if source_class == SourceClass::VerifiedInference {
                    timeout_kind = TimeoutKind::InferenceServer;
                    label = if norm_dur.is_empty() {
                        "流超时".to_string()
                    } else {
                        format!("流超时 ({norm_dur})")
                    };
                } else {
                    timeout_kind = TimeoutKind::UnverifiedSource;
                    label = if norm_dur.is_empty() {
                        "未归因流超时".to_string()
                    } else {
                        format!("未归因流超时 ({norm_dur})")
                    };
                }
            }
        } else if !self.block_is_quota_429
            && (body_low.contains("503")
                || body_low.contains("no capacity")
                || body_low.contains("resource_exhausted"))
            && http_503_re().is_match(body)
            && !oauth_token_503_re().is_match(body)
            && !is_net_disconnect
        {
            category = Some("503");
            label = if body_low.contains("no capacity") {
                "服务端 503 No capacity".to_string()
            } else if body_low.contains("resource_exhausted") {
                "服务端 503 资源耗尽".to_string()
            } else {
                "服务端 503 Unavailable".to_string()
            };
        } else if is_retry_line {
            category = Some("retry");
            label = "代理/流断连重试".to_string();
        }

        let cat = category?;
        if effective_ts <= 0.0 {
            return None;
        }
        if is_continuation && self.block_emitted_cats.contains(cat) {
            return None;
        }

        // Suppress follow-up errorreport.go echoes for an ignored non-inference goroutine (never mute real 403)
        if !goroutine_id.is_empty()
            && src_base == "errorreport.go"
            && matches!(cat, "503" | "retry")
            && self.is_recent_ignored_goroutine(&goroutine_id, effective_ts, 3.0)
        {
            return None;
        }
        if !goroutine_id.is_empty()
            && src_base == "errorreport.go"
            && cat == "timeout"
            && self.is_recent_ignored_timeout_goroutine(&goroutine_id, effective_ts, 3.0)
        {
            return None;
        }

        // Suppress narrow errorreport.go echoes exclusively for poll.go cloud-sync scope 403s
        if !goroutine_id.is_empty()
            && src_base == "errorreport.go"
            && cat == "403"
            && !hard_403_re().is_match(body)
            && self.is_recent_ignored_403_goroutine(&goroutine_id, effective_ts, 3.0)
        {
            return None;
        }

        let attempt_num = attempt_num_re()
            .captures(body)
            .and_then(|c| c.get(1))
            .map_or("", |m| m.as_str());

        let body_low_sig = prefix_chars(body_low.trim(), 256);

        if !goroutine_id.is_empty()
            && self.is_cross_layer_echo(
                &goroutine_id,
                cat,
                effective_ts,
                &src_base,
                attempt_num,
                body_low_sig,
                3.0,
            )
        {
            return None;
        }

        // Fallback echo suppression when prior line had no goroutine ID and errorreport.go echoes within 1.5s
        if src_base == "errorreport.go" {
            if let Some((last_ts, last_gid, last_src_base)) = self.last_event_by_cat.get(cat) {
                if (effective_ts - *last_ts).abs() <= 1.5
                    && last_src_base != "errorreport.go"
                    && (last_gid.is_empty() || last_gid == &goroutine_id)
                {
                    return None;
                }
            }
        }

        self.block_emitted_cats.insert(cat.to_string());
        self.mark_error_sig(
            &goroutine_id,
            cat,
            effective_ts,
            &src_base,
            attempt_num,
            body_low_sig,
        );
        self.last_event_by_cat.insert(
            cat.to_string(),
            (effective_ts, goroutine_id, src_base),
        );

        let hm = Local
            .timestamp_opt(effective_ts.floor() as i64, 0)
            .single()
            .map(|dt| dt.format("%H:%M:%S").to_string())
            .unwrap_or_else(|| "00:00:00".to_string());
        let clean_detail = truncate_chars(&mask_email(body.trim()), 96);
        let summary = format!("[{hm}] {label}");
        let event_key = format!(
            "log:{cat}:{}:{:04x}",
            effective_ts as i64,
            fnv1a_16(&clean_detail)
        );
        Some((
            LogEvent {
                timestamp: effective_ts,
                category: cat.to_string(),
                summary,
                event_key,
                model: String::new(),
                duration_sec: parsed_dur_sec,
                is_heavy_media_timeout: false,
                is_proxy_outage_timeout,
                is_verify_challenge_403,
                is_verified_inference_503: cat == "503" && source_class == SourceClass::VerifiedInference,
                is_stage1_bound: false,
                timeout_kind: timeout_kind as u8,
                media_count: 0,
                media_bytes: 0,
                culprit_cid: String::new(),
            },
            timeout_kind,
        ))
    }

    fn scan_proxy_burst_window(
        evs: &[(f64, String, String)],
        window_sec: f64,
        allow_single_stream_burst: bool,
    ) -> (usize, f64, f64, usize) {
        if evs.len() < 3 {
            return (0, 0.0, 0.0, 0);
        }
        let mut best_end_ts = 0.0_f64;
        let mut best_start_ts = 0.0_f64;
        let mut best_count = 0_usize;
        let mut best_buckets = 0_usize;
        let mut left = 0_usize;

        for right in 0..evs.len() {
            let r_ts = evs[right].0;
            while left < right && (r_ts - evs[left].0) > window_sec {
                left += 1;
            }
            let cnt = right - left + 1;
            if cnt < 3 {
                continue;
            }
            let win_slice = &evs[left..=right];
            let mut buckets: HashSet<&str> = HashSet::new();
            let mut stream_gids: HashSet<&str> = HashSet::new();
            for (_, b, g) in win_slice {
                buckets.insert(b.as_str());
                if allow_single_stream_burst && b == "stream" {
                    stream_gids.insert(g.as_str());
                }
            }
            if buckets.len() >= 2 || stream_gids.len() >= 3 {
                if r_ts >= best_end_ts {
                    if best_end_ts > 0.0 && (r_ts - best_end_ts) <= window_sec {
                        best_end_ts = r_ts;
                        best_count = best_count.max(cnt);
                        best_buckets = best_buckets.max(buckets.len());
                    } else {
                        best_start_ts = evs[left].0;
                        best_end_ts = r_ts;
                        best_count = cnt;
                        best_buckets = buckets.len();
                    }
                }
            }
        }
        if best_count < 3 {
            return (0, 0.0, 0.0, 0);
        }
        (best_count, best_start_ts, best_end_ts, best_buckets)
    }

    /// Low-level proxy outage burst detector returning `(count, start_ts, end_ts, buckets, kind)`.
    pub fn get_proxy_outage_detail(
        &self,
        now_ts: f64,
        window_min: i32,
        account_since_ts: f64,
        range_start_ts: Option<f64>,
        range_end_ts: Option<f64>,
        acct_filter: Option<&dyn Fn(f64) -> bool>,
    ) -> (usize, f64, f64, usize, &'static str) {
        let win_end = range_end_ts.unwrap_or(now_ts);
        let default_start = win_end - (window_min.max(1) as f64) * 60.0;
        let cutoff = range_start_ts.unwrap_or(default_start).max(account_since_ts);
        // When caller passes an explicit closed interval `range_end_ts`, honor it strictly without adding +2s slack
        let hi_bound = if range_end_ts.is_some() {
            win_end
        } else {
            win_end + 2.0
        };

        let mut all_evs: Vec<(f64, String, String)> = self
            .proxy_eof_events
            .iter()
            .filter(|(ts, _, _)| {
                *ts >= cutoff && *ts <= hi_bound && acct_filter.map_or(true, |f| f(*ts))
            })
            .cloned()
            .collect();
        all_evs.sort_by(|a, b| a.0.total_cmp(&b.0));

        let mut tls_evs: Vec<(f64, String, String)> = self
            .proxy_tls_events
            .iter()
            .filter(|(ts, _, _)| {
                *ts >= cutoff && *ts <= hi_bound && acct_filter.map_or(true, |f| f(*ts))
            })
            .cloned()
            .collect();
        tls_evs.sort_by(|a, b| a.0.total_cmp(&b.0));

        let eof_res = Self::scan_proxy_burst_window(&all_evs, 60.0, true);
        let tls_res_60 = Self::scan_proxy_burst_window(&tls_evs, 60.0, true);
        let tls_res = Self::scan_proxy_burst_window(&tls_evs, 300.0, false);

        let eof_kind = if eof_res.0 >= 3
            && tls_res_60.0 >= eof_res.0
            && (tls_res_60.2 - eof_res.2).abs() <= 1.0
        {
            "tls_60s"
        } else {
            "eof_60s"
        };

        if eof_res.0 >= 3 && tls_res.0 >= 3 {
            if tls_res.2 > eof_res.2 + 60.0 {
                return (tls_res.0, tls_res.1, tls_res.2, tls_res.3, "tls_5m");
            }
            return (eof_res.0, eof_res.1, eof_res.2, eof_res.3, eof_kind);
        }
        if eof_res.0 >= 3 {
            return (eof_res.0, eof_res.1, eof_res.2, eof_res.3, eof_kind);
        }
        if tls_res.0 >= 3 {
            return (tls_res.0, tls_res.1, tls_res.2, tls_res.3, "tls_5m");
        }
        (0, 0.0, 0.0, 0, "")
    }

    /// Detect a cross-endpoint / multi-stream proxy disconnect or TLS jitter burst.
    /// Returns `(count, note, last_burst_ts, bucket_count)`.
    pub fn get_proxy_outage_info(
        &self,
        now_ts: f64,
        window_min: i32,
        account_since_ts: f64,
        acct_filter: Option<&dyn Fn(f64) -> bool>,
    ) -> (usize, String, f64, usize) {
        let (cnt, _s_ts, e_ts, b_cnt, kind) = self.get_proxy_outage_detail(
            now_ts,
            window_min,
            account_since_ts,
            None,
            None,
            acct_filter,
        );
        if cnt == 0 || e_ts <= 0.0 {
            return (0, String::new(), 0.0, 0);
        }
        let hm_outage = Local
            .timestamp_opt(e_ts.floor() as i64, 0)
            .single()
            .map(|dt| dt.format("%H:%M").to_string())
            .unwrap_or_else(|| "00:00".to_string());
        let is_tls = matches!(kind, "tls_5m" | "tls_60s");
        let brief = if is_tls {
            format!("{cnt}次跨接口TLS超时")
        } else {
            format!("{cnt}次跨接口断连")
        };
        let span = if kind == "tls_5m" { "5m内" } else { "60s内" };
        let note = format!("代理线路疑似断流 ({hm_outage} {span} {brief}，非服务端限流)");
        (cnt, note, e_ts, b_cnt)
    }

    /// Return true iff a stream timeout causally coincides with a verified cross-endpoint proxy
    /// disconnect / TLS wave (right-side lookahead strictly capped at +15s).
    pub fn has_proxy_outage_near_timeout(
        &self,
        timeout_ts: f64,
        dur_sec: Option<f64>,
        account_since_ts: f64,
        acct_filter: Option<&dyn Fn(f64) -> bool>,
    ) -> bool {
        if timeout_ts <= 0.0
            || (self.proxy_eof_events.is_empty() && self.proxy_tls_events.is_empty())
        {
            return false;
        }
        let eff_dur = match dur_sec {
            Some(d) if d.is_finite() && d > 0.0 => d.clamp(60.0, 1800.0),
            _ => 600.0,
        };
        let req_start = timeout_ts - eff_dur;
        let hi_cap = timeout_ts + 15.0;
        let acct_floor = if account_since_ts.is_finite() && account_since_ts > 0.0 {
            account_since_ts
        } else {
            0.0
        };

        // Condition 1: Full cross-endpoint proxy burst occurred inside this stalled stream's lifetime window
        // (tightened from req_start-180s to req_start-30s so an already-finished outage minutes before cannot exempt new timeouts)
        let direct_lo = (req_start - 30.0).max(acct_floor);
        let (cnt_direct, _, _, _, _) = self.get_proxy_outage_detail(
            hi_cap,
            30,
            acct_floor,
            Some(direct_lo),
            Some(hi_cap),
            acct_filter,
        );
        if cnt_direct >= 3 {
            return true;
        }

        // Merge both queues inside [max(timeout-1800, acct_floor), hi_cap]
        let wave_lo = (timeout_ts - 1800.0).max(acct_floor);
        let mut seen_keys: HashSet<(i64, String, String)> = HashSet::new();
        let mut merged_evs: Vec<(f64, String, String)> = Vec::new();
        for q in [&self.proxy_eof_events, &self.proxy_tls_events] {
            for (ts, b, g) in q {
                if *ts < wave_lo || *ts > hi_cap {
                    continue;
                }
                if let Some(f) = acct_filter {
                    if !f(*ts) {
                        continue;
                    }
                }
                let dk = ((*ts * 1000.0).round() as i64, b.clone(), g.clone());
                if seen_keys.insert(dk) {
                    merged_evs.push((*ts, b.clone(), g.clone()));
                }
            }
        }
        if merged_evs.is_empty() {
            return false;
        }
        merged_evs.sort_by(|a, b| a.0.total_cmp(&b.0));

        let span_lo = (req_start - 120.0).max(acct_floor);
        let stream_hits: Vec<&(f64, String, String)> = merged_evs
            .iter()
            .filter(|e| e.0 >= span_lo && e.0 <= hi_cap)
            .collect();
        if stream_hits.is_empty() {
            return false;
        }

        let (cnt_wave, _, outage_e, _, _) = self.get_proxy_outage_detail(
            hi_cap,
            30,
            acct_floor,
            Some(wave_lo),
            Some(hi_cap),
            acct_filter,
        );
        if cnt_wave < 3 || outage_e <= 0.0 {
            return false;
        }

        // Condition 2b: Stream's own lifetime experienced >=2 distinct proxy buckets failing during an active 30m wave
        let stream_buckets: HashSet<&str> = stream_hits.iter().map(|e| e.1.as_str()).collect();
        if stream_buckets.len() >= 2 {
            return true;
        }

        // Condition 2a: Burst ended <=600s before stream start OR continuous <=420s error chain bridges burst to stream
        if outage_e >= req_start - 600.0 {
            return true;
        }
        let first_hit_ts = stream_hits[0].0;
        let chain_ts: Vec<f64> = merged_evs
            .iter()
            .filter(|e| e.0 >= outage_e && e.0 <= first_hit_ts)
            .map(|e| e.0)
            .collect();
        if chain_ts.len() >= 2 && chain_ts.windows(2).all(|w| (w[1] - w[0]) <= 420.0) {
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_log_path(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "agy_mon_log_tailer_{}_{}.log",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn isolates_429_multiline_json_and_suppresses_errorreport_echo() {
        let p = temp_log_path("429_dedup");
        {
            let mut f = File::create(&p).unwrap();
            writeln!(
                f,
                "E1208 10:00:01.100000 101 http_helpers.go:42] streamGenerateContent error: {{"
            )
            .unwrap();
            writeln!(f, r#"  "code": 429,"#).unwrap();
            writeln!(f, r#"  "status": "RESOURCE_EXHAUSTED""#).unwrap();
            writeln!(f, "}}").unwrap();
            writeln!(
                f,
                "E1208 10:00:01.200000 101 errorreport.go:18] RESOURCE_EXHAUSTED on streamGenerateContent"
            )
            .unwrap();
            // Genuine 503 on another goroutine + duplicate errorreport.go echo within 3s -> emit exactly 1
            writeln!(
                f,
                "E1208 10:00:10.000000 202 run.go:88] streamGenerateContent HTTP status 503 No capacity"
            )
            .unwrap();
            writeln!(
                f,
                "E1208 10:00:10.500000 202 errorreport.go:18] HTTP 503 No capacity"
            )
            .unwrap();
            // Non-inference poll.go scope 403 must be ignored
            writeln!(
                f,
                "W1208 10:00:12.000000 303 poll.go:55] cloud projects poll failed: PERMISSION_DENIED code 403 insufficient authentication scopes"
            )
            .unwrap();
            // Real account ban 403 must be emitted
            writeln!(
                f,
                "E1208 10:00:15.000000 404 code_assist_client.go:99] TOS_VIOLATION account suspended"
            )
            .unwrap();
        }
        let now_dt = Local.with_ymd_and_hms(2026, 12, 8, 10, 5, 0).single().unwrap();
        let now_ts = now_dt.timestamp() as f64;
        let mut tailer = LanguageServerLogTailer::new(p.clone());
        tailer.poll(now_ts);
        let evs = tailer.query_window(now_ts - 600.0, now_ts);
        let cats: Vec<&str> = evs.iter().map(|e| e.category.as_str()).collect();
        assert_eq!(cats, vec!["503", "403"]);
        assert!(tailer.get_session_start_ts() > 0.0);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn detects_proxy_eof_burst_and_timeout_proximity() {
        let p = temp_log_path("proxy_eof");
        {
            let mut f = File::create(&p).unwrap();
            writeln!(
                f,
                "E1208 11:00:01.000000 11 cache.go:30] Post \"https://cloudcode-pa.googleapis.com/fetchUserInfo\": unexpected EOF"
            )
            .unwrap();
            writeln!(
                f,
                "E1208 11:00:05.000000 12 telemetry.go:40] Post \"https://play.googleapis.com/log\": connection reset by peer"
            )
            .unwrap();
            writeln!(
                f,
                "E1208 11:00:10.000000 13 run.go:88] streamGenerateContent stream reading error: unexpected EOF"
            )
            .unwrap();
        }
        let now_dt = Local.with_ymd_and_hms(2026, 12, 8, 11, 1, 0).single().unwrap();
        let now_ts = now_dt.timestamp() as f64;
        let to_dt = Local.with_ymd_and_hms(2026, 12, 8, 11, 0, 20).single().unwrap();
        let to_ts = to_dt.timestamp() as f64;

        let mut tailer = LanguageServerLogTailer::new(p.clone());
        tailer.poll(now_ts);
        let (cnt, note, last_ts, buckets) = tailer.get_proxy_outage_info(now_ts, 30, 0.0, None);
        assert_eq!(cnt, 3);
        assert!(buckets >= 2);
        assert!(last_ts > 0.0);
        assert!(note.contains("代理线路疑似断流"));
        assert!(tailer.has_proxy_outage_near_timeout(to_ts, Some(120.0), 0.0, None));
        // Cross-account filter excluding the burst timestamps must NOT leak proxy outage
        let deny_all = |_: f64| false;
        assert!(!tailer.has_proxy_outage_near_timeout(to_ts, Some(120.0), 0.0, Some(&deny_all)));
        assert_eq!(tailer.get_proxy_outage_info(now_ts, 30, 0.0, Some(&deny_all)).0, 0);
        // A timeout far before the burst (>15s right lookahead cap) must NOT match
        assert!(!tailer.has_proxy_outage_near_timeout(to_ts - 600.0, Some(60.0), 0.0, None));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn skips_content_echo_and_ignores_short_non_stream_timeout() {
        let p = temp_log_path("echo_short_to");
        {
            let mut f = File::create(&p).unwrap();
            writeln!(
                f,
                "I1208 12:00:01.000000 50 runner.go:10] user prompt echo {{"
            )
            .unwrap();
            writeln!(f, "  TOS_VIOLATION HTTP 503 No capacity").unwrap();
            writeln!(f, "}}").unwrap();
            writeln!(
                f,
                "W1208 12:00:02.000000 51 client.go:22] local rpc timed out after 5s"
            )
            .unwrap();
            writeln!(
                f,
                "E1208 12:00:03.000000 52 run.go:90] stream idle timeout (10m0s)"
            )
            .unwrap();
        }
        let now_dt = Local.with_ymd_and_hms(2026, 12, 8, 12, 1, 0).single().unwrap();
        let now_ts = now_dt.timestamp() as f64;
        let mut tailer = LanguageServerLogTailer::new(p.clone());
        tailer.poll(now_ts);
        let evs = tailer.query_window(now_ts - 600.0, now_ts);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].category, "timeout");
        assert_eq!(evs[0].duration_sec, Some(600.0));
        assert!(evs[0].summary.contains("流超时 (10m)"));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn verify_challenge_403_dedups_nested_errorreport_and_preserves_distinct_bans() {
        let p = temp_log_path("verify_403_dedup");
        {
            let mut f = File::create(&p).unwrap();
            // 1. Real 5ms nested errorreport.go unwrap pair for Verify your account -> MUST dedup to 1 verify challenge
            writeln!(
                f,
                "ERROR: logging before google.Init: E1211 14:06:55.588970 4325300 errorreport.go:282] agent executor error: generating and executing: transport error (PermissionDenied, HTTP 403): Verify your account to continue.: PERMISSION_DENIED (code 403): Verify your account to continue."
            )
            .unwrap();
            writeln!(
                f,
                "ERROR: logging before google.Init: E1211 14:06:55.593875 4325300 errorreport.go:282] generating and executing: transport error (PermissionDenied, HTTP 403): Verify your account to continue.: PERMISSION_DENIED (code 403): Verify your account to continue."
            )
            .unwrap();
            // 2. Two distinct ban reasons on same goroutine within 10ms -> MUST keep both as hard bans (not verify!)
            writeln!(
                f,
                "ERROR: logging before google.Init: E1211 14:07:10.310000 91002 errorreport.go:307] PERMISSION_DENIED (code 403): account_disabled"
            )
            .unwrap();
            writeln!(
                f,
                "ERROR: logging before google.Init: E1211 14:07:10.320000 91002 errorreport.go:307] PERMISSION_DENIED (code 403): account banned"
            )
            .unwrap();
            // 3. Explicit TOS_VIOLATION even if text mentions verify -> MUST remain hard ban!
            writeln!(
                f,
                "ERROR: logging before google.Init: E1211 14:07:20.100000 91003 errorreport.go:307] PERMISSION_DENIED (code 403): TOS_VIOLATION Verify your account"
            )
            .unwrap();
        }
        let now_dt = Local.with_ymd_and_hms(2026, 12, 11, 14, 10, 0).single().unwrap();
        let now_ts = now_dt.timestamp() as f64;
        let mut tailer = LanguageServerLogTailer::new(p.clone());
        tailer.poll(now_ts);
        let evs = tailer.query_window(now_ts - 600.0, now_ts);
        assert_eq!(evs.len(), 4);
        assert!(evs[0].is_verify_challenge_403);
        assert!(evs[0].summary.contains("403 账号核验挑战 (Verify your account)"));
        assert!(!evs[1].is_verify_challenge_403);
        assert!(!evs[2].is_verify_challenge_403);
        assert!(!evs[3].is_verify_challenge_403);
        assert!(evs[3].summary.contains("403 TOS/权限拒绝"));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn filters_remote_plugin_watch_timeout_and_isolates_errorreport_echo() {
        let p = temp_log_path("plugin_watch_timeout");
        {
            let mut f = File::create(&p).unwrap();
            // 1. Exact production noise line (72/72 false timeouts) + errorreport echo on same goroutine
            writeln!(
                f,
                "E1230 09:00:01.100000 777 remote_plugin_watch.go:316] Remote plugin watch: stream ended: stream idle timeout (1m30s): context deadline exceeded"
            )
            .unwrap();
            writeln!(
                f,
                "E1230 09:00:01.200000 777 errorreport.go:282] stream idle timeout (1m30s): context deadline exceeded"
            )
            .unwrap();
            // 2. Non-inference RPC marker inside `machine_generate.go` (`loadCodeAssist: EOF`) must be dropped
            writeln!(
                f,
                "W1230 09:00:05.000000 778 machine_generate.go:599] Run: attempt 1 failed (Post \"https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist\": EOF), retrying in 4s"
            )
            .unwrap();
            // 3. Real inference EOF retry on `machine_generate.go` must classify ONLY as `retry`
            writeln!(
                f,
                "W1230 09:00:10.000000 779 machine_generate.go:599] Run: attempt 1 failed (Post \"https://cloudcode-pa.googleapis.com/v1internal:streamGenerateContent\": EOF), retrying in 4s"
            )
            .unwrap();
            // 4. Verified inference stream timeout stays `InferenceServer`
            writeln!(
                f,
                "E1230 09:00:20.000000 780 run.go:90] streamGenerateContent stream idle timeout (5m0s)"
            )
            .unwrap();
            // 5. Unknown new source timeout becomes `UnverifiedSource` (awaiting Stage 1 ERROR_MESSAGE proof)
            writeln!(
                f,
                "E1230 09:00:30.000000 781 brand_new_sync.go:42] stream idle timeout (2m0s)"
            )
            .unwrap();
            // 6. Network disconnect timeout on inference path is isolated as `NetworkDisconnect`
            writeln!(
                f,
                "E1230 09:00:40.000000 782 run.go:91] streamGenerateContent stream idle timeout (3m0s): read tcp: connection reset by peer"
            )
            .unwrap();
        }
        let now_dt = Local.with_ymd_and_hms(2026, 12, 30, 9, 5, 0).single().unwrap();
        let now_ts = now_dt.timestamp() as f64;
        let mut tailer = LanguageServerLogTailer::new(p.clone());
        tailer.poll(now_ts);
        let pairs = tailer.query_window_with_meta(now_ts - 600.0, now_ts);
        assert_eq!(pairs.len(), 4, "got: {pairs:?}");
        assert_eq!(pairs[0].0.category, "retry");
        assert!(pairs[0].0.summary.contains("代理/EOF 重试"));
        assert_eq!(pairs[1].0.category, "timeout");
        assert_eq!(pairs[1].1, TimeoutKind::InferenceServer);
        assert!(!pairs[1].0.is_proxy_outage_timeout);
        assert_eq!(pairs[2].0.category, "timeout");
        assert_eq!(pairs[2].1, TimeoutKind::UnverifiedSource);
        assert!(pairs[2].0.summary.contains("未归因流超时"));
        assert_eq!(pairs[3].0.category, "timeout");
        assert_eq!(pairs[3].1, TimeoutKind::NetworkDisconnect);
        assert!(pairs[3].0.is_proxy_outage_timeout);
        assert_eq!(tailer.timeout_kind_for_key(&pairs[1].0.event_key), TimeoutKind::InferenceServer);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn machine_generate_real_503_still_emits_503_and_non_inf_echo_never_mutes_other_gid() {
        let p = temp_log_path("mg_503_gid");
        {
            let mut f = File::create(&p).unwrap();
            writeln!(
                f,
                "E1230 09:10:01.000000 888 remote_plugin_watch.go:316] Remote plugin watch: stream ended: stream idle timeout (1m30s): context deadline exceeded"
            )
            .unwrap();
            // Different goroutine hitting real timeout immediately after must NOT be suppressed
            writeln!(
                f,
                "E1230 09:10:01.200000 889 errorreport.go:282] streamGenerateContent stream idle timeout (5m0s)"
            )
            .unwrap();
            // Genuine HTTP 503 on `machine_generate.go` retry line must still emit `503`, not get swallowed by `retry`
            writeln!(
                f,
                "E1230 09:10:05.000000 890 machine_generate.go:612] Run: attempt 1 failed (streamGenerateContent HTTP status 503 No capacity), retrying in 4s"
            )
            .unwrap();
            // Hard account ban 403 inside a non-inference source must still escape
            writeln!(
                f,
                "E1230 09:10:06.000000 891 remote_plugin_watch.go:320] TOS_VIOLATION account suspended"
            )
            .unwrap();
        }
        let now_dt = Local.with_ymd_and_hms(2026, 12, 30, 9, 15, 0).single().unwrap();
        let now_ts = now_dt.timestamp() as f64;
        let mut tailer = LanguageServerLogTailer::new(p.clone());
        tailer.poll(now_ts);
        let pairs = tailer.query_window_with_meta(now_ts - 600.0, now_ts);
        let cats: Vec<&str> = pairs.iter().map(|(e, _)| e.category.as_str()).collect();
        assert_eq!(cats, vec!["timeout", "503", "403"]);
        assert_eq!(pairs[0].1, TimeoutKind::InferenceServer);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn v812_leap_day_and_exact_closed_proxy_interval() {
        let p = temp_log_path("leap_day_proxy");
        {
            let mut f = File::create(&p).unwrap();
            // Feb 29 line polled on March 1 of a non-leap year (2025 -> falls back to leap year 2024)
            writeln!(
                f,
                "E0229 23:55:00.000000 101 generator.go:90] streamGenerateContent HTTP status 503 No capacity"
            )
            .unwrap();
        }
        let mar1_2025 = Local.with_ymd_and_hms(2025, 3, 1, 0, 5, 0).single().unwrap().timestamp() as f64;
        let mut tailer = LanguageServerLogTailer::new(p.clone());
        tailer.poll(mar1_2025);
        // Should parse 2024-02-29 cleanly without panicking or dropping timestamp
        let feb29_2024 = Local.with_ymd_and_hms(2024, 2, 29, 23, 55, 0).single().unwrap().timestamp() as f64;
        let evs = tailer.query_window_with_meta(feb29_2024 - 60.0, feb29_2024 + 60.0);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0.category, "503");

        // Proxy outage strictly AFTER timeout_ts must NOT retroactively excuse the earlier timeout
        let p2 = temp_log_path("proxy_closed");
        {
            let mut f = File::create(&p2).unwrap();
            writeln!(
                f,
                "E1230 10:00:00.000000 201 errorreport.go:282] streamGenerateContent stream idle timeout (5m0s)"
            )
            .unwrap();
            writeln!(
                f,
                "W1230 10:01:00.000000 202 client.go:50] unexpected EOF connecting to proxy"
            )
            .unwrap();
        }
        let now_ts = Local.with_ymd_and_hms(2026, 12, 30, 10, 5, 0).single().unwrap().timestamp() as f64;
        let mut t2 = LanguageServerLogTailer::new(p2.clone());
        t2.poll(now_ts);
        let pairs2 = t2.query_window_with_meta(now_ts - 600.0, now_ts);
        assert_eq!(pairs2.len(), 1);
        assert!(!pairs2[0].0.is_proxy_outage_timeout, "future proxy EOF must not excuse earlier timeout");
        let _ = fs::remove_file(&p);
        let _ = fs::remove_file(&p2);
    }
}
