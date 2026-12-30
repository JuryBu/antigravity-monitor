//! Main Antigravity Monitor polling engine orchestrating transcripts, SQLite enrichment,
//! WinHTTP quota polling, account ledger, log tailer, adaptive 24h steps, diagnostics,
//! conversation detail reports, and local slot management.
//! 1:1 port of `core/monitor/engine_poll.py` + `engine_transcripts.py` + `engine_detail.py`.

use crate::adaptive_steps::{compute_adaptive_steps_v3, AdaptiveStepsInput};
use crate::config::MonitorConfig;
use crate::constants::{
    history_range_labels, FRESHNESS_RESCUE_WINDOW_SEC, MIN_PROTECT_AGE_MIN,
    T1_CONSEC_MISS_THRESHOLD,
};
use crate::diagnostics::{
    annotate_log_events_with_conversations, compute_robust_conv_tps, evaluate_conv_speed_window,
    evaluate_health, ConvErrorMatchSource, HealthEvalInput,
};
use crate::formatting::{
    clean_model_hint, compute_cacheable_hit_avg, compute_freshness_zone,
    compute_large_ctx_ttft_allowance, compute_scope_avg_tps, format_bytes_human,
    format_freshness_invalid_reason, format_model_name, format_relative_age,
    is_light_immune_model, is_step_discount_light_model, mask_short_account,
    max_plausible_tps_for_model, normalize_model_compare_key, normalize_tier_norm, now_epoch_f64,
    resolve_gen_clean_tps, resolve_model_label, resolve_model_speed_thresholds, TpsStepSample,
};
use crate::freshness_stats::{
    fresh_family_index, hash_cid, observation_gap_sec, survival_outcome, FreshnessStatsStore,
};
use crate::ledger::{
    merge_deg_src, merge_degraded_kind, pick_preferred_deg_at, tier_deg_min, AccountSwitchLedger,
    HourlyBucket,
};
use crate::log_tailer::{LanguageServerLogTailer, TimeoutKind};
use crate::models::{
    AccountQuotaInfo, ConversationDetailReport, ConversationSummary, DetailPoint, GenMetrics,
    LogEvent, ModelPerfStats, MonitorSnapshot, SlotCleanupResult, SlotInventorySnapshot,
    StepRecord,
};
use crate::paths::{default_antigravity_paths, AntigravityPaths};
use crate::quota::{QuotaPollResult, QuotaPoller};
use crate::slot_manager::{clean_old_subagents as run_clean_old_subagents, SlotInventoryScanner};
use crate::sqlite_reader::{
    read_summaries_db, read_vscdb_titles_for, ConversationDbReader, SummaryDbRow,
};
use crate::step_classifier::{
    align_steps_with_gen_history, classify_steps, classify_steps_with_freshness, compute_pressure,
    freshness_sort_key, reconcile_model_switches_from_gens,
};
use crate::transcripts::{scan_recent_freshness_obs, TranscriptCacheEntry, TranscriptScanner};
use chrono::{Datelike, Local, TimeZone, Timelike};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MIN_CACHEABLE_TOKENS: i64 = 32_000;

/// Ultra-compact 24-byte historical event (zero heap pointers, shared between scan & 15d hist).
#[derive(Clone, Copy)]
struct CompactHistEv {
    ts: f64,
    cid_ord: u32,
    uc_tok: u32,
    flags: u8, // 1=t1, 2=sub, 4=hit, 8=abn, 16=lt, 32=p3
}

fn sample_proc_mem_mb() -> (f64, f64) {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
            pmc.cb,
        ) != 0
        {
            (
                pmc.WorkingSetSize as f64 / 1_048_576.0,
                pmc.PeakWorkingSetSize as f64 / 1_048_576.0,
            )
        } else {
            (0.0, 0.0)
        }
    }
}

fn local_midnight_ts(now_ts: f64) -> f64 {
    let sec = now_ts.floor() as i64;
    Local
        .timestamp_opt(sec, 0)
        .earliest()
        .and_then(|dt| dt.date_naive().and_hms_opt(0, 0, 0))
        .and_then(|ndt| Local.from_local_datetime(&ndt).earliest())
        .map(|dt| dt.timestamp() as f64)
        .unwrap_or(now_ts - 86_400.0)
}

fn classify_model_pool(resolved_label: &str, raw_model: &str) -> &'static str {
    let low = format!("{} {}", resolved_label, raw_model).to_ascii_lowercase();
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

fn summaries_db_file_stamp(path: &Path) -> Option<(i128, u64, i128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mt = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let sz = meta.len();
    let wal_path = PathBuf::from(format!("{}-wal", path.to_string_lossy()));
    let (w_mt, w_sz) = std::fs::metadata(&wal_path)
        .ok()
        .map(|wm| {
            let m = wm
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i128)
                .unwrap_or(0);
            (m, wm.len())
        })
        .unwrap_or((0, 0));
    Some((mt, sz, w_mt, w_sz))
}

fn median_sorted(sorted: &[f64]) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some((sorted[mid - 1] + sorted[mid]) * 0.5)
    }
}

fn recompute_conv_eval_stats(
    summary: &mut ConversationSummary,
    scoped_steps: &[StepRecord],
    eval_floor_ts: f64,
) {
    let recent10_start = scoped_steps.len().saturating_sub(10);
    let recent10 = &scoped_steps[recent10_start..];
    let (eval_steps, eval_recent10): (Vec<&StepRecord>, Vec<&StepRecord>) = if eval_floor_ts > 0.0 {
        (
            scoped_steps
                .iter()
                .filter(|s| s.timestamp >= eval_floor_ts - 2.0)
                .collect(),
            recent10
                .iter()
                .filter(|s| s.timestamp >= eval_floor_ts - 2.0)
                .collect(),
        )
    } else {
        (scoped_steps.iter().collect(), recent10.iter().collect())
    };

    let mut consec_miss = 0usize;
    let mut consec_miss_start_step: Option<i64> = eval_steps.last().map(|s| s.step_index);
    for st in eval_steps.iter().rev() {
        if st.classification == "abnormal_miss" {
            consec_miss += 1;
            consec_miss_start_step = Some(st.step_index);
        } else {
            break;
        }
    }

    let mut abnormal_in_r10 = 0usize;
    let mut hit_in_r10 = 0usize;
    let mut first_abn_step: Option<i64> = None;
    let mut last_abn_ts = 0.0_f64;
    let mut wasted_r10 = 0_i64;
    for st in &eval_recent10 {
        if st.classification == "abnormal_miss" {
            abnormal_in_r10 += 1;
            if first_abn_step.is_none() {
                first_abn_step = Some(st.step_index);
            }
            if st.timestamp > last_abn_ts {
                last_abn_ts = st.timestamp;
            }
            wasted_r10 += st.wasted_cold_tokens;
        } else if st.classification == "hit" {
            hit_in_r10 += 1;
        }
    }
    let scoped_wasted_total: i64 = eval_steps
        .iter()
        .filter(|s| s.classification == "abnormal_miss")
        .map(|s| s.wasted_cold_tokens)
        .sum();

    let cacheable_in_r10 = abnormal_in_r10 + hit_in_r10;
    let recent10_hit_ratio = if cacheable_in_r10 > 0 {
        Some(hit_in_r10 as f64 / cacheable_in_r10 as f64)
    } else {
        None
    };
    let (hit_avg10, hit_avg10_n) = compute_cacheable_hit_avg(eval_recent10.iter().copied());

    let mut tail_consec_hits_after_abnormal = 0usize;
    if abnormal_in_r10 > 0 && consec_miss == 0 {
        for st in eval_recent10.iter().rev() {
            if st.classification == "abnormal_miss" {
                break;
            }
            if st.classification == "hit" {
                tail_consec_hits_after_abnormal += 1;
            }
        }
    }

    summary.consec_miss = consec_miss;
    summary.consec_miss_start_step = if consec_miss > 0 { consec_miss_start_step } else { None };
    summary.single_miss = consec_miss == 1;
    summary.wasted_cold_tokens = wasted_r10;
    summary.scoped_wasted_cold_tokens = scoped_wasted_total;
    summary.abnormal_in_recent10 = abnormal_in_r10;
    summary.cacheable_in_recent10 = cacheable_in_r10;
    summary.recent10_hit_ratio = recent10_hit_ratio;
    summary.hit_avg10 = hit_avg10;
    summary.hit_avg10_n = hit_avg10_n;
    summary.first_abnormal_step_in_recent10 = first_abn_step;
    summary.tail_consec_hits_after_abnormal = tail_consec_hits_after_abnormal;
    summary.last_abnormal_ts = last_abn_ts;

    if let Some(latest_st) = scoped_steps.last() {
        if latest_st.classification != "abnormal_miss" {
            summary.freshness_invalid_reason.clear();
        } else if !summary.freshness_invalid_reason.is_empty() {
            summary.freshness_invalid_reason =
                format_freshness_invalid_reason(consec_miss, &summary.latest_cache_reason);
        }
    }
    let eff_rescue = if summary.freshness_rescue_sec > 0 {
        summary.freshness_rescue_sec
    } else {
        FRESHNESS_RESCUE_WINDOW_SEC
    };
    summary.freshness_zone = compute_freshness_zone(
        summary.freshness_remaining_sec,
        &summary.freshness_invalid_reason,
        eff_rescue,
    )
    .to_string();
}

pub struct AntigravityMonitorEngine {
    pub paths: AntigravityPaths,
    pub config: MonitorConfig,
    pub read_only: bool,
    retain_transcript_cache: bool,
    transcripts: TranscriptScanner,
    db_reader: ConversationDbReader,
    log_tailer: LanguageServerLogTailer,
    quota_poller: QuotaPoller,
    ledger: AccountSwitchLedger,
    freshness_store: FreshnessStatsStore,
    freshness_backfilled: bool,
    freshness_last_saved_ts: f64,
    slot_scanner: SlotInventoryScanner,
    last_quota_family: String,
    account_cache: AccountQuotaInfo,
    hub_pid_alive: bool,
    hub_titles: Arc<HashMap<String, String>>,
    model_enum_map: HashMap<String, String>,
    summaries_cache: HashMap<String, SummaryDbRow>,
    summaries_db_stamp: Option<(i128, u64, i128, u64)>,
    summaries_ok: bool,
    summaries_fetched_at: f64,
    vscdb_titles_cache: HashMap<String, String>,
    vscdb_missed_cids: HashSet<String>,
    vscdb_loaded: bool,
    vscdb_fetched_at: f64,
    last_account_poll: f64,
    seen_alert_keys: HashMap<String, f64>,
    last_auto_clean_summary: String,
    last_auto_clean_ts: f64,
    last_periodic_auto_clean_ts: f64,
    offline_since_ts: f64,
    sticky_primary_cid: String,
    sticky_primary_since: f64,
    hist_hourly_cache_key: String,
    hist_hourly_cache_ts: f64,
    hist_hourly_buckets: HashMap<String, HashMap<i64, HourlyBucket>>,
}

impl AntigravityMonitorEngine {
    pub fn new(app_root: PathBuf, config: MonitorConfig, read_only: bool) -> Self {
        let paths = default_antigravity_paths(&app_root);
        Self::with_paths(paths, config, read_only)
    }

    pub fn with_paths(paths: AntigravityPaths, config: MonitorConfig, read_only: bool) -> Self {
        let transcripts = TranscriptScanner::new(
            paths.brain_dir.clone(),
            paths.annotations_dir.clone(),
        );
        let db_reader = ConversationDbReader::new(paths.conversations_dir.clone());
        let log_tailer = LanguageServerLogTailer::new(paths.ls_log_path.clone());
        let quota_poller = QuotaPoller::new(
            paths.daemon_dir.clone(),
            paths.cockpit_quota_db.clone(),
        );
        let ledger = AccountSwitchLedger::new(
            paths.ledger_path.clone(),
            paths.cockpit_logs_dir.clone(),
            paths.global_rules_path.clone(),
            read_only,
        );
        let freshness_store =
            FreshnessStatsStore::load_from_path(&paths.freshness_stats_path).unwrap_or_default();
        let slot_scanner = SlotInventoryScanner::new(
            paths.conversations_dir.clone(),
            paths.brain_dir.clone(),
            paths.summaries_db_path.clone(),
        );
        Self {
            paths,
            config,
            read_only,
            retain_transcript_cache: !read_only,
            transcripts,
            db_reader,
            log_tailer,
            quota_poller,
            ledger,
            freshness_store,
            freshness_backfilled: false,
            freshness_last_saved_ts: 0.0,
            slot_scanner,
            last_quota_family: "gemini".to_string(),
            account_cache: AccountQuotaInfo::default(),
            hub_pid_alive: false,
            hub_titles: Arc::new(HashMap::new()),
            model_enum_map: HashMap::new(),
            summaries_cache: HashMap::new(),
            summaries_db_stamp: None,
            summaries_ok: false,
            summaries_fetched_at: 0.0,
            vscdb_titles_cache: HashMap::new(),
            vscdb_missed_cids: HashSet::new(),
            vscdb_loaded: false,
            vscdb_fetched_at: 0.0,
            last_account_poll: 0.0,
            seen_alert_keys: HashMap::new(),
            last_auto_clean_summary: String::new(),
            last_auto_clean_ts: 0.0,
            last_periodic_auto_clean_ts: 0.0,
            offline_since_ts: 0.0,
            sticky_primary_cid: String::new(),
            sticky_primary_since: 0.0,
            hist_hourly_cache_key: String::new(),
            hist_hourly_cache_ts: 0.0,
            hist_hourly_buckets: HashMap::new(),
        }
    }

    /// Release heavyweight wide-window / offline caches when GUI collapses or switches back to 30m.
    pub fn clear_expanded_caches(&mut self) {
        self.db_reader.clear_full_cache();
        self.vscdb_titles_cache.clear();
        self.vscdb_titles_cache.shrink_to_fit();
        self.vscdb_missed_cids.clear();
        self.vscdb_loaded = false;
    }

    pub fn update_config(&mut self, config: MonitorConfig) {
        self.config = config;
    }

    /// Explicitly control whether in-memory incremental transcript offsets are retained across polls.
    /// Single-shot CLI leaves this `false` when `read_only=true` to minimize peak RAM, while
    /// long-lived desktop GUI workers enable it even under `--readonly` so 2.5s polls stay < 0.5% CPU.
    pub fn set_retain_transcript_cache(&mut self, retain: bool) {
        self.retain_transcript_cache = retain;
    }

    pub fn set_quota_family(&mut self, family: &str) {
        let f = if family.eq_ignore_ascii_case("3p") {
            "3p"
        } else {
            "gemini"
        };
        self.last_quota_family = f.to_string();
    }

    fn refresh_title_caches(&mut self, now: f64) {
        if now - self.summaries_fetched_at >= 5.0 || self.summaries_fetched_at == 0.0 {
            let cur_stamp = summaries_db_file_stamp(&self.paths.summaries_db_path);
            if self.summaries_fetched_at == 0.0 || cur_stamp != self.summaries_db_stamp {
                let (ok, rows) = read_summaries_db(&self.paths.summaries_db_path);
                self.summaries_ok = ok;
                if ok {
                    self.summaries_cache = rows;
                    self.summaries_db_stamp = cur_stamp;
                }
            }
            self.summaries_fetched_at = now;
        }
        // Invalidate & reclaim lazy vscdb cache after 60s so resident RAM stays tiny
        if self.vscdb_loaded && (now - self.vscdb_fetched_at) >= 60.0 {
            self.vscdb_titles_cache.clear();
            self.vscdb_titles_cache.shrink_to_fit();
            self.vscdb_missed_cids.clear();
            self.vscdb_loaded = false;
        }
    }

    fn is_subagent_conv(&self, entry: &TranscriptCacheEntry) -> bool {
        if let Some(row) = self.summaries_cache.get(&entry.cid) {
            // Authoritative summary DB row (1:1 Python engine_transcripts.py:130,146-153):
            // parent_conversation_id or nesting_depth > 0 => subagent; else authoritative main conversation.
            return !row.parent_conversation_id.is_empty() || row.nesting_depth > 0;
        }
        if entry.has_user_explicit {
            return false;
        }
        if entry.has_subagent_marker {
            return true;
        }
        self.db_reader.check_subagent_hint(&entry.cid)
    }

    fn resolve_title_for(&mut self, cid: &str, allow_vscdb_fallback: bool) -> String {
        let t = self.transcripts.resolve_title(
            cid,
            &self.summaries_cache,
            &self.hub_titles,
            &self.vscdb_titles_cache,
        );
        if !t.is_empty() {
            return t;
        }
        // Lazy Tier-3 Hub trajectory title RPC: only for main conversations / parent titles (subagents have no Hub title)
        if !allow_vscdb_fallback {
            return String::new();
        }
        if self.account_cache.online {
            let ht = self.quota_poller.ensure_hub_titles(now_epoch_f64());
            if !ht.is_empty() {
                self.hub_titles = ht;
                if let Some(hit) = self.hub_titles.get(cid) {
                    if !hit.is_empty() {
                        return hit.clone();
                    }
                }
            }
        }
        if self.vscdb_missed_cids.contains(cid) {
            return String::new();
        }
        // Selective single-CID lookup drops the 30MB state.vscdb blob immediately instead of retaining it in RAM
        let mut need = HashSet::with_capacity(1);
        need.insert(cid.to_string());
        let found = read_vscdb_titles_for(&self.paths.vscdb_path, Some(&need));
        self.vscdb_loaded = true;
        self.vscdb_fetched_at = now_epoch_f64();
        if let Some(title) = found.get(cid) {
            if self.vscdb_titles_cache.len() >= 64 {
                self.vscdb_titles_cache.clear();
            }
            self.vscdb_titles_cache
                .insert(cid.to_string(), title.clone());
            return title.clone();
        }
        if self.vscdb_missed_cids.len() < 256 {
            self.vscdb_missed_cids.insert(cid.to_string());
        }
        String::new()
    }

