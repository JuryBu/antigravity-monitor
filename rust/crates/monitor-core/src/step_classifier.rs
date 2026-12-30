//! Step cache classification, SQLite generation alignment, model-switch reconciliation,
//! pressure / CLI exit-code mapping, and large-context freshness sorting.
//! 1:1 port of `core/monitor/step_classifier.py`.

use crate::constants::FRESHNESS_RESCUE_WINDOW_SEC;
use crate::formatting::{
    normalize_model_compare_key, resolve_model_freshness_window_sec, resolve_model_label,
};
use crate::freshness_stats::{
    fresh_family_index, observation_gap_sec, FreshnessStatsStore, EPS_FLOOR, FREQ_MAX_IDLE,
    FREQ_SURVIVAL, IDLE_ATTRIB, STREAK_HIGH_SURVIVAL,
};
use crate::models::{
    ConversationSummary, GenMetrics, MonitorSnapshot, RawStepSlot, StepRecord,
};
use std::collections::HashMap;

/// Classify consecutive PLANNER_RESPONSE steps into:
/// - 9 `expected_cold` reasons (`first_turn`, `account_switch`, `revert_reset`, `compact_reset`,
///   `idle_rewarm`, `model_switch`, `small_ctx`, `first_cacheable`, `rule_change`),
/// - 2 `abnormal_miss` reasons (`abnormal_zero`, `partial_miss`),
/// - 2 `hit` reasons (`cached_diluted`, `cached`),
/// with delayed out-of-order protection, implicit revert detection, same-step error retry exclusion,
/// and monotonic rule-change watermark enforcement.
pub fn classify_steps(
    raw_steps: &[RawStepSlot],
    idle_rewarm_sec: i64,
    min_cacheable_tokens: i64,
    account_switches: &[f64],
    rule_change_timestamps: &[f64],
    enum_map: Option<&HashMap<String, String>>,
    use_model_adaptive_idle: bool,
) -> Vec<StepRecord> {
    classify_steps_with_freshness(
        raw_steps,
        idle_rewarm_sec,
        min_cacheable_tokens,
        account_switches,
        rule_change_timestamps,
        enum_map,
        use_model_adaptive_idle,
        None,
    )
}