    fn build_conv_summary(
        &mut self,
        entry: &TranscriptCacheEntry,
        is_subagent: bool,
        now: f64,
        switch_timestamps: &[f64],
        rule_timestamps: &[f64],
        account_filter: Option<&dyn Fn(f64) -> bool>,
        range_start_ts: f64,
        eval_floor_ts: f64,
        need_wide_gens: bool,
    ) -> Option<(ConversationSummary, Vec<StepRecord>, Vec<GenMetrics>)> {
        if entry.raw_steps.is_empty() {
            return None;
        }
        let mut all_steps = classify_steps_with_freshness(
            &entry.raw_steps,
            self.config.idle_rewarm_sec.max(60) as i64,
            MIN_CACHEABLE_TOKENS,
            switch_timestamps,
            rule_timestamps,
            Some(&self.model_enum_map),
            true,
            Some(&self.freshness_store),
        );
        if all_steps.is_empty() {
            return None;
        }

        // Pre-check whether any step falls within account + range scope before touching SQLite!
        let keep_mask: Vec<bool> = all_steps
            .iter()
            .map(|st| {
                if st.timestamp <= 0.0 || st.timestamp > now + 5.0 {
                    return false;
                }
                if range_start_ts > 0.0 && st.timestamp < range_start_ts {
                    return false;
                }
                if let Some(f) = account_filter {
                    if !f(st.timestamp) {
                        return false;
                    }
                }
                true
            })
            .collect();
        if !keep_mask.iter().any(|&k| k) {
            return None;
        }

        // Read SQLite gen metrics & align against FULL `all_steps` BEFORE filtering to scoped account/range!
        // Uses `Arc<[GenMetrics]>` for full-history reads to avoid multi-MB vector clones.
        let retain_db = self.retain_transcript_cache;
        let scoped_count = keep_mask.iter().filter(|&&k| k).count();
        let gens_arc: Arc<[GenMetrics]> = if need_wide_gens {
            let wide_limit = ((scoped_count.saturating_mul(2) + 64).max(256)).min(2048);
            let tail_wide = self.db_reader.read_tail_history_ex(&entry.cid, wide_limit);
            let need_full_fallback = scoped_count > 1024
                || (tail_wide.len() >= wide_limit
                    && all_steps.len() > wide_limit
                    && keep_mask.iter().position(|&k| k).is_some_and(|first_k| {
                        all_steps.len().saturating_sub(first_k) > tail_wide.len()
                    }));
            if need_full_fallback {
                self.db_reader.read_full_history_arc(&entry.cid, retain_db)
            } else {
                Arc::from(tail_wide)
            }
        } else {
            let stats_opt = self.db_reader.read_stats_ex(&entry.cid, retain_db);
            let total_rows = stats_opt.as_ref().map_or(0, |s| s.total_gen_rows);
            let recent = stats_opt.map(|s| s.recent_gens).unwrap_or_default();
            if total_rows > recent.len() && !recent.is_empty() {
                let probe = align_steps_with_gen_history(&all_steps, &recent, 12);
                let scoped_tail: Vec<bool> = probe
                    .iter()
                    .zip(keep_mask.iter())
                    .filter(|(_, &k)| k)
                    .map(|(g, _)| g.is_some())
                    .collect();
                let tail_n = scoped_tail.len().min(10);
                let tail_slice = &scoped_tail[scoped_tail.len() - tail_n..];
                let first_matched = tail_slice.iter().position(|&m| m);
                let is_tail_truncated = tail_slice.last().is_some_and(|&m| !m);
                let has_internal_gap = first_matched.is_some_and(|fm| {
                    tail_slice[fm..].iter().any(|&m| !m)
                });
                if is_tail_truncated || has_internal_gap {
                    let wider = self.db_reader.read_tail_history_ex(&entry.cid, 256);
                    if !wider.is_empty() {
                        Arc::from(wider)
                    } else {
                        Arc::from(recent)
                    }
                } else {
                    Arc::from(recent)
                }
            } else {
                Arc::from(recent)
            }
        };
        let gens: &[GenMetrics] = &gens_arc;

        // Match Python ConversationDbReader.read(): max_context_tokens comes strictly from tail 16 gen rows!
        let tail16_start_all = gens.len().saturating_sub(16);
        let max_ctx_from_tail16 = gens[tail16_start_all..]
            .iter()
            .map(|g| g.max_context_tokens)
            .filter(|&m| m > 0)
            .max()
            .unwrap_or(0);
        let fallback_gen_model = gens
            .last()
            .map(|g| g.model_label.clone())
            .filter(|s| !s.is_empty());

        // Reconcile model switches & backfill empty step models against full aligned history
        let full_aligned_idx: Vec<Option<usize>> = if !gens.is_empty() {
            let base_ptr = gens.as_ptr() as usize;
            let stride = std::mem::size_of::<GenMetrics>().max(1);
            let aligned_refs = align_steps_with_gen_history(&all_steps, gens, 12);
            reconcile_model_switches_from_gens(
                &mut all_steps,
                &aligned_refs,
                Some(&self.model_enum_map),
            );
            for (st, g_opt) in all_steps.iter_mut().zip(aligned_refs.iter()) {
                if st.model.is_empty() {
                    if let Some(g) = g_opt {
                        if !g.model_label.is_empty() {
                            st.model = g.model_label.clone();
                        }
                    }
                }
            }
            aligned_refs
                .into_iter()
                .map(|g_opt| g_opt.map(|g| ((g as *const GenMetrics as usize) - base_ptr) / stride))
                .collect()
        } else {
            vec![None; all_steps.len()]
        };

        // Feed live physical cache-survival observations into FreshnessStatsStore (LRU + watermark deduped).
        if all_steps.len() >= 2 {
            let cid_h = hash_cid(&entry.cid);
            let mut prev_idx: Option<usize> = None;
            let mut prev_mkey = String::new();
            for i in 0..all_steps.len() {
                let st = &all_steps[i];
                let m_hint = if !st.model.is_empty() {
                    st.model.as_str()
                } else {
                    ""
                };
                let cur_mkey = if !m_hint.is_empty() {
                    normalize_model_compare_key(m_hint, Some(&self.model_enum_map))
                } else {
                    String::new()
                };
                if let Some(pi) = prev_idx {
                    let prev_st = &all_steps[pi];
                    let is_ooo = st.timestamp > 0.0
                        && prev_st.timestamp > 0.0
                        && st.timestamp < prev_st.timestamp - 5.0;
                    if !is_ooo {
                        let is_boundary = st.is_compact
                            || st.is_revert
                            || st.is_account_switch
                            || st.reason == "model_switch"
                            || st.reason == "rule_change"
                            || st.reason == "first_turn"
                            || st.reason == "small_ctx"
                            || st.reason == "first_cacheable"
                            || (!cur_mkey.is_empty() && !prev_mkey.is_empty() && cur_mkey != prev_mkey);
                        if !is_boundary {
                            if let Some(is_hit) = survival_outcome(
                                prev_st.total_tokens,
                                st.cache_read_tokens,
                                MIN_CACHEABLE_TOKENS,
                            ) {
                                let prev_strm = full_aligned_idx
                                    .get(pi)
                                    .copied()
                                    .flatten()
                                    .and_then(|gi| gens.get(gi))
                                    .and_then(|g| g.streaming_sec);
                                if let Some(gap) = observation_gap_sec(
                                    st.timestamp,
                                    prev_st.timestamp,
                                    prev_strm,
                                    prev_st.output_tokens,
                                ) {
                                    let obs_model = if !prev_st.model.is_empty() {
                                        prev_st.model.as_str()
                                    } else {
                                        m_hint
                                    };
                                    let fam = fresh_family_index(obs_model);
                                    self.freshness_store
                                        .observe(fam, cid_h, st.timestamp, gap, is_hit);
                                }
                            }
                        }
                        prev_idx = Some(i);
                        if !cur_mkey.is_empty() {
                            prev_mkey = cur_mkey;
                        }
                    }
                } else {
                    prev_idx = Some(i);
                    if !cur_mkey.is_empty() {
                        prev_mkey = cur_mkey;
                    }
                }
            }
        }

        // Filter `all_steps` and compact matched `gens` together (zero step cloning + preserves 1:1 alignment for compute_recent_model_stats!)
        let mut scoped_steps: Vec<StepRecord> = Vec::new();
        let mut scoped_gen_idx: Vec<Option<usize>> = Vec::new();
        let mut scoped_gens: Vec<GenMetrics> = Vec::new();
        let mut old_to_new_gen: HashMap<usize, usize> = HashMap::new();
        for ((st, g_idx), keep) in all_steps
            .into_iter()
            .zip(full_aligned_idx.into_iter())
            .zip(keep_mask.into_iter())
        {
            if keep {
                let mapped_g = g_idx.and_then(|oi| {
                    if let Some(&ni) = old_to_new_gen.get(&oi) {
                        Some(ni)
                    } else if let Some(g) = gens.get(oi) {
                        let ni = scoped_gens.len();
                        scoped_gens.push(g.clone());
                        old_to_new_gen.insert(oi, ni);
                        Some(ni)
                    } else {
                        None
                    }
                });
                scoped_steps.push(st);
                scoped_gen_idx.push(mapped_g);
            }
        }
        drop(gens_arc);
        scoped_steps.shrink_to_fit();
        let mut gens = scoped_gens;

        let latest = scoped_steps.last().unwrap().clone();
        let mut model_raw_orig = latest.model.clone();
        if model_raw_orig.is_empty() {
            if let Some(gm) = fallback_gen_model {
                model_raw_orig = gm;
            }
        }
        let model_raw_resolved = resolve_model_label(&model_raw_orig, Some(&self.model_enum_map));
        let model_raw = if !model_raw_resolved.is_empty() {
            model_raw_resolved
        } else {
            model_raw_orig.clone()
        };
        let model_display = format_model_name(&model_raw_orig, Some(&self.model_enum_map));
        let max_ctx = max_ctx_from_tail16;

        // Compute cache metrics over scoped steps (respecting eval_floor_ts strictly, never falling back to stale steps)
        let recent10_start = scoped_steps.len().saturating_sub(10);
        let recent10_slice = &scoped_steps[recent10_start..];
        let (eval_steps, eval_recent10): (Vec<&StepRecord>, Vec<&StepRecord>) =
            if eval_floor_ts > 0.0 {
                (
                    scoped_steps
                        .iter()
                        .filter(|s| s.timestamp >= eval_floor_ts - 2.0)
                        .collect(),
                    recent10_slice
                        .iter()
                        .filter(|s| s.timestamp >= eval_floor_ts - 2.0)
                        .collect(),
                )
            } else {
                (scoped_steps.iter().collect(), recent10_slice.iter().collect())
            };

        let mut consec_miss = 0usize;
        let mut consec_miss_start_step: Option<i64> = None;
        for st in eval_steps.iter().rev() {
            if st.classification == "abnormal_miss" {
                consec_miss += 1;
                consec_miss_start_step = Some(st.step_index);
            } else {
                break;
            }
        }

        let mut abnormal_in_r10 = 0usize;
        let mut hit_in_r10 = 0usize;
        let mut first_abn_step: Option<i64> = None;
        let mut last_abn_ts = 0.0_f64;
        let mut wasted_r10 = 0_i64;
        for st in &eval_recent10 {
            if st.classification == "abnormal_miss" {
                abnormal_in_r10 += 1;
                if first_abn_step.is_none() {
                    first_abn_step = Some(st.step_index);
                }
                if st.timestamp > last_abn_ts {
                    last_abn_ts = st.timestamp;
                }
                wasted_r10 += st.wasted_cold_tokens;
            } else if st.classification == "hit" {
                hit_in_r10 += 1;
            }
        }
        let scoped_wasted_total: i64 = eval_steps
            .iter()
            .filter(|s| s.classification == "abnormal_miss")
            .map(|s| s.wasted_cold_tokens)
            .sum();

        let cacheable_in_r10 = abnormal_in_r10 + hit_in_r10;
        let recent10_hit_ratio = if cacheable_in_r10 > 0 {
            Some(hit_in_r10 as f64 / cacheable_in_r10 as f64)
        } else {
            None
        };
        let (hit_avg10, hit_avg10_n) = compute_cacheable_hit_avg(eval_recent10.iter().copied());

        let mut tail_consec_hits_after_abnormal = 0usize;
        if abnormal_in_r10 > 0 && consec_miss == 0 {
            for st in eval_recent10.iter().rev() {
                if st.classification == "abnormal_miss" {
                    break;
                }
                if st.classification == "hit" {
                    tail_consec_hits_after_abnormal += 1;
                }
            }
        }
        let single_miss = consec_miss == 1;

        // Speed & TTFT from pre-aligned gens (preserves cross-account alignment!)
        let aligned: Vec<Option<&GenMetrics>> = scoped_gen_idx
            .iter()
            .map(|opt_i| opt_i.and_then(|i| gens.get(i)))
            .collect();
        let robust_tps = compute_robust_conv_tps(
            &scoped_steps,
            &aligned,
            Some(&self.model_enum_map),
        );
        let (speed_status, sustained_slow, eff_tps_th, eff_ttft_th, media_exempt, large_ctx_allow) =
            evaluate_conv_speed_window(
                &scoped_steps,
                &aligned,
                max_ctx,
                self.config.slow_tps_threshold,
                self.config.slow_ttft_threshold_sec,
                Some(&self.model_enum_map),
            );

        let tail_start = aligned.len().saturating_sub(10);
        let mut recent_ttfts: Vec<Option<f64>> = Vec::new();
        let mut recent_tps_list: Vec<Option<f64>> = Vec::new();
        let mut valid_ttfts: Vec<f64> = Vec::new();
        let mut last_gen: Option<&GenMetrics> = None;
        for (i, g_opt) in aligned[tail_start..].iter().enumerate() {
            let st_m = clean_model_hint(&scoped_steps[tail_start + i].model);
            if let Some(g) = g_opt {
                last_gen = Some(g);
                recent_ttfts.push(g.ttft_sec);
                if let Some(tf) = g.ttft_sec {
                    valid_ttfts.push(tf);
                }
                let eff_m = if !st_m.is_empty() {
                    st_m
                } else {
                    clean_model_hint(&g.model_label)
                };
                recent_tps_list.push(resolve_gen_clean_tps(g, eff_m, Some(&self.model_enum_map)));
            } else {
                recent_ttfts.push(None);
                recent_tps_list.push(None);
            }
        }
        let ttft_sec = last_gen.and_then(|g| g.ttft_sec);
        let streaming_sec = last_gen.and_then(|g| g.streaming_sec);
        let shard_tag = last_gen.map(|g| g.shard_tag.clone()).unwrap_or_default();
        let ttft_avg_sec = if valid_ttfts.is_empty() {
            None
        } else {
            Some(valid_ttfts.iter().sum::<f64>() / valid_ttfts.len() as f64)
        };
        let ttft_max_sec = valid_ttfts.iter().copied().reduce(f64::max);

        // Dynamic adaptive freshness calculation from FreshnessStatsStore survival curves
        let large_ctx_th = self.config.large_context_threshold.max(32_000) as i64;
        let fresh_curve = *self.freshness_store.curve_for_model(&model_raw);
        let fresh_win = fresh_curve.t_safe;
        let fresh_rescue = fresh_curve.t_rescue;
        let fresh_exp = fresh_curve.t_exp;
        let fresh_basis = if fresh_curve.is_prior {
            "prior".to_string()
        } else {
            "measured".to_string()
        };
        let mut freshness_remaining_sec: Option<i64> = None;
        let mut freshness_invalid_reason = String::new();
        let mut freshness_hit_prob_pct: Option<u8> = None;
        let mut freshness_zone = String::new();
        if latest.total_tokens >= large_ctx_th {
            let elapsed = (now - latest.timestamp).max(0.0);
            let max_display_age = (fresh_exp as f64) + 300.0;
            if latest.classification == "abnormal_miss" && elapsed <= max_display_age {
                freshness_invalid_reason =
                    format_freshness_invalid_reason(consec_miss, &latest.reason);
                freshness_zone = "invalid".to_string();
            } else if elapsed <= max_display_age {
                freshness_remaining_sec = Some(fresh_curve.remaining_sec(elapsed));
                freshness_hit_prob_pct = Some(fresh_curve.hit_prob_pct(elapsed));
                freshness_zone = fresh_curve.zone(elapsed).to_string();
            }
        }

        // Title & Parent metadata (subagents never trigger 30MB state.vscdb full scan for empty titles)
        let title = self.resolve_title_for(&entry.cid, !is_subagent);
        let (parent_id, sub_role) = if let Some(row) = self.summaries_cache.get(&entry.cid) {
            (
                row.parent_conversation_id.clone(),
                if !row.agent_name.is_empty() {
                    row.agent_name.clone()
                } else {
                    entry.subagent_role.clone()
                },
            )
        } else {
            (String::new(), entry.subagent_role.clone())
        };
        let parent_title = if !parent_id.is_empty() {
            self.resolve_title_for(&parent_id, true)
        } else {
            String::new()
        };

        let recent_steps_start = scoped_steps.len().saturating_sub(10);
        let summary = ConversationSummary {
            conversation_id: entry.cid.clone(),
            short_id: entry.cid.chars().take(6).collect(),
            title,
            is_subagent,
            parent_conversation_id: parent_id,
            parent_title,
            subagent_role: sub_role,
            model: model_display,
            model_raw,
            context_tokens: latest.total_tokens,
            max_context_tokens: max_ctx,
            latest_context_delta: latest.context_delta,
            total_step_count: scoped_steps.len(),
            latest_hit_rate: latest.hit_rate,
            latest_cache_reason: latest.reason.clone(),
            latest_cached_in: latest.cache_read_tokens,
            latest_uncached_in: latest.input_tokens,
            latest_timestamp: latest.timestamp,
            recent_steps: scoped_steps[recent_steps_start..].to_vec(),
            consec_miss,
            consec_miss_start_step,
            single_miss,
            wasted_cold_tokens: wasted_r10,
            scoped_wasted_cold_tokens: scoped_wasted_total,
            abnormal_in_recent10: abnormal_in_r10,
            cacheable_in_recent10: cacheable_in_r10,
            recent10_hit_ratio,
            hit_avg10,
            hit_avg10_n,
            first_abnormal_step_in_recent10: first_abn_step,
            tail_consec_hits_after_abnormal,
            last_abnormal_ts: last_abn_ts,
            last_user_input_ts: entry.last_user_input_ts,
            freshness_remaining_sec,
            freshness_invalid_reason,
            freshness_window_sec: fresh_win,
            freshness_rescue_sec: fresh_rescue,
            freshness_expire_sec: fresh_exp,
            freshness_hit_prob_pct,
            freshness_basis: fresh_basis,
            freshness_zone,
            ttft_sec,
            streaming_sec,
            tps: robust_tps.value,
            tps_avg10_n: robust_tps.samples,
            tps_spread_pct: robust_tps.spread_pct,
            tps_regime_shift: robust_tps.regime_shift,
            shard_tag,
            speed_status,
            sustained_slow,
            recent_ttfts,
            recent_tps_list,
            ttft_avg_sec,
            ttft_max_sec,
            effective_slow_tps_th: eff_tps_th,
            effective_slow_ttft_th: eff_ttft_th,
            media_ttft_exempted: media_exempt,
            large_ctx_ttft_allowance_sec: large_ctx_allow,
            active_media_count: latest.active_media_count,
            active_media_bytes: latest.active_media_bytes,
            active_media_images: latest.active_media_images,
            active_media_videos: latest.active_media_videos,
            active_media_audios: latest.active_media_audios,
            active_media_docs: latest.active_media_docs,
            is_carryover_preview: false,
        };
        // Avoid retaining huge gen vectors or duplicate string payloads needlessly after summary extraction
        for st in &mut scoped_steps {
            st.reason = String::new();
        }
        for g in &mut gens {
            g.shard_tag = String::new();
        }
        if gens.len() > 256 && !need_wide_gens {
            let cut = gens.len() - 64;
            gens.drain(..cut);
        }
        gens.shrink_to_fit();
        Some((summary, scoped_steps, gens))
    }