/// Same as [`classify_steps`], optionally driven by dynamic per-family survival curves and
/// three-gate joint likelihood `idle_rewarm` attribution (`A` gap gate, `B` streak likelihood &
/// high-survival pair gate, `C` recent-10 high-survival frequency gate).
#[allow(clippy::too_many_arguments)]
pub fn classify_steps_with_freshness(
    raw_steps: &[RawStepSlot],
    idle_rewarm_sec: i64,
    min_cacheable_tokens: i64,
    account_switches: &[f64],
    rule_change_timestamps: &[f64],
    enum_map: Option<&HashMap<String, String>>,
    use_model_adaptive_idle: bool,
    freshness_store: Option<&FreshnessStatsStore>,
) -> Vec<StepRecord> {
    let mut classified: Vec<StepRecord> = Vec::with_capacity(raw_steps.len());
    let mut prev_ts: Option<f64> = None;
    let mut prev_out: i64 = 0;
    let mut prev_model: Option<String> = None;
    let mut prev_model_key = String::new();
    let mut prev_total: Option<i64> = None;
    let mut prev_step_idx: Option<i64> = None;
    let mut prev_cls: &'static str = "";
    let mut prev_reason: &'static str = "";
    let mut has_prior_cache = false;
    let mut has_prior_compact = false;
    let mut first_non_ooo_ts: Option<f64> = None;
    let mut consumed_rule_watermark: f64 = 0.0;
    let mut consumed_switch_watermark: f64 = 0.0;
    let mut non_ooo_hit_ts: Vec<f64> = Vec::new();
    // Dynamic idle_rewarm streak tracking: (classified_idx, gap_sec, was_idle_rewarm, prev_total_before_step)
    let mut miss_streak: Vec<(usize, f64, bool, i64)> = Vec::new();
    let mut streak_prod: f64 = 1.0;
    let mut streak_all_high: bool = true;
    let mut streak_fam: Option<usize> = None;
    // Indices in `classified` labelled `idle_rewarm` with survival >= FREQ_SURVIVAL (0.80), with their prev_total
    let mut high_surv_idles: Vec<(usize, i64)> = Vec::new();

    let mut switches: Vec<f64> = account_switches
        .iter()
        .copied()
        .filter(|t| t.is_finite())
        .collect();
    switches.sort_by(f64::total_cmp);

    let mut rule_ts: Vec<f64> = rule_change_timestamps
        .iter()
        .copied()
        .filter(|t| t.is_finite() && *t > 0.0)
        .collect();
    rule_ts.sort_by(f64::total_cmp);

    for (idx, item) in raw_steps.iter().enumerate() {
        let inp = item.input_tokens.max(0);
        let cr = item.cache_read_tokens.max(0);
        let out = item.output_tokens.max(0);
        let ts = if item.timestamp.is_finite() {
            item.timestamp
        } else {
            0.0
        };
        let model = item.model.trim();
        let raw_si = item.step_index;
        let mut after_revert = item.after_revert;
        let after_checkpoint = item.after_checkpoint;
        let media_cnt = item.active_media_count;
        let media_bytes = item.active_media_bytes;
        let media_img = item.active_media_images;
        let media_vid = item.active_media_videos;
        let media_aud = item.active_media_audios;
        let media_doc = item.active_media_docs;
        let is_error_retry = item.is_error_retry;

        let total = inp.saturating_add(cr);
        if total <= 0 {
            continue;
        }
        let step_idx = raw_si.unwrap_or(idx as i64);
        let hit_rate = (cr as f64 / total as f64) * 100.0;
        let cur_model_key = if !model.is_empty() {
            normalize_model_compare_key(model, enum_map)
        } else {
            String::new()
        };

        // Identify delayed out-of-order steps BEFORE classification so they never trigger rule_change or pollute state
        let is_delayed_ooo = prev_ts.is_some_and(|p| ts > 0.0 && p > 0.0 && ts < p - 5.0);

        let mut crossed_switch = false;
        let mut matched_switch_ts: f64 = 0.0;
        if let Some(p) = prev_ts {
            if ts > p && !switches.is_empty() {
                for &sw_ts in &switches {
                    if sw_ts > consumed_switch_watermark && p < sw_ts && sw_ts <= ts + 2.0 {
                        crossed_switch = true;
                        if sw_ts > matched_switch_ts {
                            matched_switch_ts = sw_ts;
                        }
                    }
                }
            }
        }

        let mut latest_t_rule: Option<f64> = None;
        if !rule_ts.is_empty() && ts > 0.0 {
            let r_idx = rule_ts.partition_point(|&t| t <= ts + 2.0);
            if r_idx > 0 {
                latest_t_rule = Some(rule_ts[r_idx - 1]);
            }
        }

        let is_ckpt_shrink = !after_revert
            && after_checkpoint
            && prev_total
                .is_some_and(|pt| pt >= min_cacheable_tokens && (total as f64) < (pt as f64) * 0.85);

        if !after_revert
            && !is_ckpt_shrink
            && raw_si.is_some()
            && prev_step_idx.is_some_and(|psi| step_idx <= psi)
            && prev_ts.map_or(true, |p| ts <= 0.0 || p <= 0.0 || ts >= p - 5.0)
        {
            // Stream-error auto-retry on the exact same step_index (explicit ERROR_MESSAGE retry or tight <=2% cr>0 match)
            let is_same_step_retry = is_error_retry
                || (prev_step_idx == Some(step_idx)
                    && cr > 0
                    && prev_total.is_some_and(|pt| {
                        pt > 0
                            && (total - pt).abs() <= 2048_i64.max(((pt as f64) * 0.02) as i64)
                    }));
            if !is_same_step_retry {
                after_revert = true;
            }
        }

        let is_real_compact = !after_revert
            && prev_total.is_some_and(|pt| {
                pt >= min_cacheable_tokens
                    && ((after_checkpoint && (total as f64) < (pt as f64) * 0.85)
                        || (total as f64) < (pt as f64) * 0.75)
            });

        let is_partial_drop = cr > 0
            && prev_total.is_some_and(|pt| {
                pt >= min_cacheable_tokens
                    && (pt - cr) >= 8192
                    && (((cr as f64) < (pt as f64) * 0.50 && hit_rate < 50.0)
                        || ((cr as f64) < (pt as f64) * 0.75
                            && hit_rate < 75.0
                            && (pt - cr) >= 16384))
            });

        let is_expected_cold_candidate = (cr == 0) || is_partial_drop;

        let idle_model = prev_model
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(model);
        let eff_idle_sec = if use_model_adaptive_idle {
            resolve_model_freshness_window_sec(idle_model, idle_rewarm_sec)
        } else {
            idle_rewarm_sec
        };

        let cur_gap_sec = prev_ts.and_then(|p| observation_gap_sec(ts, p, None, prev_out));
        let mut is_idle_rewarm =
            prev_ts.is_some_and(|p| ts > 0.0 && p > 0.0 && (ts - p) >= (eff_idle_sec as f64));
        let mut dynamic_flip_streak = false;
        let mut dynamic_flip_freq = false;
        let mut dynamic_high_surv_cur = false;
        let dynamic_fam = freshness_store.map(|_| fresh_family_index(idle_model));
        let dynamic_curve = freshness_store.map(|st| st.curve_for_model(idle_model));
        let mut cur_s_val: f64 = 0.0;
        if let Some(curve) = dynamic_curve {
            if let Some(g) = cur_gap_sec {
                if !is_delayed_ooo && is_expected_cold_candidate {
                    let cur_idx = classified.len();
                    let min_r10_idx = cur_idx.saturating_sub(9);
                    high_surv_idles.retain(|&(idx_i, _)| idx_i >= min_r10_idx);
                    let prior_high_r10 = high_surv_idles
                        .iter()
                        .filter(|&&(idx_i, _)| {
                            classified
                                .get(idx_i)
                                .is_some_and(|r| r.reason == "idle_rewarm")
                        })
                        .count();
                    // Recompute cached streak product only if curve family changed mid-streak; otherwise O(1)
                    if streak_fam != dynamic_fam {
                        streak_prod = 1.0;
                        streak_all_high = true;
                        for &(_, sg, _, _) in &miss_streak {
                            let ps = curve.hit_prob_at(sg);
                            streak_prod *= (1.0 - ps).clamp(1e-9, 1.0);
                            if ps < STREAK_HIGH_SURVIVAL {
                                streak_all_high = false;
                            }
                        }
                        streak_fam = dynamic_fam;
                    }
                    let s_cur = curve.hit_prob_at(g);
                    cur_s_val = s_cur;
                    let eps = curve.eps.clamp(EPS_FLOOR, 0.5);
                    let cand_prod = streak_prod * (1.0 - s_cur).clamp(1e-9, 1.0);
                    let cand_all_high = streak_all_high && s_cur >= STREAK_HIGH_SURVIVAL;
                    let cand_len = miss_streak.len() + 1;
                    let p_abn = eps / (eps + (1.0 - eps) * cand_prod);
                    let p_nat_cur = (1.0 - s_cur) / ((1.0 - s_cur) + eps * s_cur).max(1e-12);

                    let gate: &'static str = if g < curve.g_idle as f64 || p_nat_cur < IDLE_ATTRIB {
                        "A"
                    } else if p_abn >= 0.5 {
                        "B1"
                    } else if cand_len >= 2 && cand_all_high {
                        "B2"
                    } else if prior_high_r10 + usize::from(s_cur >= FREQ_SURVIVAL) >= FREQ_MAX_IDLE {
                        "C"
                    } else {
                        ""
                    };
                    is_idle_rewarm = gate.is_empty();
                    if is_idle_rewarm {
                        dynamic_high_surv_cur = s_cur >= FREQ_SURVIVAL;
                    } else if gate == "B1" || gate == "B2" {
                        dynamic_flip_streak = true;
                    } else if gate == "C" {
                        dynamic_flip_freq = true;
                    } else if gate == "A" && !miss_streak.is_empty() {
                        if p_abn >= 0.5 || (cand_len >= 2 && cand_all_high) {
                            dynamic_flip_streak = true;
                        }
                    }
                } else {
                    is_idle_rewarm = cur_gap_sec.is_some_and(|g| g >= curve.g_idle as f64);
                }
            } else {
                is_idle_rewarm = false;
            }
        }

        let is_model_switch =
            !prev_model_key.is_empty() && !cur_model_key.is_empty() && cur_model_key != prev_model_key;

        let is_rule_change_eligible = if !is_delayed_ooo {
            if let Some(ltr) = latest_t_rule {
                let hits_after_rule =
                    non_ooo_hit_ts.len() - non_ooo_hit_ts.partition_point(|&t| t < ltr);
                ltr > consumed_rule_watermark
                    && ts <= ltr + 600.0
                    && first_non_ooo_ts.is_some_and(|f| f < ltr)
                    && prev_cls != "abnormal_miss"
                    && prev_reason != "rule_change"
                    && prev_ts.is_some_and(|p| p <= ltr + 90.0)
                    && hits_after_rule <= 1
            } else {
                false
            }
        } else {
            false
        };

        let (cls, reason): (&'static str, &'static str) = if prev_ts.is_none() {
            if cr > 0 {
                ("hit", "cached")
            } else {
                ("expected_cold", "first_turn")
            }
        } else if crossed_switch && is_expected_cold_candidate {
            ("expected_cold", "account_switch")
        } else if after_revert && is_expected_cold_candidate {
            ("expected_cold", "revert_reset")
        } else if is_real_compact {
            if cr == 0 || hit_rate < 75.0 {
                ("expected_cold", "compact_reset")
            } else {
                ("hit", "cached")
            }
        } else if is_expected_cold_candidate && is_model_switch {
            ("expected_cold", "model_switch")
        } else if cr == 0 && total < min_cacheable_tokens {
            ("expected_cold", "small_ctx")
        } else if cr == 0
            && prev_total.is_some_and(|pt| pt < min_cacheable_tokens)
            && !has_prior_cache
            && !has_prior_compact
        {
            // First turn crossing >=32K implicit cache threshold (only before any prior cache or compaction)
            ("expected_cold", "first_cacheable")
        } else if is_expected_cold_candidate && is_idle_rewarm {
            ("expected_cold", "idle_rewarm")
        } else if is_expected_cold_candidate && is_rule_change_eligible {
            // Global GEMINI.md rule edit invalidates prompt prefix once per conversation; monotonic watermark blocks multi-step whitewashing
            ("expected_cold", "rule_change")
        } else if cr == 0 {
            ("abnormal_miss", "abnormal_zero")
        } else if is_partial_drop {
            ("abnormal_miss", "partial_miss")
        } else if prev_total
            .is_some_and(|pt| pt > 0 && (cr as f64) >= (pt as f64) * 0.85 && hit_rate < 70.0)
        {
            ("hit", "cached_diluted")
        } else {
            ("hit", "cached")
        };

        let ctx_delta = prev_total.map_or(0, |pt| total - pt);
        let step_wasted = if cls == "abnormal_miss" {
            prev_total.map_or(0, |pt| (pt.min(total) - cr).max(0))
        } else {
            0
        };

        let cur_classified_idx = classified.len();
        classified.push(StepRecord {
            step_index: step_idx,
            timestamp: ts,
            model: model.to_string(),
            input_tokens: inp,
            cache_read_tokens: cr,
            output_tokens: out,
            total_tokens: total,
            hit_rate,
            classification: cls.to_string(),
            reason: reason.to_string(),
            context_delta: ctx_delta,
            is_revert: after_revert,
            is_compact: is_real_compact,
            is_account_switch: crossed_switch,
            active_media_count: media_cnt,
            active_media_bytes: media_bytes,
            active_media_images: media_img,
            active_media_videos: media_vid,
            active_media_audios: media_aud,
            active_media_docs: media_doc,
            wasted_cold_tokens: step_wasted,
        });

        // Dynamic freshness three-gate backfill: update miss streak and flip earlier `idle_rewarm`
        // steps back to `abnormal_miss` when Gate B1/B2 (streak likelihood) or Gate C (frequency) fires.
        if dynamic_curve.is_some() && !is_delayed_ooo {
            let flip_to_abn = |rec: &mut StepRecord, pt_before: i64| {
                if rec.reason != "idle_rewarm" {
                    return;
                }
                rec.classification = "abnormal_miss".to_string();
                rec.reason = if rec.cache_read_tokens == 0 {
                    "abnormal_zero".to_string()
                } else {
                    "partial_miss".to_string()
                };
                rec.wasted_cold_tokens = (pt_before.min(rec.total_tokens) - rec.cache_read_tokens).max(0);
            };
            if reason == "idle_rewarm" {
                let g = cur_gap_sec.unwrap_or(0.0);
                let pt_b = prev_total.unwrap_or(0);
                miss_streak.push((cur_classified_idx, g, true, pt_b));
                streak_prod *= (1.0 - cur_s_val).clamp(1e-9, 1.0);
                if cur_s_val < STREAK_HIGH_SURVIVAL {
                    streak_all_high = false;
                }
                if dynamic_high_surv_cur {
                    high_surv_idles.push((cur_classified_idx, pt_b));
                }
            } else if cls == "abnormal_miss" {
                let g = cur_gap_sec.unwrap_or(0.0);
                let pt_b = prev_total.unwrap_or(0);
                if dynamic_flip_streak {
                    for &(idx_m, _, was_idle, pt_m) in &miss_streak {
                        if was_idle {
                            if let Some(rec) = classified.get_mut(idx_m) {
                                flip_to_abn(rec, pt_m);
                            }
                        }
                    }
                    for item in &mut miss_streak {
                        item.2 = false;
                    }
                }
                if dynamic_flip_freq {
                    let min_r10_idx = cur_classified_idx.saturating_sub(9);
                    for &(idx_h, pt_h) in &high_surv_idles {
                        if idx_h >= min_r10_idx {
                            if let Some(rec) = classified.get_mut(idx_h) {
                                flip_to_abn(rec, pt_h);
                            }
                        }
                    }
                    high_surv_idles.retain(|&(idx_h, _)| idx_h < min_r10_idx);
                }
                miss_streak.push((cur_classified_idx, g, false, pt_b));
                streak_prod *= (1.0 - cur_s_val).clamp(1e-9, 1.0);
                if cur_s_val < STREAK_HIGH_SURVIVAL {
                    streak_all_high = false;
                }
            } else {
                // Any `hit` or non-idle reset boundary breaks the consecutive miss streak
                miss_streak.clear();
                streak_prod = 1.0;
                streak_all_high = true;
                streak_fam = None;
            }
        }

        // Do not let an out-of-order delayed historical step clobber the forward cursor or rule watermark
        if !is_delayed_ooo {
            if reason == "account_switch" && matched_switch_ts > consumed_switch_watermark {
                consumed_switch_watermark = matched_switch_ts;
            }
            if let Some(ltr) = latest_t_rule {
                if ltr > consumed_rule_watermark
                    && (cls == "expected_cold"
                        || (cls == "abnormal_miss"
                            && (prev_cls == "abnormal_miss" || prev_reason == "rule_change")))
                {
                    consumed_rule_watermark = ltr;
                }
            }
            if cls == "hit" && ts > 0.0 {
                let pos = non_ooo_hit_ts.partition_point(|&t| t <= ts);
                non_ooo_hit_ts.insert(pos, ts);
            }
            if cr > 0 {
                has_prior_cache = true;
            }
            if is_real_compact || reason == "compact_reset" {
                has_prior_compact = true;
            }
            if first_non_ooo_ts.is_none() && ts > 0.0 {
                first_non_ooo_ts = Some(ts);
            }
            prev_ts = match prev_ts {
                None => Some(ts),
                Some(_) if ts <= 0.0 => Some(ts),
                Some(p) => Some(p.max(ts)),
            };
            if !cur_model_key.is_empty() {
                prev_model = Some(model.to_string());
                prev_model_key = cur_model_key;
            }
            prev_total = Some(total);
            prev_out = out;
            prev_step_idx = Some(step_idx);
            prev_cls = cls;
            prev_reason = reason;
        }
    }

    classified
}