    fn compute_recent_model_stats(
        &self,
        bundles: &[(ConversationSummary, Vec<StepRecord>, Vec<GenMetrics>)],
        cutoff_ts: f64,
        last_t2_error_ts: f64,
        use_full_scoped: bool,
    ) -> Vec<ModelPerfStats> {
        #[derive(Default)]
        struct Acc {
            model_key: String,
            step_count: usize,
            hit_count: usize,
            abnormal_miss_count: usize,
            latest_ts: f64,
            ttfts: Vec<f64>,
            latest_ttft: Option<f64>,
            tps_samples: Vec<(f64, TpsStepSample)>,
            post_t2_steps: usize,
            post_t2_ttfts: Vec<f64>,
            post_t2_latest_ts: f64,
            post_t2_latest_ttft: Option<f64>,
            main_post_steps: usize,
            main_post_ttfts: Vec<f64>,
            main_post_adj_ttfts: Vec<f64>,
            main_post_ts_ttfts: Vec<(f64, f64, f64)>,
            main_media_exempt: usize,
            main_fast_healthy_post: usize,
            main_large_ctx_cal: bool,
        }

        let mut map: HashMap<String, Acc> = HashMap::new();
        for (summary, steps, gens) in bundles {
            let step_slice: &[StepRecord] = if use_full_scoped {
                steps.as_slice()
            } else {
                summary.recent_steps.as_slice()
            };
            let aligned = align_steps_with_gen_history(step_slice, gens, 12);
            let max_ctx_cap = if summary.max_context_tokens > 0 {
                summary.max_context_tokens
            } else {
                512_000
            };
            for (i, st) in step_slice.iter().enumerate() {
                if st.timestamp < cutoff_ts {
                    continue;
                }
                let g_opt = aligned.get(i).copied().flatten();
                let raw_m = if !st.model.is_empty() {
                    st.model.as_str()
                } else {
                    g_opt.map_or(summary.model_raw.as_str(), |g| g.model_label.as_str())
                };
                let label = format_model_name(raw_m, Some(&self.model_enum_map));
                if label.is_empty() || label == "—" {
                    continue;
                }
                let acc = map.entry(label.clone()).or_default();
                if acc.model_key.is_empty() && !raw_m.is_empty() {
                    acc.model_key = normalize_model_compare_key(raw_m, Some(&self.model_enum_map));
                }
                acc.step_count += 1;
                if st.classification == "hit" {
                    acc.hit_count += 1;
                } else if st.classification == "abnormal_miss" {
                    acc.abnormal_miss_count += 1;
                }
                let tf = g_opt.and_then(|g| g.ttft_sec);
                if let Some(v) = tf {
                    acc.ttfts.push(v);
                }
                if st.timestamp >= acc.latest_ts {
                    acc.latest_ts = st.timestamp;
                    if let Some(v) = tf {
                        acc.latest_ttft = Some(v);
                    }
                }
                let p_val = g_opt
                    .and_then(|g| resolve_gen_clean_tps(g, raw_m, Some(&self.model_enum_map)));
                let s_val = g_opt.and_then(|g| g.streaming_sec);
                let g_out = g_opt.map_or(0, |g| g.output_tokens);
                if let Some(tps) = p_val {
                    let eff_out = if g_out > 0 { g_out } else { st.output_tokens };
                    acc.tps_samples.push((
                        st.timestamp,
                        TpsStepSample {
                            tps: Some(tps),
                            streaming_sec: s_val,
                            output_tokens: eff_out,
                        },
                    ));
                }

                if last_t2_error_ts > 0.0 && st.timestamp > last_t2_error_ts + 1.0 {
                    acc.post_t2_steps += 1;
                    if let Some(v) = tf {
                        acc.post_t2_ttfts.push(v);
                        if st.timestamp >= acc.post_t2_latest_ts {
                            acc.post_t2_latest_ts = st.timestamp;
                            acc.post_t2_latest_ttft = Some(v);
                        }
                    }
                    if !summary.is_subagent {
                        acc.main_post_steps += 1;
                        if let Some(raw_t) = tf {
                            let m_th = resolve_model_speed_thresholds(
                                if !raw_m.is_empty() { raw_m } else { &label },
                                self.config.slow_tps_threshold,
                                self.config.slow_ttft_threshold_sec,
                                Some(&self.model_enum_map),
                            );
                            // True low-TPS throttling is NEVER exempted by large-context or media allowance!
                            let is_low_tps = st.output_tokens >= 500
                                && s_val.map_or(true, |s| s >= 1.5)
                                && p_val.is_some_and(|p| p < m_th.slow_tps);
                            let ctx_allow = if is_low_tps {
                                0.0
                            } else {
                                compute_large_ctx_ttft_allowance(st.total_tokens, max_ctx_cap)
                            };
                            let is_heavy_media = st.active_media_count >= 3
                                || st.active_media_bytes >= 1_048_576;
                            let is_sustained_full_speed = st.output_tokens >= 500
                                && s_val.is_some_and(|s| s >= 1.5)
                                && p_val.is_some_and(|p| p >= m_th.full_speed_tps);
                            let media_mb = (st.active_media_bytes as f64) / (1024.0 * 1024.0);
                            let media_cap = (m_th.slow_ttft
                                + (st.active_media_count.max(0) as f64) * 5.0
                                + media_mb * 15.0
                                + ctx_allow)
                                .min(300.0);
                            if is_heavy_media
                                && is_sustained_full_speed
                                && raw_t >= m_th.slow_ttft
                                && raw_t < media_cap
                            {
                                acc.main_media_exempt += 1;
                            } else {
                                let adj = (raw_t - ctx_allow).max(0.0);
                                if ctx_allow >= 5.0 {
                                    acc.main_large_ctx_cal = true;
                                }
                                acc.main_post_ttfts.push(raw_t);
                                acc.main_post_adj_ttfts.push(adj);
                                acc.main_post_ts_ttfts.push((st.timestamp, raw_t, adj));
                                let cache_healthy = st.classification == "hit" || st.hit_rate >= 80.0;
                                if raw_t < 15.0 && !is_low_tps && cache_healthy {
                                    acc.main_fast_healthy_post += 1;
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut ranked: Vec<(f64, ModelPerfStats)> = map
            .into_iter()
            .map(|(model, mut acc)| {
                let latest_ts = acc.latest_ts;
                let ttft_avg_sec = if acc.ttfts.is_empty() {
                    None
                } else {
                    Some(acc.ttfts.iter().sum::<f64>() / acc.ttfts.len() as f64)
                };
                let ttft_max_sec = acc.ttfts.iter().copied().reduce(f64::max);
                let latest_ttft_sec = acc.latest_ttft;
                acc.tps_samples.sort_by(|a, b| a.0.total_cmp(&b.0));
                let tail30_start = acc.tps_samples.len().saturating_sub(30);
                let tail30: Vec<TpsStepSample> = acc.tps_samples[tail30_start..]
                    .iter()
                    .map(|&(_, s)| s)
                    .collect();
                let tps_avg = compute_scope_avg_tps(&tail30, max_plausible_tps_for_model(&model)).value;
                let model_key = if !acc.model_key.is_empty() {
                    acc.model_key
                } else {
                    normalize_model_compare_key(&model, Some(&self.model_enum_map))
                };

                acc.post_t2_ttfts.sort_by(f64::total_cmp);
                let ttft_after_last_t2_avg = if acc.post_t2_ttfts.is_empty() {
                    None
                } else {
                    Some(acc.post_t2_ttfts.iter().sum::<f64>() / acc.post_t2_ttfts.len() as f64)
                };
                let ttft_after_last_t2_median = median_sorted(&acc.post_t2_ttfts);

                acc.main_post_ttfts.sort_by(f64::total_cmp);
                acc.main_post_adj_ttfts.sort_by(f64::total_cmp);
                acc.main_post_ts_ttfts.sort_by(|a, b| a.0.total_cmp(&b.0));

                let main_ttft_after_last_t2_median = median_sorted(&acc.main_post_ttfts);
                let main_adj_ttft_after_last_t2_median = median_sorted(&acc.main_post_adj_ttfts);
                let main_ttft_after_last_t2_latest = acc.main_post_ts_ttfts.last().map(|x| x.1);
                let main_adj_ttft_after_last_t2_latest = acc.main_post_ts_ttfts.last().map(|x| x.2);
                let r2_start = acc.main_post_ts_ttfts.len().saturating_sub(2);
                let main_ttft_after_last_t2_recent2_max = acc.main_post_ts_ttfts[r2_start..]
                    .iter()
                    .map(|x| x.1)
                    .reduce(f64::max);
                let main_adj_ttft_after_last_t2_recent2_max = acc.main_post_ts_ttfts[r2_start..]
                    .iter()
                    .map(|x| x.2)
                    .reduce(f64::max);

                (
                    latest_ts,
                    ModelPerfStats {
                        model,
                        model_key,
                        step_count: acc.step_count,
                        hit_count: acc.hit_count,
                        abnormal_miss_count: acc.abnormal_miss_count,
                        ttft_avg_sec,
                        ttft_max_sec,
                        latest_ttft_sec,
                        tps_avg,
                        steps_after_last_t2: acc.post_t2_steps,
                        ttft_after_last_t2_avg,
                        ttft_after_last_t2_latest: acc.post_t2_latest_ttft,
                        ttft_after_last_t2_median,
                        main_steps_after_last_t2: acc.main_post_steps,
                        main_ttft_after_last_t2_median,
                        main_ttft_after_last_t2_latest,
                        main_ttft_after_last_t2_recent2_max,
                        main_adj_ttft_after_last_t2_median,
                        main_adj_ttft_after_last_t2_latest,
                        main_adj_ttft_after_last_t2_recent2_max,
                        main_media_exempt_post_steps: acc.main_media_exempt,
                        main_unexempt_ttft_steps_after_last_t2: acc.main_post_ts_ttfts.len(),
                        main_fast_healthy_post_steps: acc.main_fast_healthy_post,
                        main_large_ctx_calibrated: acc.main_large_ctx_cal,
                    },
                )
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.step_count.cmp(&a.1.step_count))
                .then_with(|| a.1.model.cmp(&b.1.model))
        });
        ranked.into_iter().map(|(_, ms)| ms).collect()
    }

    pub fn read_slot_inventory(
        &mut self,
        now_ts: Option<f64>,
        include_items: bool,
        force: bool,
    ) -> SlotInventorySnapshot {
        let now = now_ts.unwrap_or_else(now_epoch_f64);
        let preloaded = if !force && self.summaries_fetched_at > 0.0 {
            Some((self.summaries_ok, &self.summaries_cache))
        } else {
            None
        };
        let mut inv = self.slot_scanner.scan_ex(
            now,
            self.config.slot_protect_age_min,
            self.config.slot_cap,
            self.config.slot_warn_threshold,
            self.config.slot_alert_threshold,
            include_items,
            force,
            false,
            preloaded,
        );
        if !self.last_auto_clean_summary.is_empty() {
            inv.last_auto_clean_summary = self.last_auto_clean_summary.clone();
        }
        inv
    }

    pub fn clean_old_subagents(
        &mut self,
        protect_age_min: i32,
        mode: &str,
        archive_dir: &str,
        trigger: &str,
        dry_run: bool,
    ) -> SlotCleanupResult {
        let res = run_clean_old_subagents(
            &self.paths.conversations_dir,
            &self.paths.brain_dir,
            &self.paths.summaries_db_path,
            &self.paths.slot_journal_path,
            protect_age_min,
            mode,
            archive_dir,
            trigger,
            dry_run,
            self.read_only,
        );
        if !dry_run {
            self.slot_scanner.invalidate_cache();
            for cid in &res.removed_cids {
                self.transcripts.evict_cid(cid);
                self.db_reader.evict_cid(cid);
            }
        }
        res
    }

    fn find_recent_cold_switch_hint(&self, since_ts: f64, now_ts: f64) -> Option<f64> {
        let mut best: Option<f64> = None;
        let rd = std::fs::read_dir(&self.paths.brain_dir).ok()?;
        for ent in rd.flatten() {
            let Ok(ft) = ent.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let tp = ent
                .path()
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            let Ok(meta) = std::fs::metadata(&tp) else {
                continue;
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            if mtime < since_ts - 5.0 || mtime > now_ts + 5.0 {
                continue;
            }
            if let Some((steps, _, _)) = TranscriptScanner::read_history_steps_lightweight(&tp, since_ts - 300.0, 0.0) {
                for w in steps.windows(2) {
                    let prev = &w[0];
                    let cur = &w[1];
                    let prev_tot = prev.input_tokens + prev.cache_read_tokens;
                    let cur_tot = cur.input_tokens + cur.cache_read_tokens;
                    if cur.timestamp >= since_ts
                        && cur.timestamp <= now_ts + 2.0
                        && prev_tot >= MIN_CACHEABLE_TOKENS
                        && cur_tot >= MIN_CACHEABLE_TOKENS
                        && cur.cache_read_tokens == 0
                        && !cur.after_checkpoint
                        && !cur.after_revert
                        && (cur.timestamp - prev.timestamp) <= 180.0
                    {
                        best = Some(best.map_or(cur.timestamp, |b| b.min(cur.timestamp)));
                    }
                }
            }
        }
        best
    }

    fn extract_compact_hist_events(
        raw_steps: &[crate::models::RawStepSlot],
        is_sub_hist: bool,
        cid_ord: u32,
        hist_cutoff: f64,
        upper_hist_ts: f64,
        idle_sec: i64,
        hist_switches: &[f64],
        hist_rules: &[f64],
        hist_tl: &[(f64, String)],
        fallback_label: &str,
        single_tl_fb: &str,
        enum_map_ref: &HashMap<String, String>,
    ) -> HashMap<String, Vec<CompactHistEv>> {
        let steps = classify_steps(
            raw_steps,
            idle_sec,
            MIN_CACHEABLE_TOKENS,
            hist_switches,
            hist_rules,
            Some(enum_map_ref),
            true,
        );
        let mut local_events: HashMap<String, Vec<CompactHistEv>> = HashMap::new();
        let mut consec = 0usize;
        let mut win10: VecDeque<&'static str> = VecDeque::with_capacity(10);
        let mut prev_acct_low = String::new();
        for st_rec in &steps {
            let acct_low = if hist_tl.is_empty() {
                fallback_label.to_ascii_lowercase()
            } else {
                let pos = hist_tl.partition_point(|(t, _)| *t <= st_rec.timestamp + 2.0);
                if pos > 0 {
                    hist_tl[pos - 1].1.to_ascii_lowercase()
                } else {
                    single_tl_fb.to_string()
                }
            };
            if st_rec.is_account_switch
                || (!acct_low.is_empty()
                    && !prev_acct_low.is_empty()
                    && acct_low != prev_acct_low)
            {
                consec = 0;
                win10.clear();
            }
            if !acct_low.is_empty() {
                prev_acct_low = acct_low.clone();
            }
            let cls_tag: &'static str = match st_rec.classification.as_str() {
                "hit" => "h",
                "abnormal_miss" => "a",
                _ => "c",
            };
            if win10.len() == 10 {
                win10.pop_front();
            }
            win10.push_back(cls_tag);

            let mut is_t1_step = false;
            if cls_tag == "a" {
                consec += 1;
                if consec >= T1_CONSEC_MISS_THRESHOLD {
                    is_t1_step = true;
                } else {
                    let abn_10 = win10.iter().filter(|&&c| c == "a").count();
                    let hit_10 = win10.iter().filter(|&&c| c == "h").count();
                    let cach_10 = abn_10 + hit_10;
                    if abn_10 >= 4 && cach_10 >= 4 && (hit_10 as f64 / cach_10 as f64) < 0.5 {
                        is_t1_step = true;
                    }
                }
            } else {
                consec = 0;
            }

            if st_rec.timestamp < hist_cutoff
                || st_rec.timestamp >= upper_hist_ts
                || acct_low.is_empty()
            {
                continue;
            }
            let (is_lt, is_p3) = if !st_rec.model.is_empty() {
                let res_m = resolve_model_label(&st_rec.model, Some(enum_map_ref));
                (
                    is_step_discount_light_model(&res_m),
                    classify_model_pool(&res_m, &st_rec.model) == "3p",
                )
            } else {
                (false, false)
            };
            let mut flags = 0u8;
            if is_t1_step {
                flags |= 1;
            }
            if is_sub_hist {
                flags |= 2;
            }
            if cls_tag == "h" {
                flags |= 4;
            }
            if cls_tag == "a" {
                flags |= 8;
            }
            if is_lt {
                flags |= 16;
            }
            if is_p3 {
                flags |= 32;
            }
            local_events.entry(acct_low).or_default().push(CompactHistEv {
                ts: st_rec.timestamp,
                cid_ord,
                uc_tok: st_rec.input_tokens.clamp(0, u32::MAX as i64) as u32,
                flags,
            });
        }
        local_events
    }

    /// Incremental historical scan cutoff backed by persisted `account_ledger.json` hourly buckets:
    /// - When the ledger already holds a valid 15-day backfill watermark (or, in `read_only` mode,
    ///   mature multi-day buckets from a pre-v8.1.2 ledger), only scan the recent un-settled tail
    ///   with a 26-hour safety overlap (`< 150ms` cold CLI instead of re-reading 1.1+ GiB of 15d logs).
    /// - On cold/empty/stale ledgers (>14d gap) or first non-readonly migration, fall back to the
    ///   full 15-day scan so 3-14d gaps and same-tier `peer_lift` history are never lost.
    fn effective_hist_cutoff(&self, _acct_label: &str, now: f64, today_start: f64) -> f64 {
        let full_15d = today_start.min(now - 86_400.0) - 15.0 * 86_400.0;
        let settled_end_h = ((now - 86_400.0) / 3600.0).floor() as i64;
        const OVERLAP_HOURS: i64 = 26;
        let wf = self.ledger.hist_backfill_until_h();
        if wf > 0 && wf <= settled_end_h + 24 && settled_end_h.saturating_sub(wf) <= 14 * 24 {
            let inc_h = wf.min(settled_end_h).saturating_sub(OVERLAP_HOURS);
            return ((inc_h as f64) * 3600.0).max(full_15d);
        }
        if self.read_only {
            let all_b = self.ledger.all_hourly_buckets();
            let mut total_b = 0usize;
            let mut min_h = i64::MAX;
            let mut max_h = i64::MIN;
            for hmap in all_b.values() {
                for &hk in hmap.keys() {
                    total_b += 1;
                    if hk < min_h {
                        min_h = hk;
                    }
                    if hk > max_h {
                        max_h = hk;
                    }
                }
            }
            if total_b >= 48
                && max_h.saturating_sub(min_h) >= 72
                && settled_end_h.saturating_sub(max_h) <= 72
            {
                let inc_h = max_h.min(settled_end_h).saturating_sub(OVERLAP_HOURS);
                return ((inc_h as f64) * 3600.0).max(full_15d);
            }
        }
        full_15d
    }

    fn get_cached_history_hourly_buckets(
        &mut self,
        now: f64,
        today_start: f64,
        timeline: &[(f64, String)],
        fallback_label: &str,
        target_account: &str,
        hot_hist_done: &HashSet<String>,
        mut hot_hist_events: HashMap<String, HashMap<String, Vec<CompactHistEv>>>,
    ) -> HashMap<String, HashMap<i64, HourlyBucket>> {
        let hist_cutoff = self.effective_hist_cutoff(target_account, now, today_start);
        let settled_end_h = ((now - 86_400.0) / 3600.0).floor() as i64;
        let upper_hist_ts = today_start.max((settled_end_h as f64) * 3600.0);
        let last_tl = timeline.last().map(|(t, l)| format!("{t:.1}:{l}")).unwrap_or_default();
        let cache_key = format!(
            "{}:{}:{}:{}:{}:{}",
            settled_end_h,
            (hist_cutoff / 3600.0).floor() as i64,
            timeline.len(),
            last_tl,
            fallback_label.to_ascii_lowercase(),
            self.config.idle_rewarm_sec
        );
        if self.hist_hourly_cache_key == cache_key
            && (now - self.hist_hourly_cache_ts) >= 0.0
            && (now - self.hist_hourly_cache_ts) < 600.0
        {
            return self.hist_hourly_buckets.clone();
        }

        let mut hist_hourly: HashMap<String, HashMap<i64, HourlyBucket>> = HashMap::new();
        if !self.paths.brain_dir.is_dir() {
            self.hist_hourly_cache_key = cache_key;
            self.hist_hourly_cache_ts = now;
            self.hist_hourly_buckets.clear();
            return hist_hourly;
        }

        let hist_tl_raw = self.ledger.get_timeline(hist_cutoff);
        let hist_tl: &[(f64, String)] = if hist_tl_raw.is_empty() {
            timeline
        } else {
            &hist_tl_raw
        };
        let hist_switches = self.ledger.get_switch_timestamps_since(hist_cutoff);
        let hist_rules = self.ledger.rule_change_timestamps();
        let idle_sec = self.config.idle_rewarm_sec.max(60) as i64;

        let mut cands: Vec<(f64, u64, String, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.paths.brain_dir) {
            for ent in rd.flatten() {
                let Ok(ft) = ent.file_type() else { continue };
                if !ft.is_dir() {
                    continue;
                }
                let cid = ent.file_name().to_string_lossy().into_owned();
                let tp = ent
                    .path()
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                let Ok(meta) = std::fs::metadata(&tp) else {
                    continue;
                };
                let sz = meta.len();
                if sz == 0 {
                    continue;
                }
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                if mtime >= hist_cutoff {
                    cands.push((mtime, sz, cid, tp));
                }
            }
        }
        cands.sort_by(|a, b| b.0.total_cmp(&a.0));
        cands.truncate(600);

        let mut acct_all_events: HashMap<String, Vec<CompactHistEv>> = HashMap::new();
        let single_tl_fb = if hist_tl.len() == 1 {
            hist_tl[0].1.to_ascii_lowercase()
        } else {
            String::new()
        };
        let summaries_ref = &self.summaries_cache;
        let enum_map_ref = &self.model_enum_map;
        let db_reader_ref = &self.db_reader;

        // Single-pool LPT work-stealing scan (largest files first, zero batch join barriers)
        let mut slot_results: Vec<Option<HashMap<String, Vec<CompactHistEv>>>> =
            (0..cands.len()).map(|_| None).collect();
        let mut disk_jobs: Vec<(usize, u64)> = Vec::new();
        for (idx_c, (_mtime, sz, cid, _tp)) in cands.iter().enumerate() {
            if let Some(mut pre_map) = hot_hist_events.remove(cid) {
                let cid_ord = idx_c as u32;
                for vec in pre_map.values_mut() {
                    for ev in vec.iter_mut() {
                        ev.cid_ord = cid_ord;
                    }
                }
                slot_results[idx_c] = Some(pre_map);
            } else if !hot_hist_done.contains(cid) {
                disk_jobs.push((idx_c, *sz));
            }
        }
        disk_jobs.sort_by(|a, b| b.1.cmp(&a.1));

        if !disk_jobs.is_empty() {
            let next_job = std::sync::atomic::AtomicUsize::new(0);
            let n_workers = 4usize.min(disk_jobs.len());
            let worker_batches: Vec<Vec<(usize, HashMap<String, Vec<CompactHistEv>>)>> =
                std::thread::scope(|s| {
                    let mut handles = Vec::with_capacity(n_workers);
                    for _ in 0..n_workers {
                        handles.push(s.spawn(|| {
                            let mut out_vec: Vec<(usize, HashMap<String, Vec<CompactHistEv>>)> =
                                Vec::new();
                            loop {
                                let j = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if j >= disk_jobs.len() {
                                    break;
                                }
                                let (idx_c, _) = disk_jobs[j];
                                let cid_ord = idx_c as u32;
                                let (_mtime, _sz, ref cid, ref tp) = cands[idx_c];
                                let Some(pair) = TranscriptScanner::read_history_steps_lightweight(
                                    tp,
                                    hist_cutoff,
                                    upper_hist_ts,
                                ) else {
                                    continue;
                                };
                                if pair.0.is_empty() || pair.0[0].timestamp >= upper_hist_ts {
                                    continue;
                                }
                                if !pair
                                    .0
                                    .iter()
                                    .any(|r| r.timestamp >= hist_cutoff && r.timestamp < upper_hist_ts)
                                {
                                    continue;
                                }
                                let is_sub_hist = if let Some(row) = summaries_ref.get(cid) {
                                    !row.parent_conversation_id.is_empty() || row.nesting_depth > 0
                                } else if pair.1 {
                                    false
                                } else if pair.2 {
                                    true
                                } else {
                                    db_reader_ref.check_subagent_hint(cid)
                                };
                                let local_events = Self::extract_compact_hist_events(
                                    &pair.0,
                                    is_sub_hist,
                                    cid_ord,
                                    hist_cutoff,
                                    upper_hist_ts,
                                    idle_sec,
                                    &hist_switches,
                                    &hist_rules,
                                    hist_tl,
                                    fallback_label,
                                    &single_tl_fb,
                                    enum_map_ref,
                                );
                                out_vec.push((idx_c, local_events));
                            }
                            out_vec
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_default())
                        .collect()
                });

            for wb in worker_batches {
                for (idx_c, ev_map) in wb {
                    slot_results[idx_c] = Some(ev_map);
                }
            }
        }
        for ev_map in slot_results.into_iter().flatten() {
            for (k, v) in ev_map {
                acct_all_events.entry(k).or_default().extend(v);
            }
        }

        for (acct_low, mut ev_all) in acct_all_events {
            ev_all.sort_by(|a, b| a.ts.total_cmp(&b.ts));
            let acct_tier = normalize_tier_norm(&self.ledger.account_tier(&acct_low));
            let deg_min = tier_deg_min(acct_tier);

            let mut hmap: HashMap<i64, HourlyBucket> = HashMap::new();
            let mut uc_raw_map: HashMap<i64, u64> = HashMap::new();
            let mut hk_t1_events: HashMap<i64, Vec<(f64, u32, usize)>> = HashMap::new();
            let mut left = 0usize;
            for (idx_e, ev) in ev_all.iter().enumerate() {
                let ts_v = ev.ts;
                while left < idx_e && (ts_v - ev_all[left].ts) > 86_400.0 {
                    left += 1;
                }
                let win_24h_load = idx_e - left + 1;
                let hk = (ts_v / 3600.0).floor() as i64;
                let slot = hmap.entry(hk).or_default();
                slot.steps += 1;
                if (ev.flags & 2) != 0 {
                    slot.sub_steps += 1;
                } else {
                    slot.main_steps += 1;
                }
                if (ev.flags & 16) != 0 {
                    slot.light_steps += 1;
                }
                if (ev.flags & 32) != 0 {
                    slot.third_party_steps += 1;
                }
                *uc_raw_map.entry(hk).or_insert(0) += ev.uc_tok as u64;
                if (ev.flags & 1) != 0 {
                    hk_t1_events
                        .entry(hk)
                        .or_default()
                        .push((ts_v, ev.cid_ord, win_24h_load));
                }
            }

            for (hk, t1_list) in hk_t1_events {
                if let Some(slot) = hmap.get_mut(&hk) {
                    let t1_cids: HashSet<u32> = t1_list.iter().map(|x| x.1).collect();
                    let mut is_isolated_single = false;
                    if t1_cids.len() == 1 {
                        let culprit_cid = *t1_cids.iter().next().unwrap();
                        let t1_ts = t1_list.iter().map(|x| x.0).fold(0.0_f64, f64::max);
                        let lo_w = t1_ts - 120.0;
                        let hi_w = t1_ts + 600.0;
                        let w_l = ev_all.partition_point(|e| e.ts < lo_w);
                        let w_r = ev_all.partition_point(|e| e.ts <= hi_w);
                        let mut other_hits = 0usize;
                        let mut other_hits_after = 0usize;
                        let mut other_abns = 0usize;
                        for ev in &ev_all[w_l..w_r] {
                            if (ev.flags & 2) == 0 && ev.cid_ord != culprit_cid {
                                if (ev.flags & 4) != 0 {
                                    other_hits += 1;
                                    if ev.ts >= t1_ts {
                                        other_hits_after += 1;
                                    }
                                } else if (ev.flags & 8) != 0 {
                                    other_abns += 1;
                                }
                            }
                        }
                        if other_hits_after >= 1
                            && (other_hits >= 10
                                || (other_hits as f64 / (other_hits + other_abns) as f64) >= 0.80)
                        {
                            is_isolated_single = true;
                        }
                    }
                    if is_isolated_single {
                        slot.degraded = false;
                        slot.deg_kind = "t1_single".to_string();
                        slot.degraded_at = None;
                    } else {
                        slot.degraded = true;
                        slot.deg_kind = "t1_multi".to_string();
                        for &(_, _, load_v) in &t1_list {
                            slot.degraded_at =
                                pick_preferred_deg_at(slot.degraded_at, Some(load_v), deg_min);
                        }
                    }
                }
            }
            for (&hk, &uc_raw_v) in &uc_raw_map {
                if let Some(slot) = hmap.get_mut(&hk) {
                    slot.uncached_k = ((uc_raw_v as f64) / 1000.0).round() as usize;
                }
            }
            if !hmap.is_empty() {
                hist_hourly.insert(acct_low, hmap);
            }
        }

        self.hist_hourly_cache_key = cache_key;
        self.hist_hourly_cache_ts = now;
        if self.retain_transcript_cache {
            self.hist_hourly_buckets = hist_hourly.clone();
        }
        hist_hourly
    }

    pub fn poll(
        &mut self,
        now_ts: Option<f64>,
        force_account: bool,
        target_conversation_id: &str,
        view_account: &str,
        history_range: &str,
    ) -> MonitorSnapshot {
        let prof = std::env::var("AGY_PROFILE").is_ok();
        let t_all = std::time::Instant::now();
        let mem_start = if prof { sample_proc_mem_mb() } else { (0.0, 0.0) };
        let now = now_ts.unwrap_or_else(now_epoch_f64);

        let hub_dropped = (self.account_cache.online || self.hub_pid_alive)
            && !self.quota_poller.is_cached_hub_still_same_process();
        let need_acct = force_account || hub_dropped || (now - self.last_account_poll >= 5.0);
        let cur_sum_stamp = if now - self.summaries_fetched_at >= 5.0 || self.summaries_fetched_at == 0.0 {
            summaries_db_file_stamp(&self.paths.summaries_db_path)
        } else {
            self.summaries_db_stamp
        };
        let need_summaries = self.summaries_fetched_at == 0.0
            || ((now - self.summaries_fetched_at >= 5.0) && cur_sum_stamp != self.summaries_db_stamp);
        if self.vscdb_loaded && (now - self.vscdb_fetched_at) >= 60.0 {
            self.vscdb_titles_cache.clear();
            self.vscdb_titles_cache.shrink_to_fit();
            self.vscdb_missed_cids.clear();
            self.vscdb_loaded = false;
        }
        let prev_acct_label = if self.account_cache.online {
            self.account_cache.short_label.clone()
        } else {
            String::new()
        };
        let prev_poll_ts = self.last_account_poll;

        // Run independent I/O phases (log_tailer, summaries_db, quota_poller WinHTTP) in parallel!
        let last_qfam = self.last_quota_family.clone();
        let sum_path = self.paths.summaries_db_path.clone();
        let (sum_res, quota_res) = std::thread::scope(|s| {
            let log_tailer = &mut self.log_tailer;
            let quota_poller = &mut self.quota_poller;
            let h_log = s.spawn(move || {
                log_tailer.poll(now);
            });
            let h_sum = s.spawn(move || {
                if need_summaries {
                    Some(read_summaries_db(&sum_path))
                } else {
                    None
                }
            });
            let q = if need_acct {
                Some(quota_poller.poll(now, force_account, &last_qfam))
            } else {
                None
            };
            let _ = h_log.join();
            let sr = h_sum.join().unwrap_or(None);
            (sr, q)
        });
        if let Some((ok, rows)) = sum_res {
            self.summaries_ok = ok;
            if ok {
                self.summaries_cache = rows;
                self.summaries_db_stamp = cur_sum_stamp;
            }
            self.summaries_fetched_at = now;
        } else if now - self.summaries_fetched_at >= 5.0 {
            self.summaries_fetched_at = now;
        }
        if let Some(QuotaPollResult {
            account: acct,
            hub_pid_alive: pid_alive,
            model_enum_map: enum_map,
            hub_titles: titles,
        }) = quota_res
        {
            self.account_cache = acct;
            self.hub_pid_alive = pid_alive;
            if !titles.is_empty() {
                self.hub_titles = titles;
            }
            if !enum_map.is_empty() {
                self.model_enum_map = enum_map;
            }
            self.last_account_poll = now;
            if self.account_cache.online && !self.account_cache.short_label.is_empty() {
                let hint_ts = if !prev_acct_label.is_empty()
                    && !self
                        .account_cache
                        .short_label
                        .eq_ignore_ascii_case(&prev_acct_label)
                {
                    self.find_recent_cold_switch_hint(prev_poll_ts.max(now - 60.0), now)
                } else {
                    None
                };
                self.ledger.record_online_account(
                    &self.account_cache.short_label,
                    &self.account_cache.tier,
                    now,
                    hint_ts,
                );
            }
        }
        self.ledger.record_rule_change_if_modified(now);
        self.freshness_store.decay_quiet_families(now);
        // First-poll 7-day pure-transcript freshness backfill AFTER quota_poller populates `model_enum_map`
        // so placeholder model IDs map to the exact family bucket (non-read_only only, zero SQLite I/O).
        if !self.freshness_backfilled && !self.read_only {
            self.freshness_backfilled = true;
            let total_obs: f64 = (0..crate::freshness_stats::N_FAMILIES)
                .map(|f| self.freshness_store.curve(f).sample_count)
                .sum();
            if self.freshness_store.watermark_ts <= 0.0 || total_obs < 50.0 {
                let raw_by_cid = scan_recent_freshness_obs(
                    &self.paths.brain_dir,
                    now - 7.0 * 86_400.0,
                    MIN_CACHEABLE_TOKENS,
                    200,
                );
                let mut flat: Vec<(f64, usize, u64, f64, bool)> = Vec::new();
                for (cid, obs_list) in raw_by_cid {
                    let ch = hash_cid(&cid);
                    for (model_s, ob) in obs_list {
                        let resolved = resolve_model_label(&model_s, Some(&self.model_enum_map));
                        let fam = fresh_family_index(if resolved.is_empty() { &model_s } else { &resolved });
                        flat.push((ob.ts, fam, ch, ob.gap_sec, ob.is_hit));
                    }
                }
                flat.sort_by(|a, b| a.0.total_cmp(&b.0));
                for (ts, fam, ch, gap, is_hit) in flat {
                    self.freshness_store.observe(fam, ch, ts, gap, is_hit);
                }
                self.freshness_store.refresh_all();
                let _ = self
                    .freshness_store
                    .save_to_path(&self.paths.freshness_stats_path);
                self.freshness_last_saved_ts = now;
            }
        }
        let t_log = t_all.elapsed().as_millis();
        let t_quota = t_log;
        let mem_log = if prof { sample_proc_mem_mb() } else { (0.0, 0.0) };

        let hr_key_raw = history_range.trim().to_ascii_lowercase();
        let hr_key: &'static str = match hr_key_raw.as_str() {
            "6h" => "6h",
            "today" => "today",
            "7d" => "7d",
            _ => "30m",
        };
        let (_hr_short, hr_label) = history_range_labels(hr_key);

        let today_start = local_midnight_ts(now);
        let win_min = self.config.log_sliding_window_min.max(1);
        let win_sec = (win_min as f64) * 60.0;
        let rolling_24h_cutoff = now - 86_400.0;
        let one_hour_cutoff = now - 3600.0;

        let timeline = self.ledger.get_timeline(today_start.min(now - 7.0 * 86_400.0));
        let cur_acct_label = if self.account_cache.online {
            self.account_cache.short_label.clone()
        } else {
            String::new()
        };
        let available_accounts =
            self.ledger
                .list_known_accounts(now - 7.0 * 86_400.0, &cur_acct_label);

        let raw_view = view_account.trim();
        let (req_view, resolved_account, is_custom_account_view) = if raw_view == "__all__" {
            ("__all__".to_string(), String::new(), true)
        } else if !raw_view.is_empty() {
            let norm = {
                let m = mask_short_account(raw_view);
                if m.is_empty() { raw_view.to_string() } else { m }
            };
            let canon = available_accounts
                .iter()
                .find(|a| a.eq_ignore_ascii_case(&norm))
                .cloned()
                .unwrap_or(norm);
            let custom = cur_acct_label.is_empty() || !canon.eq_ignore_ascii_case(&cur_acct_label);
            (canon.clone(), canon, custom)
        } else {
            (String::new(), cur_acct_label.clone(), false)
        };

        let resolved_low = resolved_account.to_ascii_lowercase();
        let has_acct_filter = !resolved_account.is_empty() && (!timeline.is_empty() || is_custom_account_view);
        let single_before_match = !timeline.is_empty() && {
            let first_low = timeline[0].1.to_ascii_lowercase();
            first_low == resolved_low
                && timeline[1..]
                    .iter()
                    .all(|(_, l)| l.eq_ignore_ascii_case(&first_low))
        };
        let acct_matches = |ev_ts: f64| -> bool {
            if !has_acct_filter {
                return true;
            }
            if timeline.is_empty() {
                return !is_custom_account_view && cur_acct_label.eq_ignore_ascii_case(&resolved_low);
            }
            let pos = timeline.partition_point(|(t, _)| *t <= ev_ts + 2.0);
            if pos > 0 {
                timeline[pos - 1].1.eq_ignore_ascii_case(&resolved_low)
            } else {
                single_before_match
            }
        };

        let acct_has_older_tl = !resolved_account.is_empty()
            && timeline
                .iter()
                .any(|(ts, lbl)| lbl.eq_ignore_ascii_case(&resolved_account) && *ts < now - 40.0 * 3600.0);

        let (range_start_ts, lookback_cutoff, max_older_convs): (f64, f64, usize) = match hr_key {
            "7d" => (now - 7.0 * 86_400.0, now - 7.0 * 86_400.0 - 3600.0, 160),
            "today" => (today_start, (today_start - 3600.0).min(now - 48.0 * 3600.0), 48),
            "6h" => (now - 6.0 * 3600.0, (today_start - 3600.0).min(now - 48.0 * 3600.0), 48),
            _ => {
                if is_custom_account_view {
                    (now - win_sec, (today_start - 3600.0).min(now - 48.0 * 3600.0), 48)
                } else if acct_has_older_tl {
                    (0.0, now - 7.0 * 86_400.0, 160)
                } else {
                    (0.0, (today_start - 3600.0).min(now - 48.0 * 3600.0), 48)
                }
            }
        };

        let switch_timestamps = self.ledger.get_switch_timestamps_since(lookback_cutoff);
        let rule_timestamps = self.ledger.rule_change_timestamps();
        let current_acct_since_ts =
            if !resolved_account.is_empty() && !is_custom_account_view && timeline.len() >= 2 {
                timeline.last().map(|(ts, _)| *ts).unwrap_or(0.0)
            } else {
                0.0
            };

        let eff_range_step_cutoff = if range_start_ts > 0.0 {
            range_start_ts
        } else {
            now - win_sec
        };

        // 2. Streaming batch-of-16 transcript scan + immediate drop of non-candidate hot entries!
        // All 24h/today/6h/30m steps reside strictly in files with mtime >= hot_cutoff.
        // Only load older (>24h) transcripts on 7d views OR when 30m finds 0 recent steps for this account.
        let hot_cutoff = today_start.min(rolling_24h_cutoff) - 60.0;
        let init_max_older = if hr_key == "7d" { max_older_convs } else { 0 };
        let target_query = target_conversation_id.trim();
        let target_query_low = target_query.to_ascii_lowercase();
        let want_carryover = !is_custom_account_view
            && hr_key == "30m"
            && self.account_cache.online
            && has_acct_filter;
        let live_win_probe = now - win_sec;
        let retain_cap_main = if matches!(hr_key, "today" | "7d") { 26 } else { 12 };
        let retain_cap_total = if matches!(hr_key, "today" | "7d") { 50 } else { 24 };

        let mut total_today_steps = 0usize;
        let mut total_main_today_steps = 0usize;
        let mut total_subagent_today_steps = 0usize;
        let mut account_today_steps = 0usize;
        let mut account_main_today_steps = 0usize;
        let mut account_subagent_today_steps = 0usize;

        let mut total_24h_steps = 0usize;
        let mut total_main_24h_steps = 0usize;
        let mut total_subagent_24h_steps = 0usize;
        let mut total_p3_24h_steps = 0usize;

        let mut account_24h_steps = 0usize;
        let mut account_main_24h_steps = 0usize;
        let mut account_subagent_24h_steps = 0usize;
        let mut account_p3_24h_steps = 0usize;
        let mut account_lt_24h_steps = 0usize;
        let mut account_uc_raw_24h: u64 = 0;

        let mut range_steps = 0usize;
        let mut last_1h_steps = 0usize;
        let mut matched_in_eff_range_total = 0usize;
        let mut matched_in_eff_range_main = 0usize;
        let mut matched_in_eff_range_sub = 0usize;

        let mut hourly_counts: HashMap<u32, usize> = HashMap::new();
        let mut hourly_24h_local: HashMap<(i32, u32, u32, u32), usize> = HashMap::new();
        let mut account_24h_utc_buckets: HashMap<i64, HourlyBucket> = HashMap::new();
        let mut account_24h_utc_uc_raw: HashMap<i64, u64> = HashMap::new();

        let mut latest_host_transcript_ts = 0.0_f64;
        let mut has_any_live_transcript = false;

        let mut scanned_entries: Vec<Option<Arc<TranscriptCacheEntry>>> = Vec::new();
        let mut candidate_entries: Vec<(f64, usize, bool, bool)> = Vec::new();
        let mut carryover_indices: Vec<usize> = Vec::new();
        let mut error_sources: Vec<ConvErrorMatchSource> = Vec::new();

        // Precompute historical parameters so hot transcripts parsed in `scan` are NEVER re-read in `hist`!
        let pre_hist_cutoff = self.effective_hist_cutoff(&resolved_account, now, today_start);
        let pre_settled_end_h = ((now - 86_400.0) / 3600.0).floor() as i64;
        let pre_upper_hist_ts = today_start.max((pre_settled_end_h as f64) * 3600.0);
        let pre_last_tl = timeline.last().map(|(t, l)| format!("{t:.1}:{l}")).unwrap_or_default();
        let pre_hist_cache_key = format!(
            "{}:{}:{}:{}:{}:{}",
            pre_settled_end_h,
            (pre_hist_cutoff / 3600.0).floor() as i64,
            timeline.len(),
            pre_last_tl,
            cur_acct_label.to_ascii_lowercase(),
            self.config.idle_rewarm_sec
        );
        let need_hot_hist_capture = !resolved_account.is_empty()
            && !(self.hist_hourly_cache_key == pre_hist_cache_key
                && (now - self.hist_hourly_cache_ts) >= 0.0
                && (now - self.hist_hourly_cache_ts) < 600.0);
        let pre_hist_tl_raw = if need_hot_hist_capture {
            self.ledger.get_timeline(pre_hist_cutoff)
        } else {
            Vec::new()
        };
        let pre_hist_tl: &[(f64, String)] = if pre_hist_tl_raw.is_empty() {
            &timeline
        } else {
            &pre_hist_tl_raw
        };
        let pre_hist_switches = if need_hot_hist_capture {
            self.ledger.get_switch_timestamps_since(pre_hist_cutoff)
        } else {
            Vec::new()
        };
        let pre_hist_rules = if need_hot_hist_capture {
            self.ledger.rule_change_timestamps()
        } else {
            Vec::new()
        };
        let pre_hist_idle_sec = self.config.idle_rewarm_sec.max(60) as i64;
        let pre_single_tl_fb = if pre_hist_tl.len() == 1 {
            pre_hist_tl[0].1.to_ascii_lowercase()
        } else {
            String::new()
        };
        let mut hot_hist_done: HashSet<String> = HashSet::new();
        let mut hot_hist_events: HashMap<String, HashMap<String, Vec<CompactHistEv>>> =
            HashMap::new();

        let mut scan_pass_older = init_max_older;
        let mut pass_lookback_cutoff = if hr_key == "30m" && !is_custom_account_view {
            // Pass 0 keeps seek window tight (<=48h) so 190MB hot files skip directly to recent 24-48h;
            // only widen to 7d on Pass 1 if the current account has zero recent hot activity.
            (today_start - 3600.0).min(now - 48.0 * 3600.0)
        } else {
            lookback_cutoff
        };
        for pass_i in 0..2 {
            if pass_i == 1 {
                pass_lookback_cutoff = lookback_cutoff;
                total_today_steps = 0;
                total_main_today_steps = 0;
                total_subagent_today_steps = 0;
                account_today_steps = 0;
                account_main_today_steps = 0;
                account_subagent_today_steps = 0;
                total_24h_steps = 0;
                total_main_24h_steps = 0;
                total_subagent_24h_steps = 0;
                total_p3_24h_steps = 0;
                account_24h_steps = 0;
                account_main_24h_steps = 0;
                account_subagent_24h_steps = 0;
                account_p3_24h_steps = 0;
                account_lt_24h_steps = 0;
                account_uc_raw_24h = 0;
                range_steps = 0;
                last_1h_steps = 0;
                matched_in_eff_range_total = 0;
                matched_in_eff_range_main = 0;
                matched_in_eff_range_sub = 0;
                hourly_counts.clear();
                hourly_24h_local.clear();
                account_24h_utc_buckets.clear();
                account_24h_utc_uc_raw.clear();
                latest_host_transcript_ts = 0.0;
                has_any_live_transcript = false;
                scanned_entries.clear();
                candidate_entries.clear();
                carryover_indices.clear();
                error_sources.clear();
                hot_hist_done.clear();
                hot_hist_events.clear();
            }
            let mut has_hot_for_acct = false;
            let mut retained_mains = 0usize;
            let mut retained_cands = 0usize;
            let summaries_ref = &self.summaries_cache;
            let enum_map_ref = &self.model_enum_map;
            let db_reader_ref = &self.db_reader;
            let retain_cache = self.retain_transcript_cache;

            self.transcripts.scan_streaming_with_lookback(
                now,
                hot_cutoff,
                pass_lookback_cutoff,
                scan_pass_older,
                retain_cache,
                |entry| {
                    if entry.raw_steps.is_empty() {
                        if need_hot_hist_capture && !entry.truncated_head {
                            hot_hist_done.insert(entry.cid.clone());
                        }
                        return;
                    }
                    let last_ts = entry
                        .raw_steps
                        .iter()
                        .map(|s| s.timestamp)
                        .fold(0.0_f64, f64::max);
                    if last_ts > latest_host_transcript_ts {
                        latest_host_transcript_ts = last_ts;
                    }
                    if now - last_ts <= 120.0 {
                        has_any_live_transcript = true;
                    }
                    if !has_hot_for_acct {
                        if entry.raw_steps.iter().rev().take(16).any(|s| {
                            acct_matches(s.timestamp)
                                && (s.timestamp >= live_win_probe || is_custom_account_view)
                        }) {
                            has_hot_for_acct = true;
                        }
                    }
                    let is_sub = if let Some(row) = summaries_ref.get(&entry.cid) {
                        !row.parent_conversation_id.is_empty() || row.nesting_depth > 0
                    } else if entry.has_user_explicit {
                        false
                    } else if entry.has_subagent_marker {
                        true
                    } else {
                        db_reader_ref.check_subagent_hint(&entry.cid)
                    };
                    if need_hot_hist_capture && !entry.truncated_head {
                        let has_hist_window = entry
                            .raw_steps
                            .iter()
                            .any(|r| r.timestamp >= pre_hist_cutoff && r.timestamp < pre_upper_hist_ts);
                        if has_hist_window {
                            let ev_map = Self::extract_compact_hist_events(
                                &entry.raw_steps,
                                is_sub,
                                0,
                                pre_hist_cutoff,
                                pre_upper_hist_ts,
                                pre_hist_idle_sec,
                                &pre_hist_switches,
                                &pre_hist_rules,
                                pre_hist_tl,
                                &cur_acct_label,
                                &pre_single_tl_fb,
                                enum_map_ref,
                            );
                            hot_hist_events.insert(entry.cid.clone(), ev_map);
                            hot_hist_done.insert(entry.cid.clone());
                        } else if entry.raw_steps.iter().all(|r| r.timestamp >= pre_upper_hist_ts || r.timestamp < pre_hist_cutoff) {
                            hot_hist_done.insert(entry.cid.clone());
                        }
                    }

                    let err_cutoff = lookback_cutoff - 600.0;
                    let has_recent_err = entry.error_events.iter().any(|e| e.timestamp >= err_cutoff)
                        || entry.user_input_snaps.iter().any(|u| u.timestamp >= err_cutoff);
                    if has_recent_err {
                        let model_hint = entry
                            .raw_steps
                            .last()
                            .map(|s| s.model.clone())
                            .unwrap_or_default();
                        let mut step_models: Vec<(f64, String)> = Vec::new();
                        for s in &entry.raw_steps {
                            if !s.model.is_empty()
                                && step_models
                                    .last()
                                    .map_or(true, |(_, prev_m)| prev_m != &s.model)
                            {
                                step_models.push((s.timestamp, s.model.clone()));
                            }
                        }
                        error_sources.push(ConvErrorMatchSource {
                            cid: entry.cid.clone(),
                            title: String::new(),
                            is_subagent: is_sub,
                            model: model_hint,
                            step_models,
                            error_events: entry
                                .error_events
                                .iter()
                                .map(|e| (e.timestamp, e.text_lower.clone(), e.media_count, e.media_bytes, e.context_tokens))
                                .collect(),
                            user_input_snaps: entry
                                .user_input_snaps
                                .iter()
                                .map(|u| (u.timestamp, u.media_count, u.media_bytes, u.context_tokens))
                                .collect(),
                        });
                    }

                    let mut conv_range_steps = 0usize;
                    let mut conv_acct_steps_in_10m = 0usize;
                    let mut conv_has_scoped_acct_step = false;
                    let mut conv_scoped_last_ts = 0.0_f64;

                    for s in &entry.raw_steps {
                        let sts = s.timestamp;
                        if sts <= 0.0 || sts > now + 5.0 {
                            continue;
                        }
                        if sts >= today_start {
                            total_today_steps += 1;
                            if is_sub {
                                total_subagent_today_steps += 1;
                            } else {
                                total_main_today_steps += 1;
                            }
                        }
                        let is_24h = sts >= rolling_24h_cutoff;
                        let mut is_lt = false;
                        let mut is_p3 = false;
                        let raw_in = s.input_tokens.max(0) as u64;
                        if is_24h {
                            total_24h_steps += 1;
                            if is_sub {
                                total_subagent_24h_steps += 1;
                            } else {
                                total_main_24h_steps += 1;
                            }
                            if !s.model.is_empty() {
                                let res_m = resolve_model_label(&s.model, Some(enum_map_ref));
                                is_lt = is_step_discount_light_model(&res_m);
                                is_p3 = classify_model_pool(&res_m, &s.model) == "3p";
                                if is_p3 {
                                    total_p3_24h_steps += 1;
                                }
                            }
                        }

                        if !acct_matches(sts) {
                            continue;
                        }
                        if range_start_ts <= 0.0 || sts >= range_start_ts {
                            conv_has_scoped_acct_step = true;
                            if sts > conv_scoped_last_ts {
                                conv_scoped_last_ts = sts;
                            }
                        }
                        if now - sts <= 600.0 {
                            conv_acct_steps_in_10m += 1;
                        }
                        if sts >= eff_range_step_cutoff {
                            range_steps += 1;
                            conv_range_steps += 1;
                        }
                        if sts >= one_hour_cutoff {
                            last_1h_steps += 1;
                        }
                        if sts >= today_start {
                            if !resolved_account.is_empty() {
                                account_today_steps += 1;
                                if is_sub {
                                    account_subagent_today_steps += 1;
                                } else {
                                    account_main_today_steps += 1;
                                }
                            }
                            if let Some(dt) = Local.timestamp_opt(sts.floor() as i64, 0).earliest() {
                                *hourly_counts.entry(dt.hour()).or_insert(0) += 1;
                            }
                        }
                        if is_24h {
                            if !resolved_account.is_empty() {
                                account_24h_steps += 1;
                                if is_sub {
                                    account_subagent_24h_steps += 1;
                                } else {
                                    account_main_24h_steps += 1;
                                }
                                if is_p3 {
                                    account_p3_24h_steps += 1;
                                }
                                if is_lt {
                                    account_lt_24h_steps += 1;
                                }
                                account_uc_raw_24h = account_uc_raw_24h.saturating_add(raw_in);
                                let hk = (sts / 3600.0).floor() as i64;
                                let b = account_24h_utc_buckets.entry(hk).or_default();
                                b.steps += 1;
                                if is_sub {
                                    b.sub_steps += 1;
                                } else {
                                    b.main_steps += 1;
                                }
                                if is_lt {
                                    b.light_steps += 1;
                                }
                                if is_p3 {
                                    b.third_party_steps += 1;
                                }
                                *account_24h_utc_uc_raw.entry(hk).or_insert(0) += raw_in;
                            }
                            if let Some(dt) = Local.timestamp_opt(sts.floor() as i64, 0).earliest() {
                                *hourly_24h_local
                                    .entry((dt.year(), dt.month(), dt.day(), dt.hour()))
                                    .or_insert(0) += 1;
                            }
                        }
                    }

                    if conv_range_steps > 0 {
                        matched_in_eff_range_total += 1;
                        if is_sub {
                            matched_in_eff_range_sub += 1;
                        } else {
                            matched_in_eff_range_main += 1;
                        }
                    }

                    let matches_target = !target_query_low.is_empty()
                        && (entry.cid.eq_ignore_ascii_case(&target_query_low)
                            || entry.cid.to_ascii_lowercase().starts_with(&target_query_low));
                    let is_carry = want_carryover
                        && !is_sub
                        && (now - last_ts) <= 600.0
                        && conv_acct_steps_in_10m == 0
                        && carryover_indices.len() < 2;
                    let keep_cand = matches_target
                        || (conv_has_scoped_acct_step
                            && ((!is_sub && retained_mains < retain_cap_main)
                                || retained_cands < retain_cap_total));

                    if keep_cand || is_carry {
                        let idx = scanned_entries.len();
                        scanned_entries.push(Some(entry));
                        if keep_cand {
                            if !matches_target {
                                if !is_sub {
                                    retained_mains += 1;
                                }
                                retained_cands += 1;
                            }
                            let sort_ts = if conv_scoped_last_ts > 0.0 {
                                conv_scoped_last_ts
                            } else {
                                last_ts
                            };
                            candidate_entries.push((sort_ts, idx, is_sub, matches_target));
                        }
                        if is_carry {
                            carryover_indices.push(idx);
                        }
                    }
                },
            );

            if pass_i == 0 && hr_key == "30m" && max_older_convs > 0 && !has_hot_for_acct {
                scan_pass_older = max_older_convs;
                continue;
            }
            break;
        }
        for es in &mut error_sources {
            es.title = self.transcripts.resolve_title(
                &es.cid,
                &self.summaries_cache,
                &self.hub_titles,
                &self.vscdb_titles_cache,
            );
        }
        let t_scan = t_all.elapsed().as_millis();
        let mem_scan = if prof { sample_proc_mem_mb() } else { (0.0, 0.0) };

        // 3. Build ConversationSummary bundles
        let live_win_start = now - win_sec;
        let eval_floor_for_live = if hr_key == "30m" && !is_custom_account_view && current_acct_since_ts > 0.0 {
            live_win_start.max(current_acct_since_ts)
        } else if hr_key == "30m" {
            live_win_start
        } else {
            range_start_ts
        };

        let mut convs_bundle: Vec<(ConversationSummary, Vec<StepRecord>, Vec<GenMetrics>)> =
            Vec::new();
        let mut target_conv: Option<ConversationSummary> = None;
        let need_wide_gens = hr_key != "30m";

        // Build closures cleanly without borrowing self twice by cloning timeline
        let tl_owned = timeline.clone();
        let cur_lbl_owned = cur_acct_label.clone();
        let res_low_owned = resolved_low.clone();
        let mut main_collected = 0usize;
        let main_cap = if matches!(hr_key, "today" | "7d") { 24 } else { 16 };

        // Sort candidates by recency and pre-cap before opening SQLite `.db` files!
        candidate_entries.sort_by(|a, b| b.0.total_cmp(&a.0));
        let pre_cap_total = if matches!(hr_key, "today" | "7d") { 48 } else { 24 };
        let pre_cap_main = if matches!(hr_key, "today" | "7d") { 24 } else { 12 };
        let init_eval_floor = if has_acct_filter { 0.0 } else { current_acct_since_ts };
        let mut filtered_cands: Vec<(usize, bool, bool)> = Vec::with_capacity(pre_cap_total);
        let mut pre_mains = 0usize;
        for &(_lts, idx, is_sub, matches_target) in &candidate_entries {
            if matches_target {
                filtered_cands.push((idx, is_sub, true));
            } else if !is_sub && pre_mains < pre_cap_main {
                pre_mains += 1;
                filtered_cands.push((idx, false, false));
            } else if filtered_cands.len() < pre_cap_total {
                filtered_cands.push((idx, is_sub, false));
            }
        }

        // Batch-prefetch missing main-conversation titles from state.vscdb ONCE (instead of N x 30MB opens)
        {
            let mut missing_vscdb_cids: HashSet<String> = HashSet::new();
            for &(idx, is_sub, _) in &filtered_cands {
                if is_sub {
                    continue;
                }
                let Some(entry) = scanned_entries.get(idx).and_then(|s| s.as_ref()) else {
                    continue;
                };
                if self.vscdb_missed_cids.contains(&entry.cid) {
                    continue;
                }
                let t = self.transcripts.resolve_title(
                    &entry.cid,
                    &self.summaries_cache,
                    &self.hub_titles,
                    &self.vscdb_titles_cache,
                );
                if t.is_empty() {
                    missing_vscdb_cids.insert(entry.cid.clone());
                }
            }
            if !missing_vscdb_cids.is_empty() && self.account_cache.online {
                let ht = self.quota_poller.ensure_hub_titles(now_epoch_f64());
                if !ht.is_empty() {
                    self.hub_titles = ht;
                    missing_vscdb_cids.retain(|cid| {
                        self.hub_titles
                            .get(cid)
                            .map_or(true, |t| t.trim().is_empty())
                    });
                }
            }
            if !missing_vscdb_cids.is_empty() {
                let found = read_vscdb_titles_for(&self.paths.vscdb_path, Some(&missing_vscdb_cids));
                self.vscdb_loaded = true;
                self.vscdb_fetched_at = now_epoch_f64();
                for cid in missing_vscdb_cids {
                    if let Some(title) = found.get(&cid) {
                        if self.vscdb_titles_cache.len() >= 64 {
                            self.vscdb_titles_cache.clear();
                        }
                        self.vscdb_titles_cache.insert(cid, title.clone());
                    } else if self.vscdb_missed_cids.len() < 256 {
                        self.vscdb_missed_cids.insert(cid);
                    }
                }
            }
        }

        // Carryover previews (max 2) — built first before `.take()` frees each candidate entry
        let mut carryover_conversations: Vec<ConversationSummary> = Vec::new();
        for idx in carryover_indices.into_iter().take(2) {
            let Some(entry) = scanned_entries.get(idx).and_then(|o| o.as_ref()).cloned() else {
                continue;
            };
            if let Some(mut b) = self.build_conv_summary(
                &entry,
                false,
                now,
                &switch_timestamps,
                &rule_timestamps,
                None,
                0.0,
                0.0,
                false,
            ) {
                b.0.is_carryover_preview = true;
                b.0.freshness_remaining_sec = None;
                b.0.freshness_invalid_reason.clear();
                b.0.freshness_zone.clear();
                carryover_conversations.push(b.0);
            }
        }

        for (idx, is_sub, matches_target) in filtered_cands {
            if !is_sub && main_collected >= main_cap && !matches_target && convs_bundle.len() >= 24 {
                if let Some(slot) = scanned_entries.get_mut(idx) {
                    *slot = None;
                }
                continue;
            }
            let Some(entry) = scanned_entries.get_mut(idx).and_then(|slot| slot.take()) else {
                continue;
            };
            let filter_closure = |ts: f64| -> bool {
                if !has_acct_filter {
                    return true;
                }
                if tl_owned.is_empty() {
                    return !is_custom_account_view && cur_lbl_owned.eq_ignore_ascii_case(&res_low_owned);
                }
                let pos = tl_owned.partition_point(|(t, _)| *t <= ts + 2.0);
                if pos > 0 {
                    tl_owned[pos - 1].1.eq_ignore_ascii_case(&res_low_owned)
                } else {
                    single_before_match
                }
            };
            let filter_opt: Option<&dyn Fn(f64) -> bool> = if has_acct_filter {
                Some(&filter_closure)
            } else {
                None
            };
            if let Some(mut bundle) = self.build_conv_summary(
                &entry,
                is_sub,
                now,
                &switch_timestamps,
                &rule_timestamps,
                filter_opt,
                range_start_ts,
                init_eval_floor,
                need_wide_gens,
            ) {
                if !bundle.0.is_subagent {
                    main_collected += 1;
                }
                if matches_target
                    && (target_conv.is_none()
                        || entry.cid.eq_ignore_ascii_case(&target_query_low))
                {
                    target_conv = Some(bundle.0.clone());
                }
                // In 30m view, trim ancient (>24h old) steps from retained bundle (keep >= today_start-3600 & tail >= 64)
                // so multi-day 7,000-step conversations don't bloat RAM during subsequent historical scan!
                if hr_key == "30m" && !is_custom_account_view && bundle.1.len() > 128 {
                    let keep_since = today_start.min(now - 86_400.0) - 3600.0;
                    let tail_floor = bundle.1.len().saturating_sub(64);
                    let first_keep = bundle
                        .1
                        .iter()
                        .position(|s| s.timestamp >= keep_since)
                        .unwrap_or(tail_floor)
                        .min(tail_floor);
                    if first_keep > 0 {
                        bundle.1.drain(..first_keep);
                        bundle.1.shrink_to_fit();
                    }
                }
                convs_bundle.push(bundle);
            }
            drop(entry);
        }

        // Direct target conversation fallback if not in recent scan
        if !target_query_low.is_empty() && target_conv.is_none() {
            if let Some(matched_cid) = self.resolve_conversation_id_prefix(&target_query_low) {
                if let Some(entry) = self.transcripts.read_single(&matched_cid) {
                    let is_sub = self.is_subagent_conv(&entry);
                    if let Some(bundle) = self.build_conv_summary(
                        &entry,
                        is_sub,
                        now,
                        &switch_timestamps,
                        &rule_timestamps,
                        None,
                        0.0,
                        0.0,
                        false,
                    ) {
                        target_conv = Some(bundle.0);
                    }
                }
            }
        }

        // Drop ALL remaining scanned_entries immediately after building bundles.
        drop(scanned_entries);

        // Sort & cap bundles while protecting main conversations (zero-clone ownership move!)
        convs_bundle.sort_by(|a, b| b.0.latest_timestamp.total_cmp(&a.0.latest_timestamp));
        let main_protect_cap = if matches!(hr_key, "today" | "7d") { 24 } else { 12 };
        let top_bundle_cap = if matches!(hr_key, "today" | "7d") { 48 } else { 24 };
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut top_bundles: Vec<(ConversationSummary, Vec<StepRecord>, Vec<GenMetrics>)> =
            Vec::with_capacity(top_bundle_cap);
        let mut leftover_bundles: Vec<(ConversationSummary, Vec<StepRecord>, Vec<GenMetrics>)> =
            Vec::new();
        let mut extra_freshness_pool: Vec<ConversationSummary> = Vec::new();
        for b in convs_bundle {
            if !b.0.is_subagent && top_bundles.len() < main_protect_cap {
                seen_ids.insert(b.0.conversation_id.clone());
                top_bundles.push(b);
            } else {
                leftover_bundles.push(b);
            }
        }
        for b in leftover_bundles {
            if top_bundles.len() < top_bundle_cap && seen_ids.insert(b.0.conversation_id.clone()) {
                top_bundles.push(b);
            } else if !b.0.is_subagent
                && (b.0.freshness_remaining_sec.is_some()
                    || !b.0.freshness_invalid_reason.is_empty())
            {
                extra_freshness_pool.push(b.0);
            }
        }
        top_bundles.sort_by(|a, b| b.0.latest_timestamp.total_cmp(&a.0.latest_timestamp));
        let t_bundles = t_all.elapsed().as_millis();

        // Collect live T1 events, per-hour max step ts & main-conv hit/abn timestamps across top_bundles BEFORE filtering to 30m
        let mut live_main_hits: Vec<(f64, String)> = Vec::new();
        let mut live_main_abns: Vec<(f64, String)> = Vec::new();
        let mut live_t1_by_hk: HashMap<i64, Vec<(String, f64)>> = HashMap::new();
        let mut live_max_step_ts_by_hk: HashMap<i64, f64> = HashMap::new();
        for (sum, steps, _) in &top_bundles {
            let mut consec_abn = 0usize;
            for st in steps {
                if st.timestamp >= rolling_24h_cutoff {
                    let shk = (st.timestamp / 3600.0).floor() as i64;
                    let entry_ts = live_max_step_ts_by_hk.entry(shk).or_insert(0.0);
                    if st.timestamp > *entry_ts {
                        *entry_ts = st.timestamp;
                    }
                }
                if !sum.is_subagent {
                    if st.classification == "hit" {
                        live_main_hits.push((st.timestamp, sum.conversation_id.clone()));
                    } else if st.classification == "abnormal_miss" {
                        live_main_abns.push((st.timestamp, sum.conversation_id.clone()));
                    }
                }
                if st.classification == "abnormal_miss" {
                    consec_abn += 1;
                    // Track across full rolling 24h window so cross-midnight 23:55 t1_single never degrades to t1_multi
                    if consec_abn >= T1_CONSEC_MISS_THRESHOLD && st.timestamp >= rolling_24h_cutoff {
                        let hk = (st.timestamp / 3600.0).floor() as i64;
                        live_t1_by_hk
                            .entry(hk)
                            .or_default()
                            .push((sum.conversation_id.clone(), st.timestamp));
                    }
                } else if st.classification == "hit" {
                    consec_abn = 0;
                }
            }
        }

        // 4. Active model family sync
        let primary_any = top_bundles
            .iter()
            .find(|b| !b.0.is_subagent)
            .or_else(|| top_bundles.first())
            .map(|b| &b.0);
        let active_family = if let Some(p) = primary_any {
            classify_model_pool(&p.model, &p.model_raw)
        } else {
            "gemini"
        };
        if !is_custom_account_view && active_family != self.last_quota_family {
            self.last_quota_family = active_family.to_string();
            let qres = self.quota_poller.poll(now, false, active_family);
            self.account_cache = qres.account;
            self.hub_pid_alive = qres.hub_pid_alive;
        }

        // 5. Log window evaluation (live vs historical anchor fallback; zero-clone ownership move!)
        let is_all_accounts_mixed = req_view == "__all__";
        let mut is_historical_rating = hr_key != "30m" || is_custom_account_view;
        let mut rating_anchor_ts = now;
        let mut historical_tag = String::new();
        let mut prior_hist_warning: Option<(String, String)> = None;

        // Pre-compute prior_hist_warning when live 30m just switched accounts and has no verified post-switch hit yet
        if hr_key == "30m" && !is_custom_account_view && current_acct_since_ts > 0.0 {
            let live_floor = live_win_start.max(current_acct_since_ts);
            let post_switch_hits: usize = top_bundles
                .iter()
                .filter(|b| !b.0.is_subagent)
                .flat_map(|b| b.1.iter())
                .filter(|s| s.timestamp >= live_floor - 2.0 && s.classification == "hit")
                .count();
            if post_switch_hits == 0 {
                let prior_step_ts = top_bundles
                    .iter()
                    .flat_map(|b| b.1.iter())
                    .filter(|s| s.timestamp < live_floor - 2.0)
                    .map(|s| s.timestamp)
                    .fold(0.0_f64, f64::max);
                let prior_err_ts = self
                    .log_tailer
                    .query_window(lookback_cutoff, live_floor - 2.0)
                    .into_iter()
                    .filter(|ev| {
                        acct_matches(ev.timestamp)
                            && matches!(ev.category.as_str(), "503" | "timeout" | "403")
                    })
                    .map(|ev| ev.timestamp)
                    .fold(0.0_f64, f64::max);
                let p_anchor = prior_step_ts.max(prior_err_ts);
                if p_anchor > 0.0 {
                    let p_win_s = p_anchor - win_sec;
                    let mut p_evs: Vec<LogEvent> = self
                        .log_tailer
                        .query_window_with_meta(p_win_s, p_anchor)
                        .into_iter()
                        .filter(|(ev, _)| acct_matches(ev.timestamp))
                        .map(|(mut ev, tk)| {
                            ev.timeout_kind = tk as u8;
                            ev
                        })
                        .collect();
                    annotate_log_events_with_conversations(
                        &mut p_evs,
                        &error_sources,
                        &self.log_tailer,
                        0.0,
                        Some(&self.model_enum_map),
                        Some(&acct_matches),
                    );
                    let p403 = p_evs.iter().filter(|e| e.category == "403").count();
                    let p503 = p_evs.iter().filter(|e| e.category == "503").count();
                    let p_srv_to = p_evs
                        .iter()
                        .filter(|e| {
                            e.category == "timeout"
                                && !e.is_heavy_media_timeout
                                && !e.is_proxy_outage_timeout
                                && TimeoutKind::from_u8(e.timeout_kind).counts_toward_server_t2()
                        })
                        .count();
                    let mut p_consec = 0usize;
                    let mut p_freq_t1 = false;
                    for b in &top_bundles {
                        let p_st: Vec<&StepRecord> = b
                            .1
                            .iter()
                            .filter(|s| s.timestamp >= p_win_s && s.timestamp <= p_anchor + 2.0)
                            .collect();
                        let mut cm = 0usize;
                        for s in p_st.iter().rev() {
                            if s.classification == "abnormal_miss" {
                                cm += 1;
                            } else {
                                break;
                            }
                        }
                        p_consec = p_consec.max(cm);
                        let r10_start = p_st.len().saturating_sub(10);
                        let p_abn = p_st[r10_start..]
                            .iter()
                            .filter(|s| s.classification == "abnormal_miss")
                            .count();
                        let p_hit = p_st[r10_start..]
                            .iter()
                            .filter(|s| s.classification == "hit")
                            .count();
                        let p_cach = p_abn + p_hit;
                        if p_abn >= 4 && p_cach >= 4 && (p_hit as f64 / p_cach as f64) < 0.5 {
                            p_freq_t1 = true;
                        }
                    }
                    let has_live_main = top_bundles
                        .iter()
                        .any(|b| !b.0.is_subagent && b.0.latest_timestamp >= live_floor - 2.0);
                    let has_live_any = top_bundles
                        .iter()
                        .any(|b| b.0.latest_timestamp >= live_floor - 2.0);
                    let (suf_403, suf_std) = if has_live_main {
                        ("首步冷启尚未验真", "首步冷启待次拍验真")
                    } else if has_live_any {
                        ("仅子代理冷启采样，待主对话新步验真", "仅子代理冷启采样，待主对话新步验真")
                    } else {
                        ("尚无新对话采样，待发新步验真", "尚无新对话采样，待发新步验真")
                    };
                    let age_txt = format_relative_age((now - p_anchor).max(0.0));
                    if p403 > 0 {
                        prior_hist_warning = Some((
                            "403".to_string(),
                            format!("前序历史曾触发 403（{age_txt}），{suf_403}"),
                        ));
                    } else if p_srv_to + p503 >= 2 {
                        prior_hist_warning = Some((
                            "T2".to_string(),
                            format!("前序历史曾触发 T2 限流（{age_txt}），{suf_std}"),
                        ));
                    } else if p_consec >= T1_CONSEC_MISS_THRESHOLD {
                        prior_hist_warning = Some((
                            "T1".to_string(),
                            format!("前序历史曾连续 {p_consec} 步掉缓存 T1（{age_txt}），{suf_std}"),
                        ));
                    } else if p_freq_t1 {
                        prior_hist_warning = Some((
                            "T1".to_string(),
                            format!("前序历史曾频繁掉缓存 T1（{age_txt}），{suf_std}"),
                        ));
                    }
                }
            }
        }

        let (eval_cutoff_ts, eval_end_ts, mut recent_bundles): (
            f64,
            f64,
            Vec<(ConversationSummary, Vec<StepRecord>, Vec<GenMetrics>)>,
        ) = if hr_key == "30m" {
            let live_evs_raw: Vec<LogEvent> = self
                .log_tailer
                .query_window(live_win_start, now)
                .into_iter()
                .filter(|ev| acct_matches(ev.timestamp))
                .collect();
            let live_err_cnt = live_evs_raw
                .iter()
                .filter(|ev| matches!(ev.category.as_str(), "503" | "timeout" | "403"))
                .count();
            let has_live_b = top_bundles
                .iter()
                .any(|b| b.0.latest_timestamp >= live_win_start);
            if has_live_b || live_err_cnt > 0 {
                if is_custom_account_view {
                    is_historical_rating = true;
                    let scope_lbl = if resolved_account.is_empty() {
                        "全机"
                    } else {
                        resolved_account.as_str()
                    };
                    historical_tag = format!("历史视角 · {scope_lbl}");
                }
                let mut live_b = Vec::new();
                for b in top_bundles {
                    if b.0.latest_timestamp >= live_win_start {
                        live_b.push(b);
                    } else if !b.0.is_subagent
                        && (b.0.freshness_remaining_sec.is_some()
                            || !b.0.freshness_invalid_reason.is_empty())
                    {
                        extra_freshness_pool.push(b.0);
                    }
                }
                (eval_floor_for_live, now, live_b)
            } else if is_custom_account_view {
                is_historical_rating = true;
                historical_tag = format!("{hr_label}汇总");
                (live_win_start, now, Vec::new())
            } else {
                let latest_step_ts = top_bundles
                    .first()
                    .map(|b| b.0.latest_timestamp)
                    .unwrap_or(0.0);
                let latest_err_ts = self
                    .log_tailer
                    .query_window(lookback_cutoff, now)
                    .into_iter()
                    .filter(|ev| {
                        acct_matches(ev.timestamp)
                            && matches!(ev.category.as_str(), "503" | "timeout" | "403")
                    })
                    .map(|ev| ev.timestamp)
                    .fold(0.0_f64, f64::max);
                let anchor = latest_step_ts.max(latest_err_ts);
                if anchor > 0.0 {
                    is_historical_rating = true;
                    rating_anchor_ts = anchor;
                    historical_tag = format!("历史参考 · {}", format_relative_age((now - anchor).max(0.0)));
                    let cut = anchor - win_sec;
                    let mut hist_b = Vec::new();
                    for b in top_bundles {
                        if b.0.latest_timestamp >= cut {
                            hist_b.push(b);
                        } else if !b.0.is_subagent
                            && (b.0.freshness_remaining_sec.is_some()
                                || !b.0.freshness_invalid_reason.is_empty())
                        {
                            extra_freshness_pool.push(b.0);
                        }
                    }
                    (cut, anchor, hist_b)
                } else {
                    (live_win_start, now, Vec::new())
                }
            }
        } else {
            is_historical_rating = true;
            historical_tag = format!("{hr_label}汇总");
            let cut = range_start_ts;
            let latest_ts = top_bundles
                .first()
                .map(|b| b.0.latest_timestamp)
                .unwrap_or(0.0);
            if latest_ts > 0.0 {
                rating_anchor_ts = latest_ts;
            }
            (cut, now, top_bundles)
        };

        // Recompute miss/hit eval stats strictly within eval_cutoff_ts for 30m views (1:1 Python engine_poll.py)
        if hr_key == "30m" {
            for b in &mut recent_bundles {
                recompute_conv_eval_stats(&mut b.0, &b.1, eval_cutoff_ts);
            }
            if let Some(ref tc) = target_conv {
                if let Some(updated) = recent_bundles
                    .iter()
                    .find(|b| b.0.conversation_id == tc.conversation_id)
                {
                    target_conv = Some(updated.0.clone());
                }
            }
        }

        // Build freshness_pool AFTER recompute_conv_eval_stats so zone & invalid_reason match latest eval stats!
        let mut freshness_pool: Vec<ConversationSummary> = Vec::new();
        for b in &recent_bundles {
            if !b.0.is_subagent
                && (b.0.freshness_remaining_sec.is_some()
                    || !b.0.freshness_invalid_reason.is_empty())
            {
                freshness_pool.push(b.0.clone());
            }
        }
        freshness_pool.extend(extra_freshness_pool);

        // Annotate log events in eval window & today
        let proxy_acct_since = if hr_key == "30m" && !is_historical_rating && !is_custom_account_view {
            current_acct_since_ts
        } else {
            0.0
        };
        let mut eval_events: Vec<LogEvent> = self
            .log_tailer
            .query_window_with_meta(eval_cutoff_ts, eval_end_ts)
            .into_iter()
            .filter(|(ev, _)| acct_matches(ev.timestamp))
            .map(|(mut ev, tk)| {
                ev.timeout_kind = tk as u8;
                ev
            })
            .collect();
        annotate_log_events_with_conversations(
            &mut eval_events,
            &error_sources,
            &self.log_tailer,
            proxy_acct_since,
            Some(&self.model_enum_map),
            Some(&acct_matches),
        );
        drop(error_sources);

        let all_today_events = self.log_tailer.query_window_with_meta(today_start, now);
        let (mut m503, mut mto, mut m403, mut mret) = (0usize, 0usize, 0usize, 0usize);
        let (mut t503, mut tto, mut t403, mut tret) = (0usize, 0usize, 0usize, 0usize);
        for (ev, tk) in &all_today_events {
            let count_to = matches!(
                tk,
                TimeoutKind::InferenceServer
                    | TimeoutKind::HeavyMedia
                    | TimeoutKind::ProxyOutage
                    | TimeoutKind::NetworkDisconnect
            );
            match ev.category.as_str() {
                "503" => m503 += 1,
                "timeout" if count_to => mto += 1,
                "403" => m403 += 1,
                "retry" => mret += 1,
                _ => {}
            }
            if acct_matches(ev.timestamp) {
                match ev.category.as_str() {
                    "503" => t503 += 1,
                    "timeout" if count_to => tto += 1,
                    "403" => t403 += 1,
                    "retry" => tret += 1,
                    _ => {}
                }
            }
        }

        let mut r503 = 0usize;
        let mut rto = 0usize;
        let mut r403 = 0usize;
        let mut r403_verify = 0usize;
        let mut last_verify_403_ts = 0.0_f64;
        let mut rret = 0usize;
        let mut heavy_to = 0usize;
        let mut proxy_to = 0usize;
        let mut net_disconnect_to = 0usize;
        let mut unverified_to = 0usize;
        let mut verified_r503 = 0usize;
        let mut last_verified_503_ts = 0.0_f64;
        let mut stage1_bound_infer_to = 0usize;
        let mut last_stage1_infer_to_ts = 0.0_f64;
        let mut last_t2_error_ts = 0.0_f64;
        let mut last_t2_error_model = String::new();
        let mut by_cat: HashMap<String, Vec<LogEvent>> = HashMap::from([
            ("503".to_string(), Vec::new()),
            ("timeout".to_string(), Vec::new()),
            ("403".to_string(), Vec::new()),
            ("retry".to_string(), Vec::new()),
        ]);
        let mut notable: Vec<LogEvent> = Vec::new();
        for ev in &eval_events {
            match ev.category.as_str() {
                "503" => {
                    r503 += 1;
                    notable.push(ev.clone());
                    if ev.is_verified_inference_503 {
                        verified_r503 += 1;
                        if ev.timestamp > last_verified_503_ts {
                            last_verified_503_ts = ev.timestamp;
                        }
                    }
                    if ev.timestamp >= last_t2_error_ts {
                        last_t2_error_ts = ev.timestamp;
                        if !ev.model.is_empty() {
                            last_t2_error_model = ev.model.clone();
                        }
                    }
                }
                "timeout" => {
                    let tk = TimeoutKind::from_u8(ev.timeout_kind);
                    rto += 1;
                    if ev.is_heavy_media_timeout || tk == TimeoutKind::HeavyMedia {
                        heavy_to += 1;
                        notable.push(ev.clone());
                    } else if tk == TimeoutKind::NetworkDisconnect {
                        net_disconnect_to += 1;
                        notable.push(ev.clone());
                    } else if ev.is_proxy_outage_timeout || tk == TimeoutKind::ProxyOutage {
                        proxy_to += 1;
                        notable.push(ev.clone());
                    } else if tk == TimeoutKind::UnverifiedSource || tk == TimeoutKind::NonInference {
                        unverified_to += 1;
                    } else {
                        notable.push(ev.clone());
                        if ev.is_stage1_bound {
                            stage1_bound_infer_to += 1;
                            if ev.timestamp > last_stage1_infer_to_ts {
                                last_stage1_infer_to_ts = ev.timestamp;
                            }
                        }
                        if ev.timestamp >= last_t2_error_ts {
                            last_t2_error_ts = ev.timestamp;
                            if !ev.model.is_empty() {
                                last_t2_error_model = ev.model.clone();
                            }
                        }
                    }
                }
                "403" => {
                    r403 += 1;
                    if ev.is_verify_challenge_403 {
                        r403_verify += 1;
                        if ev.timestamp >= last_verify_403_ts {
                            last_verify_403_ts = ev.timestamp;
                        }
                    }
                    notable.push(ev.clone());
                }
                "retry" => {
                    rret += 1;
                }
                _ => {}
            }
            if let Some(v) = by_cat.get_mut(&ev.category) {
                v.push(ev.clone());
            }
        }
        for v in by_cat.values_mut() {
            if v.len() > 12 {
                let cut = v.len() - 12;
                v.drain(..cut);
            }
        }
        let recent_events_top3 = if notable.len() > 3 {
            notable[notable.len() - 3..].to_vec()
        } else {
            notable.clone()
        };

        // 6. Proxy outage detection (account-filtered + 5m+6-step recovery for both burst and proxy timeouts)
        let eff_online = self.account_cache.online || is_custom_account_view;
        let is_live_30m =
            !is_historical_rating && !is_custom_account_view && hr_key == "30m" && self.account_cache.online;
        let mut proxy_outage_recent = 0usize;
        let mut proxy_outage_active = false;
        let mut proxy_outage_note = String::new();
        let mut proxy_outage_timeout_active_count = if is_historical_rating { 0 } else { proxy_to };
        if eff_online {
            let (ocnt, _os, oe, _ob, okind) = self.log_tailer.get_proxy_outage_detail(
                now,
                win_min,
                proxy_acct_since,
                Some(eval_cutoff_ts),
                Some(eval_end_ts),
                Some(&acct_matches),
            );
            if ocnt > 0 && oe > 0.0 {
                let hm = Local
                    .timestamp_opt(oe.floor() as i64, 0)
                    .earliest()
                    .map(|dt| dt.format("%H:%M").to_string())
                    .unwrap_or_default();
                let is_tls = matches!(okind, "tls_5m" | "tls_60s");
                let brief = if is_tls {
                    format!("{ocnt}次跨接口TLS超时")
                } else {
                    format!("{ocnt}次跨接口断连")
                };
                let span = if okind == "tls_5m" { "5m内" } else { "60s内" };
                if is_live_30m {
                    let age = now - oe;
                    if age <= 900.0 {
                        let post_steps: usize = recent_bundles
                            .iter()
                            .filter(|b| !b.0.is_subagent)
                            .map(|b| b.1.iter().filter(|s| s.timestamp > oe + 1.0).count())
                            .sum();
                        if age >= 300.0 && post_steps >= 6 {
                            proxy_outage_note = format!("前序代理断流 ({hm} {brief}) 已平复");
                        } else {
                            proxy_outage_active = true;
                            proxy_outage_recent = ocnt;
                            proxy_outage_note = format!(
                                "代理线路疑似断流 ({hm} {span} {brief}，非服务端限流)"
                            );
                        }
                    }
                } else {
                    proxy_outage_recent = ocnt;
                    proxy_outage_note = format!("{hm} 曾发生 {brief}");
                }
            }
            if is_live_30m && proxy_to > 0 {
                let latest_pto_ts = eval_events
                    .iter()
                    .filter(|e| e.category == "timeout" && e.is_proxy_outage_timeout && !e.is_heavy_media_timeout)
                    .map(|e| e.timestamp)
                    .fold(0.0_f64, f64::max);
                if latest_pto_ts > 0.0 {
                    let pto_age = now - latest_pto_ts;
                    let pto_post_steps: usize = recent_bundles
                        .iter()
                        .filter(|b| !b.0.is_subagent)
                        .map(|b| b.1.iter().filter(|s| s.timestamp > latest_pto_ts + 1.0).count())
                        .sum();
                    if pto_age >= 300.0 && pto_post_steps >= 6 {
                        proxy_outage_timeout_active_count = 0;
                    }
                }
            }
        }

        let post_verify_403_main_steps: usize =
            if r403 > 0 && r403 == r403_verify && last_verify_403_ts > 0.0 {
                recent_bundles
                    .iter()
                    .filter(|b| !b.0.is_subagent)
                    .map(|b| {
                        b.1.iter()
                            .filter(|s| s.timestamp > last_verify_403_ts + 1.0)
                            .count()
                    })
                    .sum()
            } else {
                0
            };

        // 7. Model performance stats & Steps aggregation (move-drop heavy step/gen vecs BEFORE 15d hist scan!)
        let model_stats = self.compute_recent_model_stats(
            &recent_bundles,
            eval_cutoff_ts,
            last_t2_error_ts,
            hr_key != "30m",
        );
        let recent_active: Vec<ConversationSummary> =
            recent_bundles.into_iter().map(|b| b.0).collect();

        let t_pre_hist = t_all.elapsed().as_millis();
        let mem_pre_hist = if prof { sample_proc_mem_mb() } else { (0.0, 0.0) };
        let hist_hourly_map = if !resolved_account.is_empty() {
            self.get_cached_history_hourly_buckets(
                now,
                today_start,
                &timeline,
                &cur_acct_label,
                &resolved_account,
                &hot_hist_done,
                hot_hist_events,
            )
        } else {
            HashMap::new()
        };
        drop(hot_hist_done);
        let t_post_hist = t_all.elapsed().as_millis();
        let mem_post_hist = if prof { sample_proc_mem_mb() } else { (0.0, 0.0) };

        let (
            steps_scope_label,
            log_scope_label,
            today_steps,
            main_today_steps,
            subagent_today_steps,
            rolling_24h_steps,
            main_24h_steps,
            subagent_24h_steps,
            steps_3p_24h,
            steps_gemini_24h,
        ) = if !resolved_account.is_empty() {
            (
                resolved_account.clone(),
                resolved_account.clone(),
                account_today_steps,
                account_main_today_steps,
                account_subagent_today_steps,
                account_24h_steps,
                account_main_24h_steps,
                account_subagent_24h_steps,
                account_p3_24h_steps,
                account_24h_steps.saturating_sub(account_p3_24h_steps),
            )
        } else {
            (
                "全机".to_string(),
                "全机".to_string(),
                total_today_steps,
                total_main_today_steps,
                total_subagent_today_steps,
                total_24h_steps,
                total_main_24h_steps,
                total_subagent_24h_steps,
                total_p3_24h_steps,
                total_24h_steps.saturating_sub(total_p3_24h_steps),
            )
        };
        let steps_pool_24h = if active_family == "3p" {
            steps_3p_24h
        } else {
            steps_gemini_24h
        };

        let (peak_hour_steps_today, peak_hour_label) = hourly_counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
            .map(|(hr, cnt)| (cnt, format!("{hr:02}:00-{:02}:00", (hr + 1) % 24)))
            .unwrap_or((0, String::new()));

        let today_ymd = Local
            .timestamp_opt(now.floor() as i64, 0)
            .earliest()
            .map(|dt| (dt.year(), dt.month(), dt.day()))
            .unwrap_or((1970, 1, 1));
        let (peak_hour_steps_24h, peak_hour_label_24h) = hourly_24h_local
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
            .map(|((py, pm, pd, ph), cnt)| {
                let span = format!("{ph:02}:00-{:02}:00", (ph + 1) % 24);
                let lbl = if (py, pm, pd) < today_ymd {
                    format!("昨日 {span}")
                } else {
                    span
                };
                (cnt, lbl)
            })
            .unwrap_or((0, String::new()));

        // 8. Adaptive 24h step limits
        let base_warn = self.config.daily_steps_warn.max(10) as usize;
        let base_alert = self.config.daily_steps_alert.max(20) as usize;
        let account_tier_norm = if !resolved_account.is_empty() {
            if self.account_cache.online
                && self.account_cache.short_label.eq_ignore_ascii_case(&resolved_account)
                && !self.account_cache.tier.is_empty()
            {
                normalize_tier_norm(&self.account_cache.tier).to_string()
            } else {
                normalize_tier_norm(&self.ledger.account_tier(&resolved_account)).to_string()
            }
        } else {
            String::new()
        };

        let mut all_buckets = self.ledger.all_hourly_buckets();
        let mut all_tiers = self.ledger.all_account_tiers();
        if !resolved_account.is_empty() && !account_tier_norm.is_empty() {
            all_tiers.insert(resolved_account.clone(), account_tier_norm.clone());
        }
        // Merge 15-day scanned historical hourly buckets with ledger buckets (1:1 Python _merge_account_hourly_buckets)
        for (scan_acct_low, scan_hmap) in &hist_hourly_map {
            let match_k = all_buckets
                .keys()
                .find(|k| k.eq_ignore_ascii_case(scan_acct_low))
                .cloned()
                .unwrap_or_else(|| {
                    if !resolved_account.is_empty() && resolved_account.eq_ignore_ascii_case(scan_acct_low) {
                        resolved_account.clone()
                    } else {
                        scan_acct_low.clone()
                    }
                });
            let p_tier = all_tiers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(scan_acct_low))
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            let p_dm = tier_deg_min(normalize_tier_norm(p_tier));
            let target = all_buckets.entry(match_k).or_default();
            for (&hk, hb) in scan_hmap {
                let prev = target.entry(hk).or_default();
                let merged_s = prev.steps.max(hb.steps);
                let merged_deg = prev.degraded || hb.degraded;
                prev.steps = merged_s;
                prev.degraded = merged_deg;
                prev.deg_kind = merge_degraded_kind(&prev.deg_kind, &hb.deg_kind, merged_deg);
                if merged_deg {
                    prev.degraded_at = pick_preferred_deg_at(prev.degraded_at, hb.degraded_at, p_dm);
                    prev.deg_src = merge_deg_src(prev.deg_src, hb.deg_src);
                } else {
                    prev.degraded_at = None;
                    prev.deg_src = 0;
                }
                prev.main_steps = prev.main_steps.max(hb.main_steps);
                prev.sub_steps = prev.sub_steps.max(hb.sub_steps);
                prev.light_steps = prev.light_steps.max(hb.light_steps).min(merged_s);
                prev.third_party_steps = prev.third_party_steps.max(hb.third_party_steps).min(merged_s);
                prev.uncached_k = prev.uncached_k.max(hb.uncached_k);
            }
        }
        // Determine causal t1_single vs t1_multi for today's live T1 hours ([t1_ts-120s, t1_ts+600s])
        let mut live_t1_kind_by_hk: HashMap<i64, &'static str> = HashMap::new();
        for (deg_hk, t1_items) in &live_t1_by_hk {
            let distinct_cids: HashSet<&str> = t1_items.iter().map(|x| x.0.as_str()).collect();
            let mut is_single_t1 = false;
            if distinct_cids.len() == 1 {
                let culprit_cid = *distinct_cids.iter().next().unwrap();
                let t1_ts = t1_items.iter().map(|x| x.1).fold(0.0_f64, f64::max);
                let lo_w = t1_ts - 120.0;
                let hi_w = t1_ts + 600.0;
                let mut other_hits = 0usize;
                let mut other_hits_after = 0usize;
                for (hts, hcid) in &live_main_hits {
                    if *hts >= lo_w && *hts <= hi_w && hcid != culprit_cid {
                        other_hits += 1;
                        if *hts >= t1_ts {
                            other_hits_after += 1;
                        }
                    }
                }
                if other_hits_after >= 1 {
                    let other_abns = live_main_abns
                        .iter()
                        .filter(|(ats, acid)| *ats >= lo_w && *ats <= hi_w && acid != culprit_cid)
                        .count();
                    if other_hits >= 10
                        || (other_hits as f64 / (other_hits + other_abns) as f64) >= 0.80
                    {
                        is_single_t1 = true;
                    }
                }
            }
            live_t1_kind_by_hk.insert(*deg_hk, if is_single_t1 { "t1_single" } else { "t1_multi" });
        }

        if !resolved_account.is_empty() {
            let own = all_buckets.entry(resolved_account.clone()).or_default();
            let live_left_h = (rolling_24h_cutoff / 3600.0).floor() as i64;
            for (&hk, b) in &account_24h_utc_buckets {
                if hk <= live_left_h && own.get(&hk).is_some_and(|p| p.steps >= b.steps) {
                    continue;
                }
                let prev = own.entry(hk).or_default();
                let merged_s = prev.steps.max(b.steps);
                prev.steps = merged_s;
                prev.main_steps = prev.main_steps.max(b.main_steps);
                prev.sub_steps = prev.sub_steps.max(b.sub_steps);
                prev.light_steps = prev.light_steps.max(b.light_steps).min(merged_s);
                prev.third_party_steps = prev.third_party_steps.max(b.third_party_steps).min(merged_s);
                let b_uc_k = account_24h_utc_uc_raw
                    .get(&hk)
                    .map_or(b.uncached_k, |&raw_v| ((raw_v as f64) / 1000.0).round_ties_even() as usize);
                prev.uncached_k = prev.uncached_k.max(b_uc_k);
            }
            for (&deg_hk, &kind) in &live_t1_kind_by_hk {
                let Some(prev) = own.get_mut(&deg_hk) else {
                    continue;
                };
                if prev.steps == 0 {
                    continue;
                }
                if kind == "t1_single" {
                    prev.deg_kind = merge_degraded_kind(&prev.deg_kind, "t1_single", prev.degraded);
                } else {
                    prev.degraded = true;
                    prev.deg_kind = merge_degraded_kind(&prev.deg_kind, "t1_multi", true);
                }
            }
        }

        let live_wk_burn = if !is_custom_account_view && self.account_cache.online {
            self.account_cache
                .pools
                .get(active_family)
                .and_then(|p| p.weekly_burn_pct_per_hour)
        } else {
            None
        };
        let ledger_24h_has_deg = if !resolved_account.is_empty() {
            let cur_h = (now / 3600.0).floor() as i64;
            let start_h = cur_h - 23;
            all_buckets
                .get(&resolved_account)
                .is_some_and(|m| m.iter().any(|(&hk, b)| hk >= start_h && hk <= cur_h && b.degraded))
        } else {
            false
        };

        let mut adaptive_inp = AdaptiveStepsInput {
            account_label: resolved_account.clone(),
            account_tier: account_tier_norm.clone(),
            base_warn,
            base_alert,
            current_24h_steps: rolling_24h_steps,
            current_24h_light_steps: account_lt_24h_steps,
            current_24h_3p_steps: steps_3p_24h,
            current_24h_uncached_k: (account_uc_raw_24h / 1000) as usize,
            current_24h_has_degradation: false,
            live_grade: "T0".to_string(),
            quota_family: active_family.to_string(),
            five_hour_pct: if !is_custom_account_view && self.account_cache.online {
                self.account_cache.five_hour_pct
            } else {
                None
            },
            weekly_pct: if !is_custom_account_view && self.account_cache.online {
                self.account_cache.weekly_pct
            } else {
                None
            },
            burn_pct_per_hour: if !is_custom_account_view && self.account_cache.online {
                self.account_cache.burn_pct_per_hour
            } else {
                None
            },
            weekly_burn_pct_per_hour: live_wk_burn,
            will_exhaust_before_reset: !is_custom_account_view
                && self.account_cache.online
                && self.account_cache.will_exhaust_before_reset,
            last_1h_steps: Some(last_1h_steps),
            now_ts: now,
        };
        let prev_anchor = if !resolved_account.is_empty() {
            self.ledger.adaptive_anchor_for(&resolved_account)
        } else {
            None
        };
        let mut adaptive = if !resolved_account.is_empty() {
            compute_adaptive_steps_v3(&adaptive_inp, &all_buckets, &all_tiers, prev_anchor)
        } else {
            crate::adaptive_steps::AdaptiveStepsResult {
                warn_limit: base_warn,
                alert_limit: base_alert,
                base_alert,
                mode: "default".to_string(),
                note: "初始建议值".to_string(),
                effective_weighted_24h: rolling_24h_steps,
                anchor_alert: base_alert,
                ..Default::default()
            }
        };

        // 9. Health grade evaluation & primary conversation selection
        // Priority: real manual USER_INPUT (within 1800s & active within 600s) -> 45s sticky debounce -> latest main/conv
        let eval_primary_idx: Option<usize> = {
            let manual_cand = recent_active
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    !c.is_subagent
                        && c.last_user_input_ts > 0.0
                        && (now - c.last_user_input_ts) <= 1800.0
                        && (now - c.latest_timestamp) <= 600.0
                })
                .max_by(|(_, a), (_, b)| {
                    a.last_user_input_ts
                        .total_cmp(&b.last_user_input_ts)
                        .then_with(|| a.latest_timestamp.total_cmp(&b.latest_timestamp))
                })
                .map(|(i, _)| i);
            if let Some(mi) = manual_cand {
                let cid = &recent_active[mi].conversation_id;
                if self.sticky_primary_cid != *cid {
                    self.sticky_primary_cid = cid.clone();
                    self.sticky_primary_since = now;
                }
                Some(mi)
            } else {
                let latest_main = recent_active.iter().position(|c| !c.is_subagent);
                let sticky_idx = if !self.sticky_primary_cid.is_empty() {
                    recent_active
                        .iter()
                        .position(|c| !c.is_subagent && c.conversation_id == self.sticky_primary_cid)
                } else {
                    None
                };
                let chosen = match (sticky_idx, latest_main) {
                    (Some(si), Some(li)) if si != li => {
                        let sticky_c = &recent_active[si];
                        let lead_c = &recent_active[li];
                        let age_since_switch = (now - self.sticky_primary_since).max(0.0);
                        if age_since_switch < 45.0
                            && (lead_c.latest_timestamp - sticky_c.latest_timestamp) < 45.0
                        {
                            Some(si)
                        } else {
                            Some(li)
                        }
                    }
                    (_, Some(li)) => Some(li),
                    _ => (!recent_active.is_empty()).then_some(0),
                };
                if let Some(ci) = chosen {
                    let cid = &recent_active[ci].conversation_id;
                    if self.sticky_primary_cid != *cid {
                        self.sticky_primary_cid = cid.clone();
                        self.sticky_primary_since = now;
                    }
                }
                chosen
            }
        };
        let eval_primary = eval_primary_idx.and_then(|i| recent_active.get(i));
        let primary_conversation_id = eval_primary
            .map(|c| c.conversation_id.clone())
            .unwrap_or_default();
        let active_model = eval_primary
            .map(|c| c.model.clone())
            .unwrap_or_else(|| "等待请求".to_string());

        let latest_heavy_to_summary = eval_events
            .iter()
            .rev()
            .find(|e| e.category == "timeout" && e.is_heavy_media_timeout)
            .map(|e| e.summary.as_str())
            .unwrap_or("");
        let latest_srv_to_summary = eval_events
            .iter()
            .rev()
            .find(|e| {
                e.category == "timeout"
                    && !e.is_heavy_media_timeout
                    && !e.is_proxy_outage_timeout
                    && TimeoutKind::from_u8(e.timeout_kind).counts_toward_server_t2()
            })
            .map(|e| e.summary.as_str())
            .unwrap_or("");
        let custom_empty_acct = if is_custom_account_view {
            resolved_account.as_str()
        } else {
            ""
        };
        let switched_acct_label =
            if !resolved_account.is_empty() && !is_custom_account_view && current_acct_since_ts > 0.0 {
                resolved_account.as_str()
            } else {
                ""
            };

        let health = evaluate_health(&HealthEvalInput {
            now_ts: eval_end_ts,
            is_online: eff_online,
            hub_pid_alive: self.account_cache.online || self.hub_pid_alive,
            has_live_transcript: if hr_key == "30m" { has_any_live_transcript } else { false },
            is_custom_account_view,
            is_historical_rating,
            is_all_accounts_mixed,
            historical_tag: &historical_tag,
            history_range: hr_key,
            active_model: &active_model,
            active_convs: &recent_active,
            model_stats: &model_stats,
            recent_503: r503,
            recent_timeout: rto,
            heavy_media_timeout_recent: heavy_to,
            proxy_outage_timeout_recent: proxy_to,
            proxy_outage_timeout_active_count: Some(proxy_outage_timeout_active_count),
            network_disconnect_timeout_recent: net_disconnect_to,
            unverified_timeout_recent: unverified_to,
            recent_403: r403,
            recent_verify_403: r403_verify,
            post_verify_403_main_steps,
            today_503: t503,
            custom_empty_acct,
            switched_acct_label,
            latest_heavy_timeout_summary: latest_heavy_to_summary,
            latest_timeout_summary: latest_srv_to_summary,
            proxy_outage_active,
            proxy_outage_note: &proxy_outage_note,
            last_t2_error_ts,
            last_t2_error_model: &last_t2_error_model,
            eff_steps: rolling_24h_steps,
            daily_steps_warn: adaptive.warn_limit,
            daily_steps_alert: adaptive.alert_limit,
            cfg_slow_tps: self.config.slow_tps_threshold,
            cfg_slow_ttft: self.config.slow_ttft_threshold_sec,
            prior_hist_warning,
            enum_map: Some(&self.model_enum_map),
        });

        let cur_h_now = (now / 3600.0).floor() as i64;
        // Secondary ledger firewall for permanent T2 persistence (1:1 with Python engine_poll.py):
        // Only write degraded=true to account_ledger.json when confirmed by verified >=2 inference HTTP 503 (deg_src=1),
        // or Stage-1 ERROR_MESSAGE-bound inference timeouts >=2 unrecovered for >=120s without non-light main recovery (deg_src=2).
        let post_t2_main_ok = model_stats
            .iter()
            .any(|m| !is_light_immune_model(&m.model) && m.main_fast_healthy_post_steps >= 1);
        let (ledger_confirmed_t2_src, confirmed_t2_ts): (u8, f64) = if health.grade == "T2" {
            if verified_r503 >= 2 {
                (1, last_verified_503_ts)
            } else if stage1_bound_infer_to >= 2
                && last_stage1_infer_to_ts > 0.0
                && (now - last_stage1_infer_to_ts) >= 120.0
                && !post_t2_main_ok
            {
                (2, last_stage1_infer_to_ts)
            } else {
                (0, 0.0)
            }
        } else {
            (0, 0.0)
        };
        let deg_ts_final: f64 = match health.grade.as_str() {
            "T2" => confirmed_t2_ts,
            "T3" => eval_events
                .iter()
                .filter(|e| e.category == "403")
                .map(|e| e.timestamp)
                .fold(0.0_f64, f64::max),
            "T1" => recent_active
                .iter()
                .filter(|c| {
                    c.last_abnormal_ts > 0.0
                        && (c.consec_miss >= T1_CONSEC_MISS_THRESHOLD
                            || (c.abnormal_in_recent10 >= 4
                                && c.cacheable_in_recent10 >= 4
                                && c.recent10_hit_ratio.is_some_and(|r| r < 0.5)))
                })
                .map(|c| c.last_abnormal_ts)
                .fold(0.0_f64, f64::max),
            _ => 0.0,
        };
        let deg_hk_for_t1 = if deg_ts_final > 0.0 {
            (deg_ts_final / 3600.0).floor() as i64
        } else {
            cur_h_now
        };
        let cur_t1_kind = live_t1_kind_by_hk.get(&deg_hk_for_t1).copied().unwrap_or("t1_multi");
        let is_account_deg_grade = match health.grade.as_str() {
            "T3" => true,
            "T2" => ledger_confirmed_t2_src > 0,
            "T1" => cur_t1_kind != "t1_single",
            _ => false,
        };
        let current_24h_has_deg_final = is_account_deg_grade || ledger_24h_has_deg;
        if !resolved_account.is_empty() && !is_historical_rating && !is_custom_account_view && health.grade != "T0" {
            adaptive_inp.live_grade = health.grade.clone();
            adaptive_inp.current_24h_has_degradation = is_account_deg_grade;
            adaptive = compute_adaptive_steps_v3(&adaptive_inp, &all_buckets, &all_tiers, prev_anchor);
        }

        // Persist hourly buckets, adaptive anchor & daily step profiles ONLY when live 30m and NOT read_only
        if is_live_30m && !resolved_account.is_empty() && !self.read_only {
            let left_edge_h = (rolling_24h_cutoff / 3600.0).floor() as i64;
            let deg_ts = deg_ts_final;
            let target_deg_h: Option<i64> = if matches!(health.grade.as_str(), "T1" | "T2" | "T3") && deg_ts > 0.0 {
                let raw_deg_h = (deg_ts / 3600.0).floor() as i64;
                if account_24h_utc_buckets
                    .get(&raw_deg_h)
                    .map(|b| b.steps > 0)
                    .unwrap_or(false)
                {
                    Some(raw_deg_h)
                } else if health.grade != "T1"
                    && rolling_24h_steps > 0
                    && account_24h_utc_buckets
                        .get(&(raw_deg_h - 1))
                        .map(|b| b.steps > 0)
                        .unwrap_or(false)
                {
                    // Anchor cross-midnight / top-of-hour 0-step T2/T3 to immediately preceding hour
                    // ONLY when an active step occurred inside prev_hour_grace_sec (1:1 with Python).
                    let last_step_before_deg = live_max_step_ts_by_hk
                        .get(&(raw_deg_h - 1))
                        .copied()
                        .filter(|&t| t <= deg_ts + 5.0)
                        .unwrap_or(0.0);
                    let prev_hour_grace_sec = (win_sec + 300.0).max(2100.0);
                    if last_step_before_deg > 0.0
                        && (last_step_before_deg / 3600.0).floor() as i64 == (raw_deg_h - 1)
                        && (deg_ts - last_step_before_deg) <= prev_hour_grace_sec
                    {
                        Some(raw_deg_h - 1)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            for (&hk, b) in &account_24h_utc_buckets {
                if b.steps == 0 || (hk <= left_edge_h && target_deg_h != Some(hk)) {
                    continue;
                }
                let mut rec = b.clone();
                if let Some(&raw_uc) = account_24h_utc_uc_raw.get(&hk) {
                    rec.uncached_k = rec.uncached_k.max(((raw_uc as f64) / 1000.0).round_ties_even() as usize);
                }
                if target_deg_h == Some(hk) {
                    let frozen_at = if (now - deg_ts).abs() <= 120.0 && rolling_24h_steps > 0 {
                        Some(rolling_24h_steps)
                    } else {
                        None
                    };
                    match health.grade.as_str() {
                        "T3" => {
                            rec.degraded = true;
                            rec.degraded_at = frozen_at;
                            rec.deg_kind = "t3".to_string();
                            rec.deg_src = 1;
                        }
                        "T2" => {
                            if ledger_confirmed_t2_src > 0 {
                                rec.degraded = true;
                                rec.degraded_at = frozen_at;
                                rec.deg_kind = "t2".to_string();
                                rec.deg_src = ledger_confirmed_t2_src;
                            }
                        }
                        _ => {
                            let t1_kind = live_t1_kind_by_hk.get(&hk).copied().unwrap_or(cur_t1_kind);
                            if t1_kind == "t1_single" {
                                rec.degraded = false;
                                rec.degraded_at = None;
                                rec.deg_kind = "t1_single".to_string();
                                rec.deg_src = 0;
                            } else {
                                rec.degraded = true;
                                rec.degraded_at = frozen_at;
                                rec.deg_kind = "t1_multi".to_string();
                                rec.deg_src = 0;
                            }
                        }
                    }
                }
                self.ledger
                    .upsert_hourly_bucket(&resolved_account, hk, rec, now);
            }
            if adaptive.anchor_alert > 0 {
                self.ledger.upsert_adaptive_anchor_guarded(
                    &resolved_account,
                    adaptive.anchor_alert,
                    now,
                    adaptive.rate_limited_hold,
                );
            }
            if today_steps > 0 {
                let today_str = Local
                    .timestamp_opt(now.floor() as i64, 0)
                    .earliest()
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .unwrap_or_else(|| "1970-01-01".to_string());
                let is_today_degraded = is_account_deg_grade
                    && deg_ts > 0.0
                    && deg_ts >= today_start
                    && (health.grade == "T3" || target_deg_h.is_some());
                self.ledger.upsert_daily_profile(
                    &resolved_account,
                    &today_str,
                    today_steps,
                    is_today_degraded,
                    if is_today_degraded { Some(today_steps) } else { None },
                );
            }
            if self.paths.brain_dir.is_dir() {
                let settled_end_h = ((now - 86_400.0) / 3600.0).floor() as i64;
                if !hist_hourly_map.is_empty() {
                    self.ledger
                        .merge_settled_history_buckets(&hist_hourly_map, settled_end_h, now);
                }
                self.ledger.set_hist_backfill_until_h(settled_end_h);
            }
            self.ledger.flush();
        }

        // IDLE state sanitization
        let mut final_r503 = r503;
        let mut final_rto = rto;
        let mut final_r403 = r403;
        let mut final_rret = rret;
        let mut final_heavy_to = heavy_to;
        let mut final_proxy_to = proxy_to;
        let mut final_last_t2 = last_t2_error_ts;
        let mut final_t2_note = health.t2_recovery_note.clone();
        let mut final_proxy_recent = proxy_outage_recent;
        let mut final_proxy_note = proxy_outage_note.clone();
        let mut final_culprit = health.cache_culprit_summary.clone();
        let mut final_recent_events = recent_events_top3;
        let mut final_by_cat = by_cat;
        if health.grade == "IDLE" && !is_custom_account_view {
            final_r503 = 0;
            final_rto = 0;
            final_r403 = 0;
            final_rret = 0;
            final_heavy_to = 0;
            final_proxy_to = 0;
            final_last_t2 = 0.0;
            final_t2_note.clear();
            final_proxy_recent = 0;
            final_proxy_note.clear();
            final_culprit.clear();
            final_recent_events.clear();
            for v in final_by_cat.values_mut() {
                v.clear();
            }
        }

        // 10. Large-context freshness list
        let mut large_freshness_list: Vec<ConversationSummary> = if is_custom_account_view
            || (!self.account_cache.online && (hr_key != "30m" || !has_any_live_transcript))
        {
            Vec::new()
        } else {
            let mut v: Vec<ConversationSummary> = freshness_pool;
            v.sort_by_key(freshness_sort_key);
            v.truncate(12);
            v
        };
        let (
            min_fresh_sec,
            min_fresh_conv,
            min_fresh_title,
            min_fresh_ctx,
            min_fresh_invalid,
            min_fresh_window_sec,
            min_fresh_rescue_sec,
            min_fresh_expire_sec,
            min_fresh_hit_prob_pct,
            min_fresh_basis,
            min_fresh_zone,
            expiring_soon_count,
        ) = if let Some(head) = large_freshness_list.first() {
            let exp_cnt = large_freshness_list
                .iter()
                .filter(|fc| matches!(fc.freshness_zone.as_str(), "invalid" | "rescue" | "warn"))
                .count();
            (
                head.freshness_remaining_sec,
                head.short_id.clone(),
                head.title.clone(),
                head.context_tokens,
                head.freshness_invalid_reason.clone(),
                head.freshness_window_sec,
                head.freshness_rescue_sec,
                head.freshness_expire_sec,
                head.freshness_hit_prob_pct,
                head.freshness_basis.clone(),
                head.freshness_zone.clone(),
                exp_cnt,
            )
        } else {
            (
                None,
                String::new(),
                String::new(),
                0,
                String::new(),
                self.config.freshness_window_sec as i64,
                FRESHNESS_RESCUE_WINDOW_SEC,
                0,
                None,
                String::new(),
                String::new(),
                0,
            )
        };
        // Avoid unused mut warning
        let _ = &mut large_freshness_list;

        // 11. Slot inventory & optional auto-clean (never in read_only!)
        let mut slot_inv = self.read_slot_inventory(Some(now), false, false);
        let t_slots = t_all.elapsed().as_millis();
        if prof {
            let mem_end = sample_proc_mem_mb();
            eprintln!(
                "[AGY_PROFILE] log={}ms scan={}ms bundles={}ms hist={}ms slots={}ms total={}ms | start={:.1}/{:.1} log={:.1}/{:.1} scan={:.1}/{:.1} pre_hist={:.1}/{:.1} post_hist={:.1}/{:.1} end={:.1}/{:.1}",
                t_log,
                t_scan - t_quota,
                t_bundles - t_scan,
                t_post_hist - t_pre_hist,
                t_slots - t_post_hist,
                t_all.elapsed().as_millis(),
                mem_start.0, mem_start.1,
                mem_log.0, mem_log.1,
                mem_scan.0, mem_scan.1,
                mem_pre_hist.0, mem_pre_hist.1,
                mem_post_hist.0, mem_post_hist.1,
                mem_end.0, mem_end.1
            );
        }
        let is_host_idle_offline_now = !self.account_cache.online
            && !self.hub_pid_alive
            && (now - latest_host_transcript_ts) >= 15.0;
        let is_offline_idle = !self.hub_pid_alive
            && !self.account_cache.online
            && (is_host_idle_offline_now || health.grade == "IDLE");
        if is_offline_idle {
            if self.offline_since_ts <= 0.0 {
                self.offline_since_ts = now;
            }
        } else {
            self.offline_since_ts = 0.0;
        }
        if !self.read_only
            && self.config.slot_auto_clean_enabled
            && slot_inv.summary_db_ok
            && (self.last_auto_clean_ts <= 0.0 || (now - self.last_auto_clean_ts) >= 600.0)
        {
            let base_protect = self.config.slot_protect_age_min.max(MIN_PROTECT_AGE_MIN);
            let has_slot_cap = slot_inv.cap > 0;
            let trigger_th = self.config.slot_auto_trigger_threshold as usize;
            let alert_th = self.config.slot_alert_threshold as usize;
            let mut chosen_trigger = "";
            let mut chosen_age = base_protect;
            if is_offline_idle && (now - self.offline_since_ts) >= 15.0 {
                if slot_inv.cleanable_sub_count > 0 {
                    chosen_trigger = "auto_offline";
                    chosen_age = base_protect;
                } else if has_slot_cap && slot_inv.total_db >= trigger_th && slot_inv.cleanable_30m_count > 0 {
                    chosen_trigger = "auto_offline";
                    chosen_age = MIN_PROTECT_AGE_MIN;
                }
            } else if has_slot_cap && self.account_cache.online && slot_inv.total_db >= trigger_th {
                if slot_inv.cleanable_sub_count > 0 {
                    chosen_trigger = "auto_high_water";
                    chosen_age = base_protect;
                } else if slot_inv.total_db >= alert_th && slot_inv.cleanable_30m_count > 0 {
                    chosen_trigger = "auto_high_water";
                    chosen_age = MIN_PROTECT_AGE_MIN;
                }
            } else if !has_slot_cap && self.account_cache.online && slot_inv.cleanable_sub_count > 0 {
                if self.last_periodic_auto_clean_ts <= 0.0
                    || (now - self.last_periodic_auto_clean_ts) >= 1800.0
                {
                    chosen_trigger = "auto_periodic";
                    chosen_age = base_protect;
                }
            }
            if !chosen_trigger.is_empty() {
                self.last_auto_clean_ts = now;
                if chosen_trigger == "auto_periodic" {
                    self.last_periodic_auto_clean_ts = now;
                }
                let clean_mode = self.config.slot_clean_mode.clone();
                let arch_dir = self.config.slot_archive_dir.clone();
                let res = self.clean_old_subagents(chosen_age, &clean_mode, &arch_dir, chosen_trigger, false);
                let hm = Local
                    .timestamp_opt(res.finished_at.floor() as i64, 0)
                    .earliest()
                    .map(|dt| dt.format("%H:%M").to_string())
                    .unwrap_or_default();
                if !res.error.is_empty() {
                    self.last_auto_clean_summary = format!("{hm} 自动清理失败: {}", res.error);
                } else if res.removed_count > 0 {
                    self.last_auto_clean_summary = format!(
                        "{hm} 自动清理 {} 条子代理 ({})",
                        res.removed_count,
                        format_bytes_human(res.freed_bytes)
                    );
                    slot_inv = self.read_slot_inventory(Some(now), false, true);
                }
            }
        }

        // 12. Primary summary fields
        let primary_last_step = eval_primary.and_then(|c| c.recent_steps.last());
        let wasted_total: i64 = if hr_key == "30m" {
            recent_active.iter().map(|c| c.wasted_cold_tokens).sum()
        } else {
            recent_active
                .iter()
                .map(|c| {
                    if c.scoped_wasted_cold_tokens > 0 {
                        c.scoped_wasted_cold_tokens
                    } else {
                        c.wasted_cold_tokens
                    }
                })
                .sum()
        };

        let eval_mains_cnt = recent_active.iter().filter(|c| !c.is_subagent).count();
        let eval_subs_cnt = recent_active.len() - eval_mains_cnt;
        let total_matched_main = matched_in_eff_range_main.max(eval_mains_cnt);
        let total_matched_sub = matched_in_eff_range_sub.max(eval_subs_cnt);
        let total_matched_conversations =
            matched_in_eff_range_total.max(total_matched_main + total_matched_sub);

        let mut snap = MonitorSnapshot {
            generated_at: now,
            level: health.level,
            grade: health.grade,
            pressure: String::new(),
            headline: health.headline,
            sub_headline: health.sub_headline,
            active_model,
            primary_conversation_id,
            primary_hit_rate: eval_primary.map(|c| c.latest_hit_rate),
            primary_hit_avg10: eval_primary.and_then(|c| c.hit_avg10),
            primary_hit_avg10_n: eval_primary.map_or(0, |c| c.hit_avg10_n),
            primary_hit_classification: primary_last_step
                .map(|s| s.classification.clone())
                .unwrap_or_default(),
            primary_hit_reason: eval_primary
                .map(|c| c.latest_cache_reason.clone())
                .unwrap_or_default(),
            primary_hit_is_compact: primary_last_step.is_some_and(|s| s.is_compact),
            primary_hit_is_revert: primary_last_step.is_some_and(|s| s.is_revert),
            primary_tps: eval_primary.and_then(|c| c.tps),
            primary_tps_avg10_n: eval_primary.map_or(0, |c| c.tps_avg10_n),
            primary_tps_spread_pct: eval_primary.and_then(|c| c.tps_spread_pct),
            primary_tps_regime_shift: eval_primary.is_some_and(|c| c.tps_regime_shift),
            primary_ttft: eval_primary.and_then(|c| c.ttft_sec),
            primary_ttft_avg: eval_primary.and_then(|c| c.ttft_avg_sec),
            primary_ttft_max: eval_primary.and_then(|c| c.ttft_max_sec),
            primary_recent_ttfts: eval_primary
                .map(|c| c.recent_ttfts.clone())
                .unwrap_or_default(),
            primary_speed_status: eval_primary
                .map(|c| c.speed_status.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            primary_sustained_slow: eval_primary.is_some_and(|c| c.sustained_slow),
            primary_effective_slow_tps_th: eval_primary
                .map(|c| c.effective_slow_tps_th)
                .unwrap_or(self.config.slow_tps_threshold),
            primary_effective_slow_ttft_th: eval_primary
                .map(|c| c.effective_slow_ttft_th)
                .unwrap_or(self.config.slow_ttft_threshold_sec),
            primary_media_ttft_exempted: eval_primary.is_some_and(|c| c.media_ttft_exempted),
            primary_large_ctx_ttft_allowance_sec: eval_primary
                .map(|c| c.large_ctx_ttft_allowance_sec)
                .unwrap_or(0.0),
            min_freshness_sec: min_fresh_sec,
            min_freshness_conv: min_fresh_conv,
            min_freshness_title: min_fresh_title,
            min_freshness_ctx: min_fresh_ctx,
            min_freshness_invalid_reason: min_fresh_invalid,
            min_freshness_window_sec: min_fresh_window_sec,
            min_freshness_rescue_sec: min_fresh_rescue_sec,
            min_freshness_expire_sec: min_fresh_expire_sec,
            min_freshness_hit_prob_pct: min_fresh_hit_prob_pct,
            min_freshness_basis: min_fresh_basis,
            min_freshness_zone: min_fresh_zone,
            expiring_soon_count,
            freshness_window_sec: self.config.freshness_window_sec as i64,
            sliding_window_min: win_min,
            max_consec_miss: health.max_consec_miss,
            max_abnormal_recent10: health.max_abnormal_recent10,
            worst_recent10_hit_ratio: health.worst_recent10_hit_ratio,
            wasted_cold_tokens_total: wasted_total,
            cache_culprit_summary: final_culprit,
            today_steps,
            account_today_steps,
            total_today_steps,
            main_today_steps,
            subagent_today_steps,
            total_main_today_steps,
            total_subagent_today_steps,
            rolling_24h_steps: Some(rolling_24h_steps),
            account_24h_steps: Some(account_24h_steps),
            total_24h_steps: Some(total_24h_steps),
            main_24h_steps,
            subagent_24h_steps,
            total_main_24h_steps,
            total_subagent_24h_steps,
            peak_hour_steps_24h,
            peak_hour_label_24h,
            last_1h_steps,
            peak_hour_steps_today,
            peak_hour_label,
            daily_steps_warn: adaptive.warn_limit,
            daily_steps_alert: adaptive.alert_limit,
            daily_steps_base_alert: base_alert,
            daily_steps_limit_mode: adaptive.mode,
            daily_steps_limit_note: adaptive.note,
            account_hist_safe_peak: adaptive.hist_safe_peak,
            steps_scope_label,
            current_24h_has_degradation: current_24h_has_deg_final,
            steps_detail_lines: adaptive.detail_lines,
            steps_peer_prior_peak: adaptive.peer_prior_peak,
            steps_peer_weight_pct: adaptive.peer_weight_pct,
            steps_effective_weighted_24h: if adaptive.effective_weighted_24h > 0 {
                adaptive.effective_weighted_24h
            } else {
                rolling_24h_steps
            },
            steps_pool_24h,
            steps_gemini_24h,
            steps_3p_24h,
            steps_quota_headroom: adaptive.quota_headroom,
            steps_soft_over_limit: adaptive.soft_over_limit,
            steps_low_quota_tightened: adaptive.low_quota_tightened,
            steps_high_deg_capped: adaptive.high_deg_capped,
            steps_high_deg_ref_steps: adaptive.high_deg_ref_steps,
            steps_capacity_envelope: adaptive.capacity_envelope,
            steps_adaptive_basis: adaptive.adaptive_basis,
            steps_throttle_belief_pct: adaptive.throttle_belief_pct,
            steps_ignored_deg_events: adaptive.ignored_deg_events,
            steps_refuted_deg_events: adaptive.refuted_deg_events,
            steps_rate_limited_hold: adaptive.rate_limited_hold,
            account_tier_norm,
            hub_pid_alive: self.account_cache.online || self.hub_pid_alive,
            account: self.account_cache.clone(),
            view_account: req_view,
            resolved_account,
            available_accounts,
            is_custom_account_view,
            history_range: hr_key.to_string(),
            history_range_label: hr_label.to_string(),
            is_historical_rating,
            rating_anchor_ts,
            range_steps,
            log_scope_label,
            log_session_start_ts: self.log_tailer.get_session_start_ts(),
            recent_503: final_r503,
            today_503: t503,
            recent_timeout: final_rto.saturating_sub(unverified_to),
            today_timeout: tto,
            heavy_media_timeout_recent: final_heavy_to,
            proxy_outage_timeout_recent: final_proxy_to,
            recent_403: final_r403,
            today_403: t403,
            recent_retry: final_rret,
            today_retry: tret,
            machine_today_503: m503,
            machine_today_timeout: mto,
            machine_today_403: m403,
            machine_today_retry: mret,
            proxy_outage_recent: final_proxy_recent,
            proxy_outage_note: final_proxy_note,
            t2_recovery_note: final_t2_note,
            last_t2_error_ts: final_last_t2,
            recent_events: final_recent_events,
            recent_events_by_cat: final_by_cat,
            model_stats,
            slot_inventory: Some(slot_inv),
            alerts: Vec::new(),
            total_matched_conversations,
            total_matched_main,
            total_matched_sub,
            active_conversations: recent_active,
            large_freshness_list,
            carryover_conversations,
            is_host_idle_offline: !self.account_cache.online
                && !self.hub_pid_alive
                && (now - latest_host_transcript_ts) >= 15.0,
            target_conversation_query: target_query.to_string(),
            target_conversation: target_conv,
        };

        snap.pressure = if snap.grade == "WAIT" && !snap.account.online {
            "offline_unknown".to_string()
        } else {
            compute_pressure(&snap)
        };
        snap.alerts = self.collect_alerts(&snap, now);
        self.db_reader.prune_idle_full_cache();
        if !self.read_only
            && self.freshness_store.is_dirty()
            && (self.freshness_last_saved_ts == 0.0 || (now - self.freshness_last_saved_ts) >= 30.0)
        {
            self.freshness_store.refresh_all();
            let _ = self
                .freshness_store
                .save_to_path(&self.paths.freshness_stats_path);
            self.freshness_last_saved_ts = now;
        }
        snap
    }

    fn collect_alerts(&mut self, snap: &MonitorSnapshot, now: f64) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        let slots_only = snap.is_custom_account_view || snap.history_range != "30m" || snap.is_historical_rating;
        if let Some(si) = &snap.slot_inventory {
            if si.cap > 0 && si.main_at_risk {
                let k = format!("slot:main_risk:{}:{}", si.total_db / 5, si.main_count);
                if self.should_emit_alert(&k, now, 300.0) {
                    out.push((
                        k,
                        format!("Antigravity {} 槽位告急（主对话风险）", si.cap),
                        si.risk_message.clone(),
                    ));
                }
            }
        }
        if slots_only || !snap.account.online {
            return out;
        }
        if matches!(snap.grade.as_str(), "T1" | "T2" | "T3") {
            let k = format!("grade:{}:{}", snap.grade, snap.resolved_account);
            if self.should_emit_alert(&k, now, 180.0) {
                out.push((k, snap.headline.clone(), snap.sub_headline.clone()));
            }
        }
        out
    }

    fn should_emit_alert(&mut self, key: &str, now: f64, cooldown: f64) -> bool {
        if let Some(&prev) = self.seen_alert_keys.get(key) {
            if now - prev < cooldown {
                return false;
            }
        }
        self.seen_alert_keys.insert(key.to_string(), now);
        if self.seen_alert_keys.len() > 128 {
            self.seen_alert_keys.retain(|_, ts| now - *ts < 3600.0);
        }
        true
    }

    fn resolve_conversation_id_prefix(&self, prefix_low: &str) -> Option<String> {
        let rd = std::fs::read_dir(&self.paths.brain_dir).ok()?;
        let mut partial: Option<String> = None;
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let low = name.to_ascii_lowercase();
            if low == prefix_low {
                return Some(name);
            }
            if partial.is_none() && low.starts_with(prefix_low) {
                partial = Some(name);
            }
        }
        partial
    }

    pub fn build_conversation_detail(
        &mut self,
        conv_id: &str,
        now_ts: Option<f64>,
        view_account: &str,
    ) -> Option<ConversationDetailReport> {
        let now = now_ts.unwrap_or_else(now_epoch_f64);
        self.refresh_title_caches(now);
        let full_id = if self.paths.brain_dir.join(conv_id).exists() {
            conv_id.to_string()
        } else {
            self.resolve_conversation_id_prefix(&conv_id.to_ascii_lowercase())?
        };
        let entry = self.transcripts.read_single(&full_id)?;
        if entry.raw_steps.is_empty() {
            return None;
        }
        let is_sub = self.is_subagent_conv(&entry);
        let switches = self.ledger.switch_timestamps();
        let rules = self.ledger.rule_change_timestamps();
        let mut steps = classify_steps_with_freshness(
            &entry.raw_steps,
            self.config.idle_rewarm_sec.max(60) as i64,
            MIN_CACHEABLE_TOKENS,
            &switches,
            &rules,
            Some(&self.model_enum_map),
            true,
            Some(&self.freshness_store),
        );
        if steps.is_empty() {
            return None;
        }
        let gens = self.db_reader.read_full_history(&full_id);
        let aligned = align_steps_with_gen_history(&steps, &gens, 16);
        reconcile_model_switches_from_gens(&mut steps, &aligned, Some(&self.model_enum_map));

        let today_start = local_midnight_ts(now);
        let mut points: Vec<DetailPoint> = Vec::with_capacity(steps.len());
        let mut today_steps = 0usize;
        let mut compact_count = 0usize;
        let mut revert_count = 0usize;
        let mut peak_ctx = 0_i64;
        let mut hit_steps = 0usize;
        let mut abn_steps = 0usize;
        let mut cold_steps = 0usize;
        let mut cacheable_hit_tok = 0_i64;
        let mut cacheable_tot_tok = 0_i64;
        let mut ttfts: Vec<f64> = Vec::new();
        let mut tps_samples: Vec<TpsStepSample> = Vec::new();

        for (i, st) in steps.iter().enumerate() {
            if st.timestamp >= today_start {
                today_steps += 1;
            }
            if st.is_compact {
                compact_count += 1;
            }
            if st.is_revert {
                revert_count += 1;
            }
            if st.total_tokens > peak_ctx {
                peak_ctx = st.total_tokens;
            }
            match st.classification.as_str() {
                "hit" => {
                    hit_steps += 1;
                    cacheable_hit_tok += st.cache_read_tokens;
                    cacheable_tot_tok += st.total_tokens;
                }
                "abnormal_miss" => {
                    abn_steps += 1;
                    cacheable_hit_tok += st.cache_read_tokens;
                    cacheable_tot_tok += st.total_tokens;
                }
                _ => cold_steps += 1,
            }
            let g = aligned.get(i).copied().flatten();
            let raw_m = if !st.model.is_empty() {
                st.model.clone()
            } else {
                g.map(|x| x.model_label.clone()).unwrap_or_default()
            };
            let m_disp = format_model_name(&raw_m, Some(&self.model_enum_map));
            let tf = g.and_then(|x| x.ttft_sec);
            let ss = g.and_then(|x| x.streaming_sec);
            let tps = g.and_then(|x| resolve_gen_clean_tps(x, &raw_m, Some(&self.model_enum_map)));
            if let Some(v) = tf {
                ttfts.push(v);
            }
            if let Some(v) = tps {
                tps_samples.push(TpsStepSample {
                    tps: Some(v),
                    streaming_sec: ss,
                    output_tokens: g.map_or(st.output_tokens, |x| x.output_tokens),
                });
            }
            points.push(DetailPoint {
                step_index: st.step_index,
                timestamp: st.timestamp,
                model: m_disp,
                model_raw: raw_m,
                total_tokens: st.total_tokens,
                input_tokens: st.input_tokens,
                cache_read_tokens: st.cache_read_tokens,
                output_tokens: st.output_tokens,
                context_delta: st.context_delta,
                hit_rate: st.hit_rate,
                classification: st.classification.clone(),
                reason: st.reason.clone(),
                is_compact: st.is_compact,
                is_revert: st.is_revert,
                is_account_switch: st.is_account_switch,
                ttft_sec: tf,
                streaming_sec: ss,
                tps,
                active_media_count: st.active_media_count,
                active_media_bytes: st.active_media_bytes,
                active_media_images: st.active_media_images,
                active_media_videos: st.active_media_videos,
                active_media_audios: st.active_media_audios,
                active_media_docs: st.active_media_docs,
            });
        }

        let last_p = points.last().unwrap();
        let max_ctx = gens
            .iter()
            .map(|g| g.max_context_tokens)
            .filter(|&m| m > 0)
            .max()
            .unwrap_or(512_000);
        ttfts.sort_by(f64::total_cmp);
        let avg_ttft_sec = if ttfts.is_empty() {
            None
        } else {
            Some(ttfts.iter().sum::<f64>() / ttfts.len() as f64)
        };
        let p95_ttft_sec = if ttfts.is_empty() {
            None
        } else {
            let idx = ((ttfts.len() as f64 * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(ttfts.len() - 1);
            Some(ttfts[idx])
        };
        let max_ttft_sec = ttfts.last().copied();
        let avg_tps =
            compute_scope_avg_tps(&tps_samples, max_plausible_tps_for_model(&last_p.model_raw)).value;

        let cacheable_cnt = hit_steps + abn_steps;
        let overall_cacheable_hit_ratio = if cacheable_cnt > 0 {
            Some((hit_steps as f64 / cacheable_cnt as f64) * 100.0)
        } else {
            None
        };
        let cacheable_token_hit_ratio = if cacheable_tot_tok > 0 {
            Some((cacheable_hit_tok as f64 / cacheable_tot_tok as f64) * 100.0)
        } else {
            None
        };

        let fresh_curve = *self.freshness_store.curve_for_model(&last_p.model_raw);
        let fresh_exp = fresh_curve.t_exp;
        let mut tail_consec_miss = 0usize;
        for pt in points.iter().rev() {
            if pt.classification == "abnormal_miss" {
                tail_consec_miss += 1;
            } else {
                break;
            }
        }
        let elapsed = (now - last_p.timestamp).max(0.0);
        let mut freshness_remaining_sec = None;
        let mut freshness_invalid_reason = String::new();
        if !is_sub && last_p.total_tokens >= self.config.large_context_threshold.max(32_000) as i64 {
            if last_p.classification == "abnormal_miss" && elapsed <= (fresh_exp as f64 + 300.0) {
                freshness_invalid_reason =
                    format_freshness_invalid_reason(tail_consec_miss.max(1), &last_p.reason);
            } else if elapsed <= (fresh_exp as f64 + 300.0) {
                freshness_remaining_sec = Some(fresh_curve.remaining_sec(elapsed));
            }
        }

        let title = self.resolve_title_for(&full_id, !is_sub);
        let scope_label = if view_account.trim().is_empty() {
            "全部记录".to_string()
        } else {
            view_account.trim().to_string()
        };

        Some(ConversationDetailReport {
            conversation_id: full_id.clone(),
            short_id: full_id.chars().take(6).collect(),
            title,
            is_subagent: is_sub,
            model: last_p.model.clone(),
            scope_label,
            max_context_tokens: max_ctx,
            total_steps: points.len(),
            today_steps,
            compact_count,
            revert_count,
            latest_context_tokens: last_p.total_tokens,
            latest_context_delta: last_p.context_delta,
            peak_context_tokens: peak_ctx,
            cache_hit_steps: hit_steps,
            abnormal_miss_steps: abn_steps,
            expected_cold_steps: cold_steps,
            overall_cacheable_hit_ratio,
            cacheable_token_hit_ratio,
            avg_ttft_sec,
            p95_ttft_sec,
            max_ttft_sec,
            avg_tps,
            freshness_remaining_sec,
            freshness_invalid_reason,
            points,
            account_switch_timestamps: switches,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freshness_zone_uses_fixed_90s_rescue_window_not_model_fresh_win() {
        let mut summary = ConversationSummary {
            freshness_remaining_sec: Some(-91),
            freshness_window_sec: 240,
            freshness_invalid_reason: String::new(),
            ..Default::default()
        };
        let steps = vec![StepRecord {
            step_index: 1,
            timestamp: 1_700_000_000.0,
            classification: "hit".to_string(),
            reason: "cached".to_string(),
            ..Default::default()
        }];
        recompute_conv_eval_stats(&mut summary, &steps, 0.0);
        assert_eq!(summary.freshness_zone, "expired");

        summary.freshness_remaining_sec = Some(-89);
        recompute_conv_eval_stats(&mut summary, &steps, 0.0);
        assert_eq!(summary.freshness_zone, "rescue");
    }

    #[test]
    fn steady_state_second_readonly_poll_has_zero_shm_touch() {
        let td = std::env::temp_dir().join(format!("agy_steady_shm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        let brain_dir = td.join("brain");
        let conv_dir = td.join("conversations");
        let ann_dir = td.join("annotations");
        let logs_dir = td.join("logs");
        let cid = "11111111-2222-3333-4444-555555555555";
        let tr_dir = brain_dir.join(cid).join(".system_generated").join("logs");
        std::fs::create_dir_all(&tr_dir).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();
        std::fs::create_dir_all(&ann_dir).unwrap();
        std::fs::create_dir_all(&logs_dir).unwrap();

        let now = now_epoch_f64();
        let iso = crate::formatting::epoch_to_iso_utc(now - 20.0);
        std::fs::write(
            tr_dir.join("transcript.jsonl"),
            format!(
                "{{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":1,\"created_at\":\"{iso}\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"{iso}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":50000,\"cache_read_tokens\":0,\"output_tokens\":300}}\n"
            ),
        )
        .unwrap();

        // Create a real WAL SQLite conversation DB so SQLite creates .db-wal and .db-shm
        let db_path = conv_dir.join(format!("{cid}.db"));
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB); INSERT INTO gen_metadata VALUES (1, X'0A020801');",
            )
            .unwrap();
        }
        // Keep a passive WAL reader open so .db-shm exists on disk cleanly
        let _wal_holder = crate::sqlite_reader::open_sqlite_readonly(&db_path, 300).unwrap();
        let shm_path = conv_dir.join(format!("{cid}.db-shm"));

        let paths = AntigravityPaths {
            app_root: td.clone(),
            brain_dir,
            conversations_dir: conv_dir,
            annotations_dir: ann_dir,
            summaries_db_path: td.join("conversation_summaries.db"),
            vscdb_path: td.join("state.vscdb"),
            daemon_dir: td.join("daemon"),
            ls_log_path: logs_dir.join("ls.log"),
            cockpit_logs_dir: td.join("cockpit_logs"),
            cockpit_quota_db: td.join("cockpit.sqlite"),
            global_rules_path: td.join("GEMINI.md"),
            diag_log_path: logs_dir.join("diag.log"),
            ledger_path: td.join("account_ledger.json"),
            freshness_stats_path: td.join("fresh_stats_v1.json"),
            slot_journal_path: logs_dir.join("slot_cleanup_journal.jsonl"),
        };
        let mut engine = AntigravityMonitorEngine::with_paths(paths, MonitorConfig::default(), true);
        let _s1 = engine.poll(Some(now), false, "", "", "30m");

        // Record exact mtime_ns of .db, .db-wal, .db-shm AFTER cold warmup
        let db_mt_before = std::fs::metadata(&db_path).unwrap().modified().unwrap();
        let shm_mt_before = std::fs::metadata(&shm_path).ok().and_then(|m| m.modified().ok());
        std::thread::sleep(std::time::Duration::from_millis(30));

        // Second poll hits steady-state LRU -> 0 SQLite open -> 0 .db-shm touch!
        let _s2 = engine.poll(Some(now + 1.0), false, "", "", "30m");
        let db_mt_after = std::fs::metadata(&db_path).unwrap().modified().unwrap();
        let shm_mt_after = std::fs::metadata(&shm_path).ok().and_then(|m| m.modified().ok());
        assert_eq!(db_mt_before, db_mt_after);
        assert_eq!(shm_mt_before, shm_mt_after);

        drop(_wal_holder);
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn v812_effective_hist_cutoff_uses_watermark_and_falls_back_when_empty_or_stale() {
        let td = std::env::temp_dir().join(format!("agy_hist_cut_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        let make_paths = |lp: PathBuf| AntigravityPaths {
            app_root: td.clone(),
            brain_dir: td.join("brain"),
            conversations_dir: td.join("conversations"),
            annotations_dir: td.join("annotations"),
            summaries_db_path: td.join("conversation_summaries.db"),
            vscdb_path: td.join("state.vscdb"),
            daemon_dir: td.join("daemon"),
            ls_log_path: td.join("ls.log"),
            cockpit_logs_dir: td.join("cockpit_logs"),
            cockpit_quota_db: td.join("cockpit.sqlite"),
            global_rules_path: td.join("GEMINI.md"),
            diag_log_path: td.join("diag.log"),
            ledger_path: lp,
            freshness_stats_path: td.join("fresh_stats_v1.json"),
            slot_journal_path: td.join("slot_cleanup_journal.jsonl"),
        };

        let now = 1_760_000_000.0_f64;
        let today_start = local_midnight_ts(now);
        let full_15d = today_start.min(now - 86_400.0) - 15.0 * 86_400.0;
        let settled_end_h = ((now - 86_400.0) / 3600.0).floor() as i64;

        // 1. Empty ledger -> full 15-day scan
        let empty_eng = AntigravityMonitorEngine::with_paths(
            make_paths(td.join("empty_ledger.json")),
            MonitorConfig::default(),
            true,
        );
        assert!((empty_eng.effective_hist_cutoff("ge***y", now, today_start) - full_15d).abs() < 1.0);

        // 2. Ledger with explicit hist_backfill_until_h -> narrow to (wf - 26h)
        let wf_path = td.join("wf_ledger.json");
        std::fs::write(
            &wf_path,
            format!("{{\"version\":1,\"events\":[],\"hist_backfill_until_h\":{}}}", settled_end_h),
        )
        .unwrap();
        let wf_eng = AntigravityMonitorEngine::with_paths(make_paths(wf_path), MonitorConfig::default(), true);
        let expected_wf = ((settled_end_h - 26) as f64) * 3600.0;
        assert!((wf_eng.effective_hist_cutoff("ge***y", now, today_start) - expected_wf).abs() < 1.0);

        // 3. Stale watermark (>14d old) -> automatically falls back to full 15-day scan
        let stale_path = td.join("stale_ledger.json");
        std::fs::write(
            &stale_path,
            format!(
                "{{\"version\":1,\"events\":[],\"hist_backfill_until_h\":{}}}",
                settled_end_h - 15 * 24
            ),
        )
        .unwrap();
        let stale_eng = AntigravityMonitorEngine::with_paths(make_paths(stale_path), MonitorConfig::default(), true);
        assert!((stale_eng.effective_hist_cutoff("ge***y", now, today_start) - full_15d).abs() < 1.0);

        // 4. Mature legacy pre-v8.1.2 ledger (no watermark, >=48 buckets spanning >=72h) in read_only -> fast path
        let legacy_path = td.join("legacy_ledger.json");
        let mut hmap = serde_json::Map::new();
        for offset in 0..80_i64 {
            let hk = settled_end_h - offset * 2;
            hmap.insert(hk.to_string(), serde_json::Value::from(50));
        }
        let mut hb = serde_json::Map::new();
        hb.insert("ge***y".to_string(), serde_json::Value::Object(hmap));
        let mut root = serde_json::Map::new();
        root.insert("version".to_string(), serde_json::Value::from(1));
        root.insert("events".to_string(), serde_json::Value::Array(vec![]));
        root.insert("hourly_step_buckets".to_string(), serde_json::Value::Object(hb));
        std::fs::write(&legacy_path, serde_json::to_string(&serde_json::Value::Object(root)).unwrap()).unwrap();
        let legacy_ro = AntigravityMonitorEngine::with_paths(make_paths(legacy_path.clone()), MonitorConfig::default(), true);
        assert!((legacy_ro.effective_hist_cutoff("ge***y", now, today_start) - expected_wf).abs() < 1.0);
        // Non-readonly legacy ledger runs one-time full 15d migration backfill
        let legacy_rw = AntigravityMonitorEngine::with_paths(make_paths(legacy_path), MonitorConfig::default(), false);
        assert!((legacy_rw.effective_hist_cutoff("ge***y", now, today_start) - full_15d).abs() < 1.0);

        let _ = std::fs::remove_dir_all(&td);
    }
}