/// Align transcript `StepRecord`s with SQLite `GenMetrics` rows using reverse two-pass matching,
/// resilient to Undo/revert branch drops and account slices.
pub fn align_steps_with_gen_history<'a>(
    steps: &[StepRecord],
    gens: &'a [GenMetrics],
    max_gap_scan: usize,
) -> Vec<Option<&'a GenMetrics>> {
    if steps.is_empty() {
        return Vec::new();
    }
    if gens.is_empty() {
        return vec![None; steps.len()];
    }

    let mut aligned: Vec<Option<&'a GenMetrics>> = vec![None; steps.len()];
    let mut gi: isize = (gens.len() as isize) - 1;
    let gap_lim: isize = (max_gap_scan.max(16)) as isize;

    for si in (0..steps.len()).rev() {
        if gi < 0 {
            break;
        }
        let st = &steps[si];
        // Tight 0.2% tolerance prevents adjacent 200K vs 202K steps from colliding after Undo branch drops
        let tol_in = 16_i64.max(((st.total_tokens as f64) * 0.002) as i64);
        let tol_cr =
            16_i64.max(((st.cache_read_tokens.max(st.total_tokens) as f64) * 0.005) as i64);
        let mut matched_idx: isize = -1;
        let scan_lo = (-1_isize).max(gi - gap_lim);

        // Pass 1: exact/tight match on total_in + cached_in + output_tokens
        let mut cand = gi;
        while cand > scan_lo {
            let g = &gens[cand as usize];
            let out_ok = (st.output_tokens <= 0 || g.output_tokens <= 0)
                || (g.output_tokens - st.output_tokens).abs()
                    <= 16_i64.max(((st.output_tokens as f64) * 0.08) as i64);
            if (g.total_in - st.total_tokens).abs() <= tol_in
                && (g.cached_in - st.cache_read_tokens).abs() <= tol_cr
                && out_ok
            {
                matched_idx = cand;
                break;
            }
            cand -= 1;
        }

        // Pass 2: fallback for slight SQLite/transcript cached_in accounting drift (still tight on total_in & output_tokens)
        if matched_idx < 0 {
            let pass2_lo = (-1_isize).max(gi - gap_lim.min(6));
            let mut cand2 = gi;
            while cand2 > pass2_lo {
                let g = &gens[cand2 as usize];
                let out_ok = (st.output_tokens <= 0 || g.output_tokens <= 0)
                    || (g.output_tokens - st.output_tokens).abs()
                        <= 16_i64.max(((st.output_tokens as f64) * 0.05) as i64);
                if (g.total_in - st.total_tokens).abs() <= tol_in
                    && out_ok
                    && (g.cached_in - st.cache_read_tokens).abs()
                        <= 256_i64.max(((st.total_tokens as f64) * 0.05) as i64)
                {
                    matched_idx = cand2;
                    break;
                }
                cand2 -= 1;
            }
        }

        if matched_idx >= 0 {
            aligned[si] = Some(&gens[matched_idx as usize]);
            gi = matched_idx - 1;
        }
    }

    aligned
}

/// Reconcile cross-empty-model `model_switch` boundaries strictly using authentic SQLite
/// `GenMetrics.model_label` (never display fallbacks), converting `abnormal_miss` ->
/// `expected_cold`/`model_switch` and zeroing `wasted_cold_tokens`.
pub fn reconcile_model_switches_from_gens(
    steps: &mut [StepRecord],
    aligned: &[Option<&GenMetrics>],
    enum_map: Option<&HashMap<String, String>>,
) {
    if steps.is_empty() || aligned.is_empty() {
        return;
    }
    // Tail-align: supports fast-path where `aligned` only covers the trailing <=10 steps
    let s_off: isize = (steps.len() as isize) - (aligned.len() as isize);
    let mut last_real_key = String::new();
    let mut prev_ts: Option<f64> = None;

    for (idx, st) in steps.iter_mut().enumerate() {
        let is_delayed_ooo =
            prev_ts.is_some_and(|p| st.timestamp > 0.0 && p > 0.0 && st.timestamp < p - 5.0);

        let mut real_m = st.model.clone();
        if real_m.is_empty() {
            let gi = (idx as isize) - s_off;
            if gi >= 0 && (gi as usize) < aligned.len() {
                if let Some(g) = aligned[gi as usize] {
                    if !g.model_label.is_empty() {
                        real_m = resolve_model_label(&g.model_label, enum_map);
                    }
                }
            }
        }
        let cur_real_key = if !real_m.is_empty() {
            normalize_model_compare_key(&real_m, enum_map)
        } else {
            String::new()
        };

        if !is_delayed_ooo
            && st.classification == "abnormal_miss"
            && (st.reason == "abnormal_zero" || st.reason == "partial_miss")
            && !cur_real_key.is_empty()
            && !last_real_key.is_empty()
            && cur_real_key != last_real_key
        {
            st.model = real_m;
            st.classification = "expected_cold".to_string();
            st.reason = "model_switch".to_string();
            st.wasted_cold_tokens = 0;
        }

        if !is_delayed_ooo {
            if !cur_real_key.is_empty() {
                last_real_key = cur_real_key;
            }
            if st.timestamp > 0.0 {
                prev_ts = Some(prev_ts.map_or(st.timestamp, |p| p.max(st.timestamp)));
            }
        }
    }
}

/// Map monitor snapshot state into the 5-tier pressure code for CLI & RULES automation.
pub fn compute_pressure(snap: &MonitorSnapshot) -> String {
    if snap.grade == "IDLE" {
        return "offline_unknown".to_string();
    }
    if matches!(snap.grade.as_str(), "T1" | "T2" | "T3") {
        return "degraded".to_string();
    }
    let eff_steps = snap.rolling_24h_steps.unwrap_or(snap.today_steps);
    if eff_steps >= snap.daily_steps_alert {
        return "red".to_string();
    }
    if snap.grade == "WARN" || eff_steps >= snap.daily_steps_warn {
        return "warn".to_string();
    }
    "normal".to_string()
}

/// Semantic CLI exit code: `0`=normal healthy, `1`=warn/red/degraded throttle needed, `2`=offline/unknown.
pub fn compute_cli_exit_code(snap: &MonitorSnapshot) -> i32 {
    match snap.pressure.as_str() {
        "offline_unknown" => 2,
        "warn" | "red" | "degraded" => 1,
        "normal" => 0,
        _ => 2,
    }
}

/// Deterministic sort key prioritizing invalid/rescue/warn large-context conversations first.
/// Exact integer-equivalent of Python `_freshness_sort_key` (`size_bonus * 0.8` is exact: 28 / 12 / 0).
pub fn freshness_sort_key(c: &ConversationSummary) -> (u8, i64, i64, i64) {
    let neg_ts_ms = -(c.latest_timestamp * 1000.0).round() as i64;
    if !c.freshness_invalid_reason.is_empty() {
        return (0, -(c.consec_miss as i64), -c.context_tokens, neg_ts_ms);
    }
    if c.freshness_zone == "expired" {
        return (3, 0, -c.context_tokens, neg_ts_ms);
    }
    let Some(rem) = c.freshness_remaining_sec else {
        return (3, 0, -c.context_tokens, neg_ts_ms);
    };
    let rescue_w = if c.freshness_expire_sec > 0 {
        c.freshness_rescue_sec.max(0)
    } else if c.freshness_rescue_sec > 0 {
        c.freshness_rescue_sec
    } else {
        FRESHNESS_RESCUE_WINDOW_SEC
    };
    if rem <= -rescue_w {
        return (3, 0, -c.context_tokens, neg_ts_ms);
    }
    let (size_bonus, size_bonus_safe) = if c.context_tokens >= 300_000 {
        (35_i64, 28_i64)
    } else if c.context_tokens >= 200_000 {
        (15_i64, 12_i64)
    } else {
        (0_i64, 0_i64)
    };
    if rem <= 60 {
        // rescue (-90..0) and warn (1..60) share the high-priority rescue bucket
        return (1, rem - size_bonus, -c.context_tokens, neg_ts_ms);
    }
    (2, rem - size_bonus_safe, -c.context_tokens, neg_ts_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(
        si: i64,
        ts: f64,
        model: &str,
        inp: i64,
        cr: i64,
        out: i64,
    ) -> RawStepSlot {
        RawStepSlot {
            step_index: Some(si),
            timestamp: ts,
            model: model.to_string(),
            input_tokens: inp,
            cache_read_tokens: cr,
            output_tokens: out,
            ..Default::default()
        }
    }

    #[test]
    fn classifies_all_nine_expected_cold_two_abnormal_and_two_hit_reasons() {
        // 1) first_turn, small_ctx, first_cacheable, cached, cached_diluted, abnormal_zero, partial_miss
        let mut raw = vec![
            slot(1, 100.0, "gemini-4-neon-xhigh", 15_000, 0, 200), // first_turn
            slot(2, 110.0, "gemini-4-neon-xhigh", 20_000, 0, 200), // small_ctx (<32K)
            slot(3, 120.0, "gemini-4-neon-xhigh", 45_000, 0, 200), // first_cacheable
            slot(4, 130.0, "gemini-4-neon-xhigh", 5_000, 44_000, 200), // cached
            slot(5, 140.0, "gemini-4-neon-xhigh", 30_000, 45_000, 200), // cached_diluted (cr>=85% prev 49K, hit_rate=60%<70%)
            slot(6, 150.0, "gemini-4-neon-xhigh", 80_000, 0, 200), // abnormal_zero
            slot(7, 160.0, "gemini-4-neon-xhigh", 65_000, 15_000, 200), // partial_miss (prev 80K, cr 15K)
        ];
        // 2) account_switch
        raw.push(slot(8, 200.0, "gemini-4-neon-xhigh", 85_000, 0, 200));
        // 3) explicit revert_reset
        let mut rev = slot(9, 210.0, "gemini-4-neon-xhigh", 60_000, 0, 200);
        rev.after_revert = true;
        raw.push(rev);
        // 4) compact_reset (after_checkpoint + <85% shrink)
        raw.push(slot(10, 220.0, "gemini-4-neon-xhigh", 5_000, 60_000, 200)); // hit -> prev 65K
        let mut cmp = slot(11, 230.0, "gemini-4-neon-xhigh", 40_000, 0, 200);
        cmp.after_checkpoint = true;
        raw.push(cmp);
        // 5) idle_rewarm (>=180s gap)
        raw.push(slot(12, 500.0, "gemini-4-neon-xhigh", 45_000, 0, 200));
        // 6) model_switch
        raw.push(slot(13, 520.0, "gemini-4-carbon-high", 50_000, 0, 200));
        // 7) rule_change (monotonic watermark blocks second step)
        raw.push(slot(14, 530.0, "gemini-4-carbon-high", 5_000, 48_000, 200)); // hit
        raw.push(slot(15, 560.0, "gemini-4-carbon-high", 58_000, 0, 200)); // rule_change (rule at 550)
        raw.push(slot(16, 570.0, "gemini-4-carbon-high", 62_000, 0, 200)); // abnormal_zero (watermark consumed)

        let res = classify_steps(&raw, 180, 32_000, &[190.0], &[550.0], None, false);
        let pairs: Vec<(&str, &str)> = res
            .iter()
            .map(|r| (r.classification.as_str(), r.reason.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("expected_cold", "first_turn"),
                ("expected_cold", "small_ctx"),
                ("expected_cold", "first_cacheable"),
                ("hit", "cached"),
                ("hit", "cached_diluted"),
                ("abnormal_miss", "abnormal_zero"),
                ("abnormal_miss", "partial_miss"),
                ("expected_cold", "account_switch"),
                ("expected_cold", "revert_reset"),
                ("hit", "cached"),
                ("expected_cold", "compact_reset"),
                ("expected_cold", "idle_rewarm"),
                ("expected_cold", "model_switch"),
                ("hit", "cached"),
                ("expected_cold", "rule_change"),
                ("abnormal_miss", "abnormal_zero"),
            ]
        );
        assert_eq!(res[5].wasted_cold_tokens, 75_000);
        assert_eq!(res[6].wasted_cold_tokens, 65_000);
        assert!(res[7].is_account_switch);
        assert!(res[8].is_revert);
        assert!(res[10].is_compact);
    }

    #[test]
    fn ooo_protection_implicit_revert_and_error_retry_exclusion() {
        let mut retry_slot = slot(5, 130.0, "gemini-4-neon-xhigh", 62_000, 0, 100);
        retry_slot.is_error_retry = true;
        let raw = vec![
            slot(4, 100.0, "gemini-4-neon-xhigh", 60_000, 0, 200),
            slot(5, 120.0, "gemini-4-neon-xhigh", 2_000, 60_000, 200),
            retry_slot,                                                // same step_index + is_error_retry -> NOT revert
            slot(2, 90.0, "gemini-4-neon-xhigh", 40_000, 0, 100),      // delayed OOO (ts 90 < 130 - 5) -> must not clobber prev_ts
            slot(4, 140.0, "gemini-4-neon-xhigh", 50_000, 0, 100),     // step_index <= 5 & ts >= prev_ts-5 -> implicit revert
        ];
        let res = classify_steps(&raw, 180, 32_000, &[], &[], None, false);
        assert_eq!(res[2].reason, "abnormal_zero");
        assert!(!res[2].is_revert);
        assert_eq!(res[4].reason, "revert_reset");
        assert!(res[4].is_revert);
    }

    #[test]
    fn align_and_reconcile_model_switch_from_gens() {
        let raw = vec![
            slot(1, 100.0, "MODEL_PLACEHOLDER_M535", 50_000, 0, 300),
            slot(2, 120.0, "", 52_000, 0, 300), // missing model in transcript -> initially abnormal_zero
        ];
        let mut steps = classify_steps(&raw, 180, 32_000, &[], &[], None, false);
        assert_eq!(steps[1].classification, "abnormal_miss");
        assert!(steps[1].wasted_cold_tokens > 0);

        let gens = vec![
            GenMetrics {
                idx: 1,
                total_in: 50_000,
                cached_in: 0,
                output_tokens: 300,
                model_label: "MODEL_PLACEHOLDER_M535".into(),
                ..Default::default()
            },
            GenMetrics {
                idx: 2,
                total_in: 52_000,
                cached_in: 0,
                output_tokens: 300,
                model_label: "MODEL_PLACEHOLDER_M427".into(),
                ..Default::default()
            },
        ];
        let aligned = align_steps_with_gen_history(&steps, &gens, 16);
        assert!(aligned[0].is_some() && aligned[1].is_some());

        reconcile_model_switches_from_gens(&mut steps, &aligned, None);
        assert_eq!(steps[1].classification, "expected_cold");
        assert_eq!(steps[1].reason, "model_switch");
        assert_eq!(steps[1].wasted_cold_tokens, 0);
        assert_eq!(steps[1].model, "Gemini 4 Carbon (High)");
    }

    #[test]
    fn pressure_exit_code_and_freshness_sort_order() {
        let mut snap = MonitorSnapshot {
            grade: "T0".into(),
            today_steps: 200,
            daily_steps_warn: 960,
            daily_steps_alert: 1200,
            ..Default::default()
        };
        snap.pressure = compute_pressure(&snap);
        assert_eq!(snap.pressure, "normal");
        assert_eq!(compute_cli_exit_code(&snap), 0);

        snap.rolling_24h_steps = Some(1250);
        snap.pressure = compute_pressure(&snap);
        assert_eq!(snap.pressure, "red");
        assert_eq!(compute_cli_exit_code(&snap), 1);

        snap.grade = "IDLE".into();
        snap.pressure = compute_pressure(&snap);
        assert_eq!(snap.pressure, "offline_unknown");
        assert_eq!(compute_cli_exit_code(&snap), 2);

        let c_invalid = ConversationSummary {
            freshness_invalid_reason: "无热缓存 (连掉 3 步)".into(),
            consec_miss: 3,
            context_tokens: 120_000,
            latest_timestamp: 1000.0,
            ..Default::default()
        };
        let c_rescue_big = ConversationSummary {
            freshness_remaining_sec: Some(25),
            context_tokens: 350_000,
            latest_timestamp: 1000.0,
            ..Default::default()
        };
        let c_safe = ConversationSummary {
            freshness_remaining_sec: Some(150),
            context_tokens: 200_000,
            latest_timestamp: 1000.0,
            ..Default::default()
        };
        assert!(freshness_sort_key(&c_invalid) < freshness_sort_key(&c_rescue_big));
        assert!(freshness_sort_key(&c_rescue_big) < freshness_sort_key(&c_safe));
    }
}
