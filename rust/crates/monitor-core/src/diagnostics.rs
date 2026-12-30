//! Health diagnostics, per-model speed classification, sustained-slow windowing,
//! log-to-conversation error attribution, and T0/WAIT/IDLE/WARN/T1/T2/T3 evaluation.
//! 1:1 port of `core/monitor/engine_diagnostics.py`.

use crate::constants::{history_range_labels, T1_CONSEC_MISS_THRESHOLD};
use crate::formatting::{
    classify_speed_model_family, clean_model_hint, compute_large_ctx_ttft_allowance,
    compute_robust_avg_tps, format_media_size, format_model_name, is_light_immune_model,
    max_plausible_tps_for_model, normalize_model_compare_key, resolve_gen_clean_tps,
    resolve_model_label, resolve_model_speed_thresholds, truncate_display_width, RobustTpsStats,
    TpsStepSample, ROBUST_TPS_LOOKBACK_STEPS,
};
use crate::log_tailer::{LanguageServerLogTailer, TimeoutKind};
use crate::models::{ConversationSummary, GenMetrics, LogEvent, ModelPerfStats, StepRecord};
use chrono::{Local, TimeZone};
use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq)]
pub struct SpeedStepEval {
    pub status: String,
    pub media_exempted: bool,
    pub large_ctx_allowance: f64,
    pub slow_tps_th: f64,
    pub slow_ttft_th: f64,
}

/// Classify a single generation step's speed into `"ok" | "slow" | "unknown"` using per-model
/// thresholds, continuous large-context TTFT allowance, verified sustained full-speed exemption,
/// and multimodal upload grace.
#[allow(clippy::too_many_arguments)]
pub fn classify_speed_ex(
    tps: Option<f64>,
    ttft_sec: Option<f64>,
    output_tokens: i64,
    streaming_sec: Option<f64>,
    context_tokens: i64,
    max_context_tokens: i64,
    active_media_count: i32,
    active_media_bytes: u64,
    model_name: &str,
    cfg_slow_tps: f64,
    cfg_slow_ttft: f64,
    enum_map: Option<&HashMap<String, String>>,
) -> SpeedStepEval {
    let eff_max_ctx = if max_context_tokens > 0 {
        max_context_tokens
    } else {
        512_000
    };
    let th = resolve_model_speed_thresholds(model_name, cfg_slow_tps, cfg_slow_ttft, enum_map);
    let ctx_allow = compute_large_ctx_ttft_allowance(context_tokens, eff_max_ctx);

    if tps.is_none() && ttft_sec.is_none() {
        return SpeedStepEval {
            status: "unknown".to_string(),
            media_exempted: false,
            large_ctx_allowance: ctx_allow,
            slow_tps_th: th.slow_tps,
            slow_ttft_th: th.slow_ttft,
        };
    }

    if output_tokens >= 500
        && streaming_sec.map_or(true, |s| s >= 1.5)
        && tps.is_some_and(|t| t < th.slow_tps)
    {
        return SpeedStepEval {
            status: "slow".to_string(),
            media_exempted: false,
            large_ctx_allowance: ctx_allow,
            slow_tps_th: th.slow_tps,
            slow_ttft_th: th.slow_ttft,
        };
    }

    if let Some(ttft) = ttft_sec {
        let media_mb = (active_media_bytes as f64) / (1024.0 * 1024.0);
        let media_grace = (((active_media_count.max(0) as f64) * 3.0) + media_mb * 10.0).min(120.0);
        let eff_ttft_th = th.slow_ttft + ctx_allow + media_grace;
        if ttft >= th.slow_ttft {
            let is_verified_full_speed = output_tokens >= 500
                && streaming_sec.is_some_and(|s| s >= 1.5)
                && tps.is_some_and(|t| t >= th.full_speed_tps);
            if is_verified_full_speed && ttft < (120.0 + ctx_allow).min(150.0) {
                return SpeedStepEval {
                    status: "ok".to_string(),
                    media_exempted: media_grace > 0.0 && ttft >= (th.slow_ttft + ctx_allow),
                    large_ctx_allowance: ctx_allow,
                    slow_tps_th: th.slow_tps,
                    slow_ttft_th: th.slow_ttft,
                };
            }
            if ttft < eff_ttft_th {
                return SpeedStepEval {
                    status: "ok".to_string(),
                    media_exempted: media_grace > 0.0 && ttft >= (th.slow_ttft + ctx_allow),
                    large_ctx_allowance: ctx_allow,
                    slow_tps_th: th.slow_tps,
                    slow_ttft_th: th.slow_ttft,
                };
            }
            return SpeedStepEval {
                status: "slow".to_string(),
                media_exempted: false,
                large_ctx_allowance: ctx_allow,
                slow_tps_th: th.slow_tps,
                slow_ttft_th: th.slow_ttft,
            };
        }
    }

    SpeedStepEval {
        status: "ok".to_string(),
        media_exempted: false,
        large_ctx_allowance: ctx_allow,
        slow_tps_th: th.slow_tps,
        slow_ttft_th: th.slow_ttft,
    }
}

/// Compute robust recent-10-step average TPS (extending up to 20 steps only when <3 strong
/// samples exist) for the latest model family, stopping backward scan on model-family switch.
pub fn compute_robust_conv_tps(
    steps: &[StepRecord],
    aligned: &[Option<&GenMetrics>],
    enum_map: Option<&HashMap<String, String>>,
) -> RobustTpsStats {
    if aligned.is_empty() {
        return RobustTpsStats::default();
    }
    let n = aligned.len();
    let s_off: isize = (steps.len() as isize) - (n as isize);
    let step_model_at = |i: usize| -> &str {
        let si = (i as isize) + s_off;
        if si >= 0 && (si as usize) < steps.len() {
            clean_model_hint(&steps[si as usize].model)
        } else {
            ""
        }
    };

    let mut any_explicit_model = false;
    for (i, g_opt) in aligned.iter().enumerate() {
        let gm = g_opt.map_or("", |g| clean_model_hint(&g.model_label));
        let sm = step_model_at(i);
        if !gm.is_empty() || !sm.is_empty() {
            any_explicit_model = true;
            break;
        }
    }

    let last_idx = n - 1;
    let last_gm = aligned[last_idx].map_or("", |g| clean_model_hint(&g.model_label));
    let last_raw = if !last_gm.is_empty() {
        last_gm
    } else {
        step_model_at(last_idx)
    };
    let mut target_fam: &'static str = if !last_raw.is_empty() {
        classify_speed_model_family(last_raw, enum_map)
    } else {
        ""
    };
    let mut target_model_hint = last_raw;

    let mut rev_samples = [TpsStepSample::default(); ROBUST_TPS_LOOKBACK_STEPS];
    let mut collected = 0usize;
    let mut scanned = 0usize;
    for i in (0..n).rev() {
        if collected >= ROBUST_TPS_LOOKBACK_STEPS || scanned >= ROBUST_TPS_LOOKBACK_STEPS {
            break;
        }
        scanned += 1;
        let g_opt = aligned[i];
        let gm = g_opt.map_or("", |g| clean_model_hint(&g.model_label));
        let sm = step_model_at(i);
        let eff_raw = if !gm.is_empty() { gm } else { sm };

        if !eff_raw.is_empty() {
            let g_fam = classify_speed_model_family(eff_raw, enum_map);
            if target_fam.is_empty() {
                target_fam = g_fam;
                target_model_hint = eff_raw;
            } else if g_fam != target_fam {
                break;
            }
        } else if any_explicit_model {
            // Unlabeled step in a labeled stream must NOT inherit another model's family (before or after target_fam)
            continue;
        }

        let sample = if let Some(g) = g_opt {
            if let Some(eff_tps) = resolve_gen_clean_tps(g, eff_raw, enum_map) {
                TpsStepSample {
                    tps: Some(eff_tps),
                    streaming_sec: g.streaming_sec,
                    output_tokens: g.output_tokens,
                }
            } else {
                TpsStepSample::default()
            }
        } else {
            TpsStepSample::default()
        };
        rev_samples[collected] = sample;
        collected += 1;
    }

    if collected == 0 {
        return RobustTpsStats::default();
    }
    rev_samples[..collected].reverse();
    let resolved_hint = resolve_model_label(target_model_hint, enum_map);
    let fam_max = max_plausible_tps_for_model(if resolved_hint.is_empty() { target_model_hint } else { &resolved_hint });
    compute_robust_avg_tps(&rev_samples[..collected], fam_max)
}

/// Backward-compatible wrapper returning the robust average TPS value.
pub fn compute_smoothed_conv_tps(
    steps: &[StepRecord],
    aligned: &[Option<&GenMetrics>],
    enum_map: Option<&HashMap<String, String>>,
) -> Option<f64> {
    compute_robust_conv_tps(steps, aligned, enum_map).value
}

struct EvalWindowRow {
    status: String,
    media_ex: bool,
    large_ctx_allow: f64,
    slow_tps_th: f64,
    slow_ttft_th: f64,
    is_low_tps: bool,
    is_severe_tps: bool,
    is_extreme_ttft: bool,
    is_long_clean_tps: bool,
}

/// Evaluate up to the latest 5 aligned `(step, gen)` pairs using per-model speed thresholds &
/// `sustained_slow` hysteresis (with trailing unverified-TPS anti-whitewash guard).
/// Returns `(speed_status, sustained_slow, eff_slow_tps_th, eff_slow_ttft_th, media_ttft_exempted, large_ctx_allowance)`.
pub fn evaluate_conv_speed_window(
    steps: &[StepRecord],
    aligned: &[Option<&GenMetrics>],
    max_ctx: i64,
    cfg_slow_tps: f64,
    cfg_slow_ttft: f64,
    enum_map: Option<&HashMap<String, String>>,
) -> (String, bool, f64, f64, bool, f64) {
    let eff_max_ctx = if max_ctx > 0 { max_ctx } else { 512_000 };
    let n = aligned.len();
    let s_off: isize = (steps.len() as isize) - (n as isize);
    let start = n.saturating_sub(5);

    let mut evaluated: Vec<EvalWindowRow> = Vec::with_capacity(5);
    for (offset, g_opt) in aligned[start..n].iter().enumerate() {
        let Some(g) = g_opt else {
            continue;
        };
        let i = start + offset;
        let si = (i as isize) + s_off;
        let st = if si >= 0 && (si as usize) < steps.len() {
            Some(&steps[si as usize])
        } else {
            None
        };

        let st_m = st.map_or("", |s| clean_model_hint(&s.model));
        let g_m = clean_model_hint(&g.model_label);
        let m_str = if !st_m.is_empty() { st_m } else { g_m };

        let eff_tps = resolve_gen_clean_tps(g, m_str, enum_map);
        let ctx_tok = st.map_or(g.total_in, |s| s.total_tokens);
        let mc = st.map_or(0, |s| s.active_media_count);
        let mb = st.map_or(0, |s| s.active_media_bytes);

        let ev = classify_speed_ex(
            eff_tps,
            g.ttft_sec,
            g.output_tokens,
            g.streaming_sec,
            ctx_tok,
            eff_max_ctx,
            mc,
            mb,
            m_str,
            cfg_slow_tps,
            cfg_slow_ttft,
            enum_map,
        );
        let is_long_stream = g.output_tokens >= 500 && g.streaming_sec.map_or(true, |s| s >= 1.5);
        let is_low_tps = is_long_stream && eff_tps.is_some_and(|t| t < ev.slow_tps_th);
        let is_severe_tps = is_low_tps && eff_tps.is_some_and(|t| t < ev.slow_tps_th * 0.75);
        let media_mb = (mb as f64) / (1024.0 * 1024.0);
        let media_grace = (((mc.max(0) as f64) * 3.0) + media_mb * 10.0).min(120.0);
        let is_extreme_ttft = g.ttft_sec.is_some_and(|t| {
            t >= 120.0_f64.max(ev.slow_ttft_th * 2.0 + ev.large_ctx_allowance + media_grace)
        });

        evaluated.push(EvalWindowRow {
            status: ev.status,
            media_ex: ev.media_exempted,
            large_ctx_allow: ev.large_ctx_allowance,
            slow_tps_th: ev.slow_tps_th,
            slow_ttft_th: ev.slow_ttft_th,
            is_low_tps,
            is_severe_tps,
            is_extreme_ttft,
            is_long_clean_tps: is_long_stream && eff_tps.is_some(),
        });
    }

    if evaluated.is_empty() {
        let fallback_allow = steps
            .last()
            .map_or(0.0, |s| compute_large_ctx_ttft_allowance(s.total_tokens, eff_max_ctx));
        let fallback_model = steps.last().map_or("", |s| s.model.as_str());
        let th = resolve_model_speed_thresholds(fallback_model, cfg_slow_tps, cfg_slow_ttft, enum_map);
        return (
            "unknown".to_string(),
            false,
            th.slow_tps,
            th.slow_ttft,
            false,
            fallback_allow,
        );
    }

    let last_ev = evaluated.last().unwrap();
    let mut speed_status = last_ev.status.clone();
    let media_ex = last_ev.media_ex;
    let eff_tps_th = last_ev.slow_tps_th;
    let eff_ttft_th = last_ev.slow_ttft_th;
    let large_ctx_allow = last_ev.large_ctx_allow;

    let measured: Vec<&EvalWindowRow> = evaluated
        .iter()
        .filter(|r| r.status != "unknown")
        .collect();
    if measured.is_empty() {
        return (
            speed_status,
            false,
            eff_tps_th,
            eff_ttft_th,
            media_ex,
            large_ctx_allow,
        );
    }

    // Anti-whitewash guard: only a genuine long-stream clean TPS (>=500 tok, >=1.5s) can clear sustained low-TPS;
    // short burst/tool-call steps (e.g. 80 tok / 1s) must never whitewash 5 consecutive slow long streams.
    let mut eff_measured = measured.clone();
    let mut trailing_unverified_tps = false;
    while let Some(tail) = eff_measured.last() {
        if tail.status == "ok" && !tail.is_long_clean_tps {
            trailing_unverified_tps = true;
            eff_measured.pop();
        } else {
            break;
        }
    }
    if trailing_unverified_tps {
        if let Some(lat_prev) = eff_measured.last() {
            if lat_prev.status == "slow" && lat_prev.is_low_tps {
                let prev_slow_cnt = eff_measured.iter().filter(|r| r.status == "slow").count();
                let prev_sustained = lat_prev.is_severe_tps
                    || lat_prev.is_extreme_ttft
                    || (eff_measured.len() >= 2
                        && eff_measured[eff_measured.len() - 2].status == "slow")
                    || prev_slow_cnt >= 3
                    || (eff_measured.len() == 1 && lat_prev.is_low_tps);
                if prev_sustained {
                    speed_status = "slow".to_string();
                    return (
                        speed_status,
                        true,
                        eff_tps_th,
                        eff_ttft_th,
                        media_ex,
                        large_ctx_allow,
                    );
                }
            }
        }
    }

    let lat = measured.last().unwrap();
    if lat.status != "slow" {
        return (
            speed_status,
            false,
            eff_tps_th,
            eff_ttft_th,
            media_ex,
            large_ctx_allow,
        );
    }

    let slow_cnt = measured.iter().filter(|r| r.status == "slow").count();
    let sustained_slow = lat.is_severe_tps
        || lat.is_extreme_ttft
        || (measured.len() >= 2 && measured[measured.len() - 2].status == "slow")
        || slow_cnt >= 3
        || (measured.len() == 1 && lat.is_low_tps);

    (
        speed_status,
        sustained_slow,
        eff_tps_th,
        eff_ttft_th,
        media_ex,
        large_ctx_allow,
    )
}

#[derive(Debug, Clone, Default)]
pub struct ConvErrorMatchSource {
    pub cid: String,
    pub title: String,
    pub is_subagent: bool,
    pub model: String,
    /// `(timestamp, raw_model)` pairs in ascending timestamp order for point-in-time model backfill.
    pub step_models: Vec<(f64, String)>,
    pub error_events: Vec<(f64, String, i32, u64, i64)>,
    pub user_input_snaps: Vec<(f64, i32, u64, i64)>,
}

fn format_timeout_dur_short(dur_sec: Option<f64>) -> String {
    let Some(d) = dur_sec else {
        return String::new();
    };
    if !d.is_finite() || d <= 0.0 {
        return String::new();
    }
    let total = d.round() as i64;
    if total >= 3600 && total % 3600 == 0 {
        format!("{}h", total / 3600)
    } else if total >= 60 && total % 60 == 0 {
        format!("{}m", total / 60)
    } else if total >= 60 {
        format!("{}m{}s", total / 60, total % 60)
    } else {
        format!("{d:.0}s")
    }
}

fn extract_hm_prefix(summary: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?-u)^(\[\d{2}:\d{2}:\d{2}\])\s*").unwrap());
    match re.captures(summary).and_then(|c| c.get(1)) {
        Some(m) => format!("{} ", m.as_str()),
        None => String::new(),
    }
}

/// Annotate log events in place via:
/// - Stage 1: point-in-time `ERROR_MESSAGE` match (`±6s`),
/// - Stage 2: fallback `USER_INPUT` snapshot match (`ev_ts - dur_sec ±20s`) for >=60s timeouts,
/// - Point-in-time heavy-media upload timeout attribution, and
/// - Cross-endpoint proxy outage timeout attribution.
pub fn annotate_log_events_with_conversations(
    events: &mut [LogEvent],
    sources: &[ConvErrorMatchSource],
    tailer: &LanguageServerLogTailer,
    account_since_ts: f64,
    enum_map: Option<&HashMap<String, String>>,
    acct_filter: Option<&dyn Fn(f64) -> bool>,
) {
    for ev in events.iter_mut() {
        if !matches!(ev.category.as_str(), "timeout" | "503" | "403") {
            continue;
        }

        let mut best_src: Option<&ConvErrorMatchSource> = None;
        let mut best_snap_mc: i32 = 0;
        let mut best_snap_mb: u64 = 0;
        let mut best_snap_ctx: i64 = 0;
        let mut best_key: Option<(u8, u8, f64)> = None;

        // Stage 1: Exact point-in-time ERROR_MESSAGE match (±6s)
        for src in sources {
            if src.error_events.is_empty() {
                continue;
            }
            let is_sub: u8 = if src.is_subagent { 1 } else { 0 };
            for (ets, etxt, s_mc, s_mb, s_ctx) in &src.error_events {
                let diff = (*ets - ev.timestamp).abs();
                if diff > 6.0 {
                    continue;
                }
                let etxt_low = etxt.to_ascii_lowercase();
                let rel_rank: u8 = match ev.category.as_str() {
                    "timeout" => {
                        if etxt_low.contains("timeout")
                            || etxt_low.contains("deadline")
                            || etxt_low.contains("timed out")
                        {
                            0
                        } else {
                            // Empty or unrelated ERROR_MESSAGE must not upgrade an unverified timeout into InferenceServer
                            2
                        }
                    }
                    "503" => {
                        if etxt_low.contains("503")
                            || etxt_low.contains("capacity")
                            || etxt_low.contains("unavailable")
                            || etxt_low.contains("exhausted")
                        {
                            0
                        } else {
                            1
                        }
                    }
                    _ => {
                        if etxt_low.contains("403")
                            || etxt_low.contains("permission")
                            || etxt_low.contains("tos")
                        {
                            0
                        } else {
                            1
                        }
                    }
                };
                let is_better = match best_key {
                    None => true,
                    Some((br, bs, bd)) => {
                        (rel_rank, is_sub) < (br, bs)
                            || ((rel_rank, is_sub) == (br, bs) && diff.total_cmp(&bd).is_lt())
                    }
                };
                if is_better {
                    best_key = Some((rel_rank, is_sub, diff));
                    best_src = Some(src);
                    best_snap_mc = *s_mc;
                    best_snap_mb = *s_mb;
                    best_snap_ctx = *s_ctx;
                }
            }
        }

        let stage1_matched = best_src.is_some() && best_key.is_some_and(|(r, _, _)| r < 2);
        let mut stage2_matched = false;
        // Stage 2: Fallback USER_INPUT snapshot match (ev.timestamp - dur_sec ±20s) for >=60s timeouts
        if (best_src.is_none() || best_key.is_some_and(|(r, _, _)| r >= 2))
            && ev.category == "timeout"
            && ev.duration_sec.is_some_and(|d| d >= 60.0)
        {
            let est_start = ev.timestamp - ev.duration_sec.unwrap_or(0.0);
            let mut best_u_key: Option<(u8, f64)> = None;
            for src in sources {
                if src.user_input_snaps.is_empty() {
                    continue;
                }
                let is_sub: u8 = if src.is_subagent { 1 } else { 0 };
                for &(u_ts, u_mc, u_mb, u_ctx) in &src.user_input_snaps {
                    let diff = (est_start - u_ts).abs();
                    if diff > 20.0 {
                        continue;
                    }
                    let is_better = match best_u_key {
                        None => true,
                        Some((bs, bd)) => {
                            is_sub < bs || (is_sub == bs && diff.total_cmp(&bd).is_lt())
                        }
                    };
                    if is_better {
                        best_u_key = Some((is_sub, diff));
                        best_src = Some(src);
                        best_snap_mc = u_mc;
                        best_snap_mb = u_mb;
                        best_snap_ctx = u_ctx;
                        stage2_matched = true;
                    }
                }
            }
        }

        if let Some(src) = best_src {
            let short_id: String = src.cid.chars().take(6).collect();
            let title_trunc = if !src.title.trim().is_empty() {
                format!(" {}", truncate_display_width(src.title.trim(), 22))
            } else {
                String::new()
            };
            let tag = format!("{short_id}{title_trunc}");
            if ev.model.is_empty() {
                let ev_ts_lim = ev.timestamp + 5.0;
                let mut resolved_model = String::new();
                for (sts, sm) in src.step_models.iter().rev() {
                    if *sts <= ev_ts_lim {
                        let raw_m = clean_model_hint(sm);
                        if !raw_m.is_empty() {
                            let formatted = format_model_name(raw_m, enum_map);
                            if formatted != "未知模型" {
                                resolved_model = formatted;
                                break;
                            }
                        }
                    }
                }
                if resolved_model.is_empty() {
                    let raw_m = clean_model_hint(&src.model);
                    if !raw_m.is_empty() {
                        let formatted = format_model_name(raw_m, enum_map);
                        if formatted != "未知模型" {
                            resolved_model = formatted;
                        }
                    }
                }
                if !resolved_model.is_empty() {
                    ev.model = resolved_model;
                }
            }

            // Require credible binding (Stage 1 keyword match or Stage 2 USER_INPUT start-time match)
            // before downgrading a verified InferenceServer timeout into heavy_media_timeout.
            let credible_media_binding = stage1_matched || stage2_matched;
            let is_heavy_media_to = ev.category == "timeout"
                && credible_media_binding
                && (best_snap_mb >= 5 * 1024 * 1024
                    || best_snap_mc >= 10
                    || (best_snap_ctx >= 400_000 && best_snap_mb >= 2 * 1024 * 1024));

            if is_heavy_media_to {
                let hm_prefix = extract_hm_prefix(&ev.summary);
                let dur_short = format_timeout_dur_short(ev.duration_sec);
                let dur_part = if dur_short.is_empty() {
                    String::new()
                } else {
                    format!(" ({dur_short})")
                };
                let media_part = format!(" [附件{}项({})]", best_snap_mc, format_media_size(best_snap_mb));
                ev.summary = format!("{hm_prefix}多模态上传超时{dur_part} · {tag}{media_part}");
                ev.is_heavy_media_timeout = true;
                ev.timeout_kind = TimeoutKind::HeavyMedia as u8;
            } else {
                // Stage 1 empirical ERROR_MESSAGE binding upgrades an unverified-source timeout to InferenceServer
                if ev.category == "timeout"
                    && stage1_matched
                    && ev.timeout_kind == TimeoutKind::UnverifiedSource as u8
                {
                    ev.timeout_kind = TimeoutKind::InferenceServer as u8;
                }
                if !tag.is_empty() && !ev.summary.contains(&tag) {
                    ev.summary = format!("{} · {tag}", ev.summary);
                }
            }

            ev.media_count = best_snap_mc;
            ev.media_bytes = best_snap_mb;
            ev.culprit_cid = src.cid.clone();
            ev.is_stage1_bound = stage1_matched;
        }

        // Proxy-outage timeout attribution (never overrides heavy-media timeout)
        if ev.category == "timeout"
            && !ev.is_heavy_media_timeout
            && !ev.is_proxy_outage_timeout
            && tailer.has_proxy_outage_near_timeout(
                ev.timestamp,
                ev.duration_sec,
                account_since_ts,
                acct_filter,
            )
        {
            if ev.summary.contains("流超时") {
                ev.summary = ev.summary.replacen("流超时", "代理抖动流超时", 1);
            } else {
                let hm_prefix = extract_hm_prefix(&ev.summary);
                let dur_short = format_timeout_dur_short(ev.duration_sec);
                let dur_part = if dur_short.is_empty() {
                    String::new()
                } else {
                    format!(" ({dur_short})")
                };
                ev.summary = format!("{hm_prefix}代理抖动流超时{dur_part}");
            }
            ev.is_proxy_outage_timeout = true;
            if ev.timeout_kind != TimeoutKind::NetworkDisconnect as u8 {
                ev.timeout_kind = TimeoutKind::ProxyOutage as u8;
            }
        }
    }
}

pub struct HealthEvalInput<'a> {
    pub now_ts: f64,
    pub is_online: bool,
    pub hub_pid_alive: bool,
    pub has_live_transcript: bool,
    pub is_custom_account_view: bool,
    pub is_historical_rating: bool,
    pub is_all_accounts_mixed: bool,
    pub historical_tag: &'a str,
    pub history_range: &'a str,
    pub active_model: &'a str,
    pub active_convs: &'a [ConversationSummary],
    pub model_stats: &'a [ModelPerfStats],
    pub recent_503: usize,
    pub recent_timeout: usize,
    pub heavy_media_timeout_recent: usize,
    pub proxy_outage_timeout_recent: usize,
    pub proxy_outage_timeout_active_count: Option<usize>,
    pub network_disconnect_timeout_recent: usize,
    pub unverified_timeout_recent: usize,
    pub recent_403: usize,
    pub recent_verify_403: usize,
    pub post_verify_403_main_steps: usize,
    pub today_503: usize,
    pub custom_empty_acct: &'a str,
    pub switched_acct_label: &'a str,
    pub latest_heavy_timeout_summary: &'a str,
    pub latest_timeout_summary: &'a str,
    pub proxy_outage_active: bool,
    pub proxy_outage_note: &'a str,
    pub last_t2_error_ts: f64,
    pub last_t2_error_model: &'a str,
    pub eff_steps: usize,
    pub daily_steps_warn: usize,
    pub daily_steps_alert: usize,
    pub cfg_slow_tps: f64,
    pub cfg_slow_ttft: f64,
    pub prior_hist_warning: Option<(String, String)>,
    pub enum_map: Option<&'a HashMap<String, String>>,
}

#[derive(Debug, Clone, Default)]
pub struct HealthEvalOutput {
    pub level: String,
    pub grade: String,
    pub headline: String,
    pub sub_headline: String,
    pub t2_recovery_note: String,
    pub max_consec_miss: usize,
    pub max_abnormal_recent10: usize,
    pub worst_recent10_hit_ratio: Option<f64>,
    pub cache_culprit_summary: String,
}

fn format_cache_culprit_summary(conv: Option<&ConversationSummary>) -> String {
    let Some(c) = conv else {
        return String::new();
    };
    let ts_c = if c.last_abnormal_ts > 0.0 {
        c.last_abnormal_ts
    } else {
        c.latest_timestamp
    };
    if ts_c > 0.0 {
        if let Some(dt) = Local.timestamp_opt(ts_c.floor() as i64, 0).single() {
            return format!("{} ({})", c.short_id, dt.format("%m-%d"));
        }
    }
    c.short_id.clone()
}

fn count_steps_in_window(c: &ConversationSummary, lo_ts: f64, hi_ts: f64) -> (usize, usize) {
    if !c.recent_steps.is_empty() {
        let mut hits = 0usize;
        let mut abns = 0usize;
        for s in &c.recent_steps {
            if s.timestamp >= lo_ts && s.timestamp <= hi_ts {
                if s.classification == "hit" {
                    hits += 1;
                } else if s.classification == "abnormal_miss" {
                    abns += 1;
                }
            }
        }
        return (hits, abns);
    }
    // Synthetic summary fallback when caller did not populate `recent_steps`
    let abns = if c.last_abnormal_ts >= lo_ts && c.last_abnormal_ts <= hi_ts {
        c.abnormal_in_recent10
            .max(c.consec_miss)
            .max(usize::from(c.single_miss))
    } else {
        0
    };
    let hits = if c.latest_timestamp >= lo_ts && c.latest_timestamp <= hi_ts {
        c.cacheable_in_recent10.saturating_sub(c.abnormal_in_recent10)
    } else {
        0
    };
    (hits, abns)
}

fn select_cache_health_signals<'a>(
    recent_active: &'a [ConversationSummary],
    now_ts: f64,
    eval_cutoff_ts: f64,
    is_historical_rating: bool,
    hr_key: &str,
    is_custom_account_view: bool,
    is_all_accounts_mixed: bool,
) -> (
    usize,
    bool,
    Option<&'a ConversationSummary>,
    Option<&'a ConversationSummary>,
) {
    let max_consec_miss = recent_active
        .iter()
        .map(|c| c.consec_miss)
        .max()
        .unwrap_or(0);

    let anchor_ts = now_ts;
    let win10_lo = (anchor_ts - 600.0).max(eval_cutoff_ts - 2.0);
    let win10_hi = anchor_ts + 2.0;
    let is_live_aging = (!is_historical_rating) && hr_key == "30m" && (!is_custom_account_view);

    let eval_mains: Vec<&ConversationSummary> =
        recent_active.iter().filter(|c| !c.is_subagent).collect();
    let eval_subs: Vec<&ConversationSummary> =
        recent_active.iter().filter(|c| c.is_subagent).collect();

    let can_downgrade_stale_severe = is_historical_rating && hr_key == "7d" && !is_all_accounts_mixed;
    let mut severe_frequent_miss_conv: Option<&ConversationSummary> = None;
    for c in recent_active {
        if !(c.abnormal_in_recent10 >= 4
            && c.cacheable_in_recent10 >= 4
            && c.recent10_hit_ratio.is_some_and(|r| r < 0.5))
        {
            continue;
        }
        if can_downgrade_stale_severe
            && c.consec_miss == 0
            && c.last_abnormal_ts > 0.0
            && (anchor_ts - c.last_abnormal_ts) >= 86_400.0
            && eval_mains.iter().any(|m| {
                m.conversation_id != c.conversation_id
                    && m.abnormal_in_recent10 == 0
                    && m.cacheable_in_recent10 >= 2
                    && m.latest_timestamp > c.last_abnormal_ts + 3600.0
            })
        {
            continue;
        }
        if severe_frequent_miss_conv.is_none() {
            severe_frequent_miss_conv = Some(c);
        }
    }

    let win10_stats: HashMap<&str, (usize, usize)> = recent_active
        .iter()
        .map(|c| {
            (
                c.conversation_id.as_str(),
                count_steps_in_window(c, win10_lo, win10_hi),
            )
        })
        .collect();

    let other_pool_health = |pool: &[&ConversationSummary], exclude_cid: &str| -> (usize, usize) {
        let mut th = 0usize;
        let mut ta = 0usize;
        for other in pool {
            if other.conversation_id == exclude_cid {
                continue;
            }
            let &(oh, oa) = win10_stats
                .get(other.conversation_id.as_str())
                .unwrap_or(&(0, 0));
            th += oh;
            ta += oa;
        }
        (th, ta)
    };

    let main_has_active_cache_issue = |m: &ConversationSummary| -> bool {
        if m.consec_miss >= 2 {
            return true;
        }
        if win10_stats
            .get(m.conversation_id.as_str())
            .copied()
            .unwrap_or((0, 0))
            .1
            > 0
        {
            return true;
        }
        if m.abnormal_in_recent10 >= 2 {
            let need_h = if m.abnormal_in_recent10 == 2 { 3 } else { 4 };
            if m.tail_consec_hits_after_abnormal < need_h {
                return true;
            }
        }
        if m.consec_miss == 1 || m.single_miss {
            if !is_live_aging {
                return true;
            }
            if m.last_abnormal_ts <= 0.0 || (anchor_ts - m.last_abnormal_ts) < 600.0 {
                return true;
            }
            let (other_h, other_a) = other_pool_health(&eval_mains, &m.conversation_id);
            if !(other_h >= 2 && other_a == 0) {
                return true;
            }
        }
        false
    };

    let mut has_verified_healthy_main = false;
    for m in &eval_mains {
        if main_has_active_cache_issue(m) {
            continue;
        }
        if !is_historical_rating {
            if win10_stats
                .get(m.conversation_id.as_str())
                .copied()
                .unwrap_or((0, 0))
                .0
                >= 1
            {
                has_verified_healthy_main = true;
                break;
            }
        } else if m.cacheable_in_recent10 >= 1 {
            has_verified_healthy_main = true;
            break;
        }
    }

    let all_mains_win10_abn: usize = eval_mains
        .iter()
        .map(|m| {
            win10_stats
                .get(m.conversation_id.as_str())
                .copied()
                .unwrap_or((0, 0))
                .1
        })
        .sum();
    let mains_fully_healthy = has_verified_healthy_main
        && !eval_mains.is_empty()
        && all_mains_win10_abn == 0
        && !eval_mains.iter().any(|&m| main_has_active_cache_issue(m));
    let allow_sub_single_denoise = mains_fully_healthy && !is_all_accounts_mixed;

    let is_single_miss_aged_out = |c: &ConversationSummary, pool: &[&ConversationSummary]| -> bool {
        if !is_live_aging {
            return false;
        }
        if c.last_abnormal_ts <= 0.0 || (anchor_ts - c.last_abnormal_ts) < 600.0 {
            return false;
        }
        let (other_hits, other_abns) = other_pool_health(pool, &c.conversation_id);
        if other_hits >= 2 && other_abns == 0 {
            return true;
        }
        if c.is_subagent && allow_sub_single_denoise {
            let main_hits: usize = eval_mains
                .iter()
                .map(|m| {
                    win10_stats
                        .get(m.conversation_id.as_str())
                        .copied()
                        .unwrap_or((0, 0))
                        .0
                })
                .sum();
            if main_hits >= 2 {
                return true;
            }
        }
        false
    };

    let active_main_single = eval_mains
        .iter()
        .any(|&c| c.single_miss && !is_single_miss_aged_out(c, &eval_mains));
    let active_sub_single_convs: Vec<&ConversationSummary> = eval_subs
        .iter()
        .copied()
        .filter(|&c| c.single_miss && !is_single_miss_aged_out(c, &eval_subs))
        .collect();
    let recent_sub_single_convs: Vec<&ConversationSummary> = active_sub_single_convs
        .iter()
        .copied()
        .filter(|c| c.last_abnormal_ts <= 0.0 || (anchor_ts - c.last_abnormal_ts) < 600.0)
        .collect();
    let recent_sub_single_count = recent_sub_single_convs.len();
    let all_recent_sub_light = !recent_sub_single_convs.is_empty()
        && recent_sub_single_convs.iter().all(|c| {
            let m_hint = if !c.model_raw.is_empty() {
                c.model_raw.as_str()
            } else {
                c.model.as_str()
            };
            is_light_immune_model(m_hint)
        });

    let any_single_miss = if active_main_single {
        true
    } else if recent_sub_single_count >= 2 {
        if allow_sub_single_denoise && all_recent_sub_light && eval_subs.len() >= 6 {
            recent_sub_single_count >= 3
                && (recent_sub_single_count as f64 / eval_subs.len() as f64) >= 0.25
        } else {
            true
        }
    } else {
        !active_sub_single_convs.is_empty() && !allow_sub_single_denoise
    };

    let mut unstable_candidates: Vec<&ConversationSummary> = Vec::new();
    for c in recent_active {
        if c.abnormal_in_recent10 < 2 {
            continue;
        }
        if c.abnormal_in_recent10 >= 4 || c.consec_miss >= 1 {
            unstable_candidates.push(c);
            continue;
        }
        let need_hits = if c.abnormal_in_recent10 == 2 { 3 } else { 4 };
        let other_main_abns: usize = if is_historical_rating && hr_key != "30m" {
            if c.last_abnormal_ts > 0.0 {
                let c_lo = (c.last_abnormal_ts - 600.0).max(eval_cutoff_ts - 2.0);
                let c_hi = (c.last_abnormal_ts + 600.0).min(anchor_ts + 2.0);
                eval_mains
                    .iter()
                    .filter(|m| m.conversation_id != c.conversation_id)
                    .map(|m| count_steps_in_window(m, c_lo, c_hi).1)
                    .sum()
            } else {
                1
            }
        } else {
            other_pool_health(&eval_mains, &c.conversation_id).1
        };
        if c.tail_consec_hits_after_abnormal >= need_hits && other_main_abns == 0 {
            continue;
        }
        if is_live_aging
            && c.last_abnormal_ts > 0.0
            && (anchor_ts - c.last_abnormal_ts) >= 600.0
            && c.tail_consec_hits_after_abnormal >= 1
            && all_mains_win10_abn == 0
        {
            continue;
        }
        unstable_candidates.push(c);
    }

    let unstable_recovery_conv = if unstable_candidates.is_empty() {
        None
    } else {
        unstable_candidates.sort_by(|a, b| {
            let ka = (u8::from(a.is_subagent), std::cmp::Reverse(a.abnormal_in_recent10));
            let kb = (u8::from(b.is_subagent), std::cmp::Reverse(b.abnormal_in_recent10));
            ka.cmp(&kb)
                .then_with(|| b.latest_timestamp.total_cmp(&a.latest_timestamp))
        });
        Some(unstable_candidates[0])
    };

    (
        max_consec_miss,
        any_single_miss,
        severe_frequent_miss_conv,
        unstable_recovery_conv,
    )
}

fn local_midnight_ts(now_ts: f64) -> f64 {
    let sec = now_ts.floor() as i64;
    Local
        .timestamp_opt(sec, 0)
        .single()
        .and_then(|dt| dt.date_naive().and_hms_opt(0, 0, 0))
        .and_then(|ndt| Local.from_local_datetime(&ndt).earliest())
        .map(|dt| dt.timestamp() as f64)
        .unwrap_or(now_ts - 86_400.0)
}

/// Evaluate overall Antigravity health (`T3 > T2 > T1 > WARN > WAIT > T0`, plus `IDLE`/`WAIT`
/// offline standby) with light-model immunity, dynamic T2 recovery, subagent single-miss denoising,
/// and strict step-threshold decoupling.
pub fn evaluate_health(inp: &HealthEvalInput<'_>) -> HealthEvalOutput {
    let hr_key_raw = inp.history_range.trim().to_ascii_lowercase();
    let hr_key = match hr_key_raw.as_str() {
        "6h" | "today" | "7d" => hr_key_raw.as_str(),
        _ => "30m",
    };
    let (_hr_short, hr_label) = history_range_labels(hr_key);
    let is_historical = inp.is_historical_rating || hr_key != "30m" || inp.is_custom_account_view;
    let scope_win_txt = if is_historical && hr_label != "近 30 分钟" {
        hr_label
    } else {
        "近 30 分钟"
    };
    let hist_head_tag = if is_historical { " (历史)" } else { "" };
    let hist_prefix = if !inp.historical_tag.trim().is_empty() {
        format!("[{}] ", inp.historical_tag.trim())
    } else if hr_key != "30m" {
        format!("[{hr_label}汇总] ")
    } else if inp.is_custom_account_view {
        if inp.is_all_accounts_mixed {
            "[历史视角 · 全机] ".to_string()
        } else {
            "[历史视角] ".to_string()
        }
    } else {
        String::new()
    };

    let eval_cutoff_ts = match hr_key {
        "6h" => inp.now_ts - 6.0 * 3600.0,
        "today" => local_midnight_ts(inp.now_ts),
        "7d" => inp.now_ts - 7.0 * 86_400.0,
        _ => inp.now_ts - 1800.0,
    };

    let max_abnormal_recent10 = inp
        .active_convs
        .iter()
        .map(|c| c.abnormal_in_recent10)
        .max()
        .unwrap_or(0);
    let worst_recent10_hit_ratio = inp
        .active_convs
        .iter()
        .filter(|c| c.cacheable_in_recent10 >= 2)
        .filter_map(|c| c.recent10_hit_ratio)
        .min_by(f64::total_cmp);

    let (max_consec_miss, any_single_miss, severe_frequent_miss_conv, unstable_recovery_conv) =
        select_cache_health_signals(
            inp.active_convs,
            inp.now_ts,
            eval_cutoff_ts,
            is_historical,
            hr_key,
            inp.is_custom_account_view,
            inp.is_all_accounts_mixed,
        );

    let eval_mains: Vec<&ConversationSummary> = inp
        .active_convs
        .iter()
        .filter(|c| !c.is_subagent)
        .collect();
    let primary: Option<&ConversationSummary> = eval_mains
        .first()
        .copied()
        .or_else(|| inp.active_convs.first());

    let any_slow = if !eval_mains.is_empty() {
        eval_mains.iter().take(2).any(|c| c.sustained_slow)
    } else {
        inp.active_convs.iter().take(2).any(|c| c.sustained_slow)
    };

    let is_live_30m = (!is_historical) && (!inp.is_custom_account_view) && hr_key == "30m" && inp.is_online;

    let cache_culprit_conv: Option<&ConversationSummary> = if max_consec_miss
        >= T1_CONSEC_MISS_THRESHOLD
    {
        let mut cands: Vec<&ConversationSummary> = inp
            .active_convs
            .iter()
            .filter(|c| c.consec_miss == max_consec_miss)
            .collect();
        cands.sort_by(|a, b| {
            u8::from(a.is_subagent)
                .cmp(&u8::from(b.is_subagent))
                .then_with(|| b.latest_timestamp.total_cmp(&a.latest_timestamp))
        });
        cands.first().copied()
    } else if severe_frequent_miss_conv.is_some() {
        severe_frequent_miss_conv
    } else if max_consec_miss >= 2 {
        let mut cands: Vec<&ConversationSummary> = inp
            .active_convs
            .iter()
            .filter(|c| c.consec_miss == max_consec_miss)
            .collect();
        cands.sort_by(|a, b| {
            u8::from(a.is_subagent)
                .cmp(&u8::from(b.is_subagent))
                .then_with(|| b.latest_timestamp.total_cmp(&a.latest_timestamp))
        });
        cands.first().copied()
    } else if any_single_miss {
        let mut cands: Vec<&ConversationSummary> =
            inp.active_convs.iter().filter(|c| c.single_miss).collect();
        if is_live_30m {
            let fresh: Vec<&ConversationSummary> = cands
                .iter()
                .copied()
                .filter(|c| c.last_abnormal_ts <= 0.0 || (inp.now_ts - c.last_abnormal_ts) < 600.0)
                .collect();
            if !fresh.is_empty() {
                cands = fresh;
            }
        }
        cands.sort_by(|a, b| {
            u8::from(a.is_subagent)
                .cmp(&u8::from(b.is_subagent))
                .then_with(|| b.latest_timestamp.total_cmp(&a.latest_timestamp))
        });
        cands.first().copied()
    } else {
        unstable_recovery_conv
    };
    let cache_culprit_summary = format_cache_culprit_summary(cache_culprit_conv);

    let downgraded_stale_t1 = is_historical
        && hr_key == "7d"
        && severe_frequent_miss_conv.is_none()
        && unstable_recovery_conv.is_some_and(|u| {
            u.consec_miss == 0
                && u.abnormal_in_recent10 >= 4
                && u.cacheable_in_recent10 >= 4
                && u.recent10_hit_ratio.is_some_and(|r| r < 0.5)
        });

    let build_out = |level: &str,
                     grade: &str,
                     headline: String,
                     sub_headline: String,
                     t2_recovery_note: String| HealthEvalOutput {
        level: level.to_string(),
        grade: grade.to_string(),
        headline,
        sub_headline,
        t2_recovery_note,
        max_consec_miss,
        max_abnormal_recent10,
        worst_recent10_hit_ratio,
        cache_culprit_summary: cache_culprit_summary.clone(),
    };

    let eff_online = inp.is_online || inp.is_custom_account_view;
    if !eff_online && !inp.has_live_transcript {
        if inp.hub_pid_alive {
            return build_out(
                "green",
                "WAIT",
                "已运行 · 等待账号响应".to_string(),
                "检测到 Antigravity 服务运行中，正在等待账号状态响应".to_string(),
                String::new(),
            );
        }
        return build_out(
            "green",
            "IDLE",
            "离线待机 · Antigravity 未运行".to_string(),
            "客户端未启动，已暂停实时异常告警".to_string(),
            String::new(),
        );
    }

    let eff_403 = if eff_online { inp.recent_403 } else { 0 };
    let eff_timeout = if eff_online { inp.recent_timeout } else { 0 };
    let eff_heavy_timeout = if eff_online {
        inp.heavy_media_timeout_recent.min(eff_timeout)
    } else {
        0
    };
    let eff_proxy_timeout = if eff_online {
        inp.proxy_outage_timeout_recent
            .min(eff_timeout.saturating_sub(eff_heavy_timeout))
    } else {
        0
    };
    let eff_net_disconnect_timeout = if eff_online {
        inp.network_disconnect_timeout_recent.min(
            eff_timeout
                .saturating_sub(eff_heavy_timeout)
                .saturating_sub(eff_proxy_timeout),
        )
    } else {
        0
    };
    let eff_unverified_timeout = if eff_online {
        inp.unverified_timeout_recent.min(
            eff_timeout
                .saturating_sub(eff_heavy_timeout)
                .saturating_sub(eff_proxy_timeout)
                .saturating_sub(eff_net_disconnect_timeout),
        )
    } else {
        0
    };
    let eff_proxy_timeout_active = if is_historical {
        0
    } else {
        inp.proxy_outage_timeout_active_count
            .map_or(eff_proxy_timeout, |v| v.min(eff_proxy_timeout))
    };
    let server_timeout_count = eff_timeout
        .saturating_sub(eff_heavy_timeout)
        .saturating_sub(eff_proxy_timeout)
        .saturating_sub(eff_net_disconnect_timeout)
        .saturating_sub(eff_unverified_timeout);
    let eff_503 = if eff_online { inp.recent_503 } else { 0 };

    // 1. T3 (403 TOS / Ban / Unrecovered or Repeated Verify Challenge)
    let eff_verify_403 = if eff_online {
        inp.recent_verify_403.min(eff_403)
    } else {
        0
    };
    let eff_hard_403 = eff_403.saturating_sub(eff_verify_403);
    let mut verify_403_recovering_warn = String::new();
    if eff_hard_403 > 0 {
        return build_out(
            "red",
            "T3",
            format!("T3 封禁告警{hist_head_tag} · {}", inp.active_model),
            format!("{hist_prefix}检测到 403 TOS/权限拒绝，请立即停止使用该账号"),
            String::new(),
        );
    }
    if eff_verify_403 > 0 {
        if eff_verify_403 == 1 && inp.post_verify_403_main_steps >= 3 {
            verify_403_recovering_warn = format!(
                "偶发 1 次 403 账号核验 (Verify your account)，事后主对话已正常连跑 {} 步（疑似边缘风控抖动，请留意账号安全）",
                inp.post_verify_403_main_steps
            );
        } else {
            return build_out(
                "red",
                "T3",
                format!("T3 账号核验{hist_head_tag} · {}", inp.active_model),
                format!(
                    "{hist_prefix}检测到 {eff_verify_403} 次 403 账号核验挑战 (Verify your account)，请检查客户端验证提示或暂停并发"
                ),
                String::new(),
            );
        }
    }

    // 2. Dynamic T2 evaluation (lightweight models NEVER whitewash flagship T2)
    let mut t2_active = false;
    let mut t2_recovering_warn = String::new();
    let mut t2_recovered_info = String::new();

    if server_timeout_count + eff_503 >= 2 {
        let target_t2_model = if !inp.last_t2_error_model.trim().is_empty() {
            inp.last_t2_error_model.trim()
        } else {
            inp.active_model
        };
        let target_t2_key = normalize_model_compare_key(target_t2_model, inp.enum_map);
        let affected_is_light = is_light_immune_model(target_t2_model);

        let eff_rep_ttft = |ms: &ModelPerfStats| -> Option<f64> {
            if ms.main_steps_after_last_t2 > 0 {
                ms.main_ttft_after_last_t2_median
            } else {
                ms.ttft_after_last_t2_median.or(ms.ttft_after_last_t2_avg)
            }
        };
        let eval_rep_ttft = |ms: &ModelPerfStats| -> Option<f64> {
            ms.main_adj_ttft_after_last_t2_median
                .or(ms.main_ttft_after_last_t2_median)
        };
        let eval_latest_ttft = |ms: &ModelPerfStats| -> Option<f64> {
            ms.main_adj_ttft_after_last_t2_latest
                .or(ms.main_ttft_after_last_t2_latest)
        };
        let eval_rec2_ttft = |ms: &ModelPerfStats| -> Option<f64> {
            ms.main_adj_ttft_after_last_t2_recent2_max
                .or(ms.main_ttft_after_last_t2_recent2_max)
        };
        let unexempt_ttft_steps = |ms: &ModelPerfStats| -> usize {
            if ms.main_unexempt_ttft_steps_after_last_t2 > 0 {
                ms.main_unexempt_ttft_steps_after_last_t2
            } else if ms.main_media_exempt_post_steps == 0
                && ms.main_ttft_after_last_t2_median.is_some()
            {
                ms.main_steps_after_last_t2
            } else {
                0
            }
        };

        let is_degraded = |ms: &ModelPerfStats| -> bool {
            if ms.main_steps_after_last_t2 == 0 {
                return false;
            }
            let m_th = resolve_model_speed_thresholds(
                &ms.model,
                inp.cfg_slow_tps,
                inp.cfg_slow_ttft,
                inp.enum_map,
            );
            let rep = eval_rep_ttft(ms);
            let lat = eval_latest_ttft(ms);
            let rec2 = eval_rec2_ttft(ms);
            if rep.is_some_and(|r| r >= m_th.t2_deg_median) {
                return true;
            }
            if unexempt_ttft_steps(ms) >= 4 && rep.is_some_and(|r| r < m_th.t2_healthy_median) {
                return lat.is_some_and(|l| l >= m_th.t2_extreme_spike);
            }
            lat.is_some_and(|l| l >= m_th.t2_latest_spike)
                && rec2.map_or(true, |r2| r2 >= m_th.t2_latest_spike)
        };

        let is_healthy_main_recovery = |ms: &ModelPerfStats, allow_no_ttft: bool| -> bool {
            if ms.main_steps_after_last_t2 < 2 {
                return false;
            }
            let m_th = resolve_model_speed_thresholds(
                &ms.model,
                inp.cfg_slow_tps,
                inp.cfg_slow_ttft,
                inp.enum_map,
            );
            let rep = eval_rep_ttft(ms);
            let lat = eval_latest_ttft(ms);
            if rep.is_none() && !allow_no_ttft {
                return false;
            }
            if rep.is_some_and(|r| r >= m_th.t2_deg_median) {
                return false;
            }
            if unexempt_ttft_steps(ms) >= 4 && rep.is_some_and(|r| r < m_th.t2_healthy_median) {
                return !lat.is_some_and(|l| l >= m_th.t2_extreme_spike);
            }
            if lat.is_some_and(|l| l >= m_th.t2_latest_spike) {
                return false;
            }
            true
        };

        let is_same_target_model = |ms: &ModelPerfStats| -> bool {
            if ms.model == target_t2_model && ms.model != "未知模型" {
                return true;
            }
            if !target_t2_key.is_empty() && !ms.model_key.is_empty() {
                if ms.model_key == target_t2_key {
                    return true;
                }
                let a = ms.model_key.strip_prefix("gemini-").unwrap_or(&ms.model_key);
                let b = target_t2_key.strip_prefix("gemini-").unwrap_or(&target_t2_key);
                if !a.is_empty() && a == b {
                    return true;
                }
            }
            if !target_t2_key.is_empty() {
                let mk = normalize_model_compare_key(&ms.model, inp.enum_map);
                if mk == target_t2_key {
                    return true;
                }
                let a = mk.strip_prefix("gemini-").unwrap_or(&mk);
                let b = target_t2_key.strip_prefix("gemini-").unwrap_or(&target_t2_key);
                return !a.is_empty() && a == b;
            }
            false
        };

        let primary_ms = inp.model_stats.iter().find(|&m| is_same_target_model(m));
        let primary_degraded = primary_ms.is_some_and(is_degraded);
        let elapsed_since_err = if inp.now_ts > 0.0 && inp.last_t2_error_ts > 0.0 {
            inp.now_ts - inp.last_t2_error_ts
        } else {
            0.0
        };

        let mut err_parts: Vec<String> = Vec::new();
        if eff_503 > 0 {
            err_parts.push(format!("{eff_503} 次 503"));
        }
        if server_timeout_count > 0 {
            err_parts.push(format!("{server_timeout_count} 次流超时"));
        }
        let err_desc = if err_parts.is_empty() {
            "限流事件".to_string()
        } else {
            err_parts.join(" / ")
        };

        let pure_timeout_no_503 = eff_503 == 0 && server_timeout_count >= 2;
        if let Some(pms) = primary_ms.filter(|&m| {
            pure_timeout_no_503
                && !is_degraded(m)
                && m.main_fast_healthy_post_steps >= 3
                && elapsed_since_err >= 180.0
        }) {
            let rep = eff_rep_ttft(pms);
            let ttft_desc = match rep {
                Some(r) => format!("，TTFT 中位 {r:.1}s"),
                None => String::new(),
            };
            t2_recovered_info = format!(
                "前序 {err_desc} 已平复（{} 事后连跑 {} 步快回正常{ttft_desc}）",
                pms.model, pms.main_fast_healthy_post_steps
            );
        } else if let Some(pms) = primary_ms.filter(|&m| is_healthy_main_recovery(m, false)) {
            let rep = eff_rep_ttft(pms);
            let cal_tag = if pms.main_large_ctx_calibrated {
                "(大上下文校准)"
            } else {
                ""
            };
            let ttft_desc = match rep {
                Some(r) => format!("，TTFT 中位 {r:.1}s{cal_tag}"),
                None => String::new(),
            };
            let p_steps = pms.main_steps_after_last_t2;
            let unexempt_n = unexempt_ttft_steps(pms);
            if p_steps >= 6 && elapsed_since_err >= 600.0 && unexempt_n >= 2 {
                t2_recovered_info = format!(
                    "前序 {err_desc} 已平复（{} 事后连跑 {p_steps} 步正常{ttft_desc}）",
                    pms.model
                );
            } else {
                t2_recovering_warn = format!(
                    "前序 {err_desc}，{} 事后已连跑 {p_steps} 步正常{ttft_desc}",
                    pms.model
                );
            }
        } else if let Some(pms) = primary_ms.filter(|&m| {
            pure_timeout_no_503 && !is_degraded(m) && m.main_fast_healthy_post_steps >= 1
        }) {
            let lat_desc = pms
                .main_ttft_after_last_t2_latest
                .or(pms.main_ttft_after_last_t2_median)
                .map(|r| format!("TTFT {r:.1}s"))
                .unwrap_or_else(|| "响应正常".to_string());
            t2_recovering_warn = format!(
                "前序 {err_desc}，{} 最新 1 步 {lat_desc}，待再跑 1 步确认恢复",
                pms.model
            );
        } else if let Some(pms) = primary_ms.filter(|&m| is_healthy_main_recovery(m, true)) {
            let p_steps = pms.main_steps_after_last_t2;
            if pms.main_media_exempt_post_steps >= 2 {
                t2_recovering_warn = format!(
                    "前序 {err_desc}，{} 事后已连跑 {p_steps} 步多图满速正常（待常规步验真）",
                    pms.model
                );
            } else {
                t2_recovering_warn = format!(
                    "前序 {err_desc}，{} 事后已连跑 {p_steps} 步（待 TTFT 采样验真）",
                    pms.model
                );
            }
        } else if !primary_degraded {
            // Only allow a non-lightweight main-conversation peer model to soften T2 -> WARN (never T0)
            let best_peer = inp
                .model_stats
                .iter()
                .enumerate()
                .filter(|&(_, m)| {
                    !is_same_target_model(m)
                        && (affected_is_light || !is_light_immune_model(&m.model))
                        && is_healthy_main_recovery(m, false)
                })
                .max_by_key(|&(idx, m)| (m.main_steps_after_last_t2, std::cmp::Reverse(idx)))
                .map(|(_, m)| m);

            if let Some(peer) = best_peer {
                let rep = eff_rep_ttft(peer);
                let cal_tag = if peer.main_large_ctx_calibrated {
                    "(大上下文校准)"
                } else {
                    ""
                };
                let ttft_desc = match rep {
                    Some(r) => format!("，TTFT 中位 {r:.1}s{cal_tag}"),
                    None => String::new(),
                };
                t2_recovering_warn = format!(
                    "前序 {err_desc}，另一主模型 {} 已连跑 {} 步可用{ttft_desc}",
                    peer.model, peer.main_steps_after_last_t2
                );
            } else {
                t2_active = true;
            }
        } else {
            t2_active = true;
        }
    }

    if t2_active {
        let extra = primary
            .and_then(|p| p.ttft_sec)
            .map(|t| format!("（TTFT {t:.1}s）"))
            .unwrap_or_default();
        return build_out(
            "red",
            "T2",
            format!("T2 限流黑洞{hist_head_tag} · {}", inp.active_model),
            format!(
                "{hist_prefix}{scope_win_txt}触发 {eff_503} 次 503 / {server_timeout_count} 次流超时，事后未恢复稳定响应{extra}"
            ),
            String::new(),
        );
    }

    let t2_note_passthrough = if !t2_recovering_warn.is_empty() {
        t2_recovering_warn.clone()
    } else {
        t2_recovered_info.clone()
    };

    // 3. T1 consecutive miss
    if max_consec_miss >= T1_CONSEC_MISS_THRESHOLD {
        let sub_t1 = if is_historical && !cache_culprit_summary.is_empty() {
            format!(
                "{hist_prefix}会话 {cache_culprit_summary} 曾连续 {max_consec_miss} 步异常掉缓存，建议检查账号或切回主力号"
            )
        } else {
            format!(
                "{hist_prefix}活跃会话已连续 {max_consec_miss} 步异常掉缓存，建议检查账号或切回主力号"
            )
        };
        return build_out(
            "red",
            "T1",
            format!("T1 连续掉缓存{hist_head_tag} · {}", inp.active_model),
            sub_t1,
            t2_note_passthrough,
        );
    }

    // 4. T1 severe frequent miss
    if let Some(sfm) = severe_frequent_miss_conv {
        let pct = (sfm.recent10_hit_ratio.unwrap_or(0.0) * 100.0).round() as i64;
        let culprit_s = if !cache_culprit_summary.is_empty() {
            cache_culprit_summary.clone()
        } else {
            format_cache_culprit_summary(Some(sfm))
        };
        let sub_freq = if is_historical {
            format!(
                "{hist_prefix}{scope_win_txt}内 {culprit_s} 异常掉缓存 {}/{} 步（有效命中仅 {pct}%），尚未完全恢复健康",
                sfm.abnormal_in_recent10, sfm.cacheable_in_recent10
            )
        } else {
            format!(
                "{hist_prefix}近 10 步异常掉缓存 {}/{} 步（有效命中仅 {pct}%），单步命中未恢复健康",
                sfm.abnormal_in_recent10, sfm.cacheable_in_recent10
            )
        };
        return build_out(
            "red",
            "T1",
            format!("T1 频繁掉缓存{hist_head_tag} · {}", inp.active_model),
            sub_freq,
            t2_note_passthrough,
        );
    }

    // Independent step volume reminder: NEVER overrides T0/WARN/T1/T2/T3 health grade
    let step_note = if inp.daily_steps_alert > 0 && inp.eff_steps >= inp.daily_steps_alert {
        format!(
            " · 提醒：近24h步数 {}/{} 已超保护红线",
            inp.eff_steps, inp.daily_steps_alert
        )
    } else if inp.daily_steps_warn > 0 && inp.eff_steps >= inp.daily_steps_warn {
        format!(
            " · 提醒：近24h步数 {}/{} 接近保护线",
            inp.eff_steps, inp.daily_steps_alert
        )
    } else {
        String::new()
    };

    let prior_warn_txt = match &inp.prior_hist_warning {
        Some((a, b)) => {
            let at = a.trim();
            let bt = b.trim();
            if !bt.is_empty() && !at.is_empty() {
                if bt.contains(at) || matches!(at, "T1" | "T2" | "T3" | "WARN" | "403") {
                    bt.to_string()
                } else {
                    format!("{at}: {bt}")
                }
            } else if !bt.is_empty() {
                bt.to_string()
            } else {
                at.to_string()
            }
        }
        None => String::new(),
    };

    // 5. WARN
    let has_warn = !prior_warn_txt.is_empty()
        || !verify_403_recovering_warn.is_empty()
        || !t2_recovering_warn.is_empty()
        || max_consec_miss >= 2
        || any_single_miss
        || unstable_recovery_conv.is_some()
        || eff_503 == 1
        || server_timeout_count == 1
        || eff_heavy_timeout >= 1
        || eff_proxy_timeout_active >= 1
        || (!is_historical && eff_net_disconnect_timeout >= 1)
        || (inp.proxy_outage_active && !inp.proxy_outage_note.is_empty())
        || any_slow;

    if has_warn {
        let mut reasons: Vec<String> = Vec::new();
        if !prior_warn_txt.is_empty() {
            reasons.push(prior_warn_txt);
        }
        if !verify_403_recovering_warn.is_empty() {
            reasons.push(verify_403_recovering_warn.clone());
        }
        if !t2_recovering_warn.is_empty() {
            reasons.push(t2_recovering_warn.clone());
        }
        if inp.proxy_outage_active
            && !inp.proxy_outage_note.is_empty()
            && eff_proxy_timeout_active >= 1
        {
            reasons.push(format!(
                "{}，伴发 {eff_proxy_timeout_active} 次流超时，建议检查代理节点",
                inp.proxy_outage_note
            ));
        } else if inp.proxy_outage_active && !inp.proxy_outage_note.is_empty() {
            reasons.push(inp.proxy_outage_note.to_string());
        } else if eff_proxy_timeout_active >= 1 {
            reasons.push(format!(
                "代理抖动流超时 ({eff_proxy_timeout_active}次)，非服务端限流，建议检查代理节点"
            ));
        }
        if !is_historical && eff_net_disconnect_timeout >= 1 {
            reasons.push(format!(
                "网络传输断连超时 ({eff_net_disconnect_timeout}次)，非服务端限流，建议检查代理线路"
            ));
        }
        if eff_heavy_timeout >= 1 {
            if !inp.latest_heavy_timeout_summary.trim().is_empty() {
                let hm_p = extract_hm_prefix(inp.latest_heavy_timeout_summary);
                let short_h = inp
                    .latest_heavy_timeout_summary
                    .strip_prefix(&hm_p)
                    .unwrap_or(inp.latest_heavy_timeout_summary)
                    .trim();
                let cnt_s = if eff_heavy_timeout > 1 {
                    format!(" ({eff_heavy_timeout}次)")
                } else {
                    String::new()
                };
                reasons.push(format!("{short_h}{cnt_s}，建议压图或/compact"));
            } else {
                reasons.push(format!(
                    "多图大包上传超时 ({eff_heavy_timeout}次)，建议压图或/compact"
                ));
            }
        }
        if max_consec_miss >= 2 {
            if is_historical && !cache_culprit_summary.is_empty() {
                reasons.push(format!(
                    "{cache_culprit_summary} 曾连续 {max_consec_miss} 步掉缓存(观察中)"
                ));
            } else {
                reasons.push(format!("连续 {max_consec_miss} 步掉缓存(观察中)"));
            }
            if any_single_miss {
                reasons.push("另含单步异常掉缓存".to_string());
            }
        } else if any_single_miss {
            if is_historical && !cache_culprit_summary.is_empty() {
                reasons.push(format!("{cache_culprit_summary} 曾单步异常掉缓存"));
            } else {
                reasons.push("单步异常掉缓存".to_string());
            }
        } else if let Some(u) = unstable_recovery_conv {
            if is_historical {
                let u_culprit = if !cache_culprit_summary.is_empty() {
                    cache_culprit_summary.clone()
                } else {
                    format_cache_culprit_summary(Some(u))
                };
                if downgraded_stale_t1 {
                    reasons.push(format!(
                        "{u_culprit} 曾异常掉缓存 {}/{} 步（后续已恢复健康）",
                        u.abnormal_in_recent10, u.cacheable_in_recent10
                    ));
                } else {
                    reasons.push(format!(
                        "{u_culprit} 曾异常掉缓存 {} 次（观察恢复中）",
                        u.abnormal_in_recent10
                    ));
                }
            } else {
                reasons.push(format!(
                    "近10步 {} 次掉缓存(观察恢复中)",
                    u.abnormal_in_recent10
                ));
            }
        }
        if any_slow {
            reasons.push("疑似暗限速".to_string());
        }
        if eff_503 == 1 && t2_recovering_warn.is_empty() {
            reasons.push("偶发 1 次 503".to_string());
        }
        if server_timeout_count == 1 && t2_recovering_warn.is_empty() {
            if !inp.latest_timeout_summary.trim().is_empty() {
                reasons.push(format!("偶发流超时: {}", inp.latest_timeout_summary.trim()));
            } else {
                reasons.push("偶发 1 次流超时".to_string());
            }
        }
        return build_out(
            "orange",
            "WARN",
            format!("留意预警{hist_head_tag} · {}", inp.active_model),
            format!("{hist_prefix}{}{step_note}", reasons.join(" / ")),
            t2_recovering_warn,
        );
    }

    // 6. WAIT (no active conversation sampled yet)
    if primary.is_none() {
        if !inp.custom_empty_acct.trim().is_empty() {
            return build_out(
                "cyan",
                "WAIT",
                format!("历史视角 · {} 暂无记录", inp.custom_empty_acct.trim()),
                format!("{hist_prefix}{scope_win_txt}该账号无可用对话或日志记录{step_note}"),
                String::new(),
            );
        }
        if !inp.switched_acct_label.trim().is_empty() {
            return build_out(
                "cyan",
                "WAIT",
                format!("待采样 · 已切入 {}", inp.switched_acct_label.trim()),
                format!("{hist_prefix}该账号暂无历史与实时采样，前序账号异常已隔离，发出首步后自动定级{step_note}"),
                String::new(),
            );
        }
        return build_out(
            "cyan",
            "WAIT",
            format!("待采样{hist_head_tag} · 暂无会话记录"),
            format!("{hist_prefix}{scope_win_txt}暂无可用采样记录{step_note}"),
            String::new(),
        );
    }

    // 7. T0 (recovered or healthy)
    if !t2_recovered_info.is_empty() {
        return build_out(
            "green",
            "T0",
            format!("T0 健康{hist_head_tag} · {}", inp.active_model),
            format!("{hist_prefix}{t2_recovered_info}{step_note}"),
            t2_recovered_info,
        );
    }

    let sub = if !is_historical && !inp.proxy_outage_note.is_empty() && !inp.proxy_outage_active {
        format!("{hist_prefix}{}{step_note}", inp.proxy_outage_note)
    } else if inp.today_503 > 0 && eff_503 == 0 {
        format!(
            "{hist_prefix}{scope_win_txt}无新异常（该号今日历史 {} 条 503 已衰减）{step_note}",
            inp.today_503
        )
    } else {
        format!("{hist_prefix}{scope_win_txt}缓存与底层日志均健康{step_note}")
    };
    build_out(
        "green",
        "T0",
        format!("T0 健康{hist_head_tag} · {}", inp.active_model),
        sub,
        String::new(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn healthy_main_conv(cid: &str, now_ts: f64) -> ConversationSummary {
        ConversationSummary {
            conversation_id: cid.to_string(),
            short_id: cid.chars().take(6).collect(),
            model: "Neon XHigh".to_string(),
            model_raw: "gemini-4-neon-xhigh".to_string(),
            is_subagent: false,
            latest_timestamp: now_ts - 15.0,
            cacheable_in_recent10: 5,
            recent10_hit_ratio: Some(1.0),
            recent_steps: vec![
                StepRecord {
                    step_index: 1,
                    timestamp: now_ts - 60.0,
                    classification: "hit".into(),
                    reason: "cached".into(),
                    ..Default::default()
                },
                StepRecord {
                    step_index: 2,
                    timestamp: now_ts - 15.0,
                    classification: "hit".into(),
                    reason: "cached".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn base_health_input<'a>(
        now_ts: f64,
        convs: &'a [ConversationSummary],
        stats: &'a [ModelPerfStats],
    ) -> HealthEvalInput<'a> {
        HealthEvalInput {
            now_ts,
            is_online: true,
            hub_pid_alive: true,
            has_live_transcript: true,
            is_custom_account_view: false,
            is_historical_rating: false,
            is_all_accounts_mixed: false,
            historical_tag: "",
            history_range: "30m",
            active_model: "Neon XHigh",
            active_convs: convs,
            model_stats: stats,
            recent_503: 0,
            recent_timeout: 0,
            heavy_media_timeout_recent: 0,
            proxy_outage_timeout_recent: 0,
            proxy_outage_timeout_active_count: None,
            network_disconnect_timeout_recent: 0,
            unverified_timeout_recent: 0,
            recent_403: 0,
            recent_verify_403: 0,
            post_verify_403_main_steps: 0,
            today_503: 0,
            custom_empty_acct: "",
            switched_acct_label: "",
            latest_heavy_timeout_summary: "",
            latest_timeout_summary: "",
            proxy_outage_active: false,
            proxy_outage_note: "",
            last_t2_error_ts: 0.0,
            last_t2_error_model: "",
            eff_steps: 200,
            daily_steps_warn: 960,
            daily_steps_alert: 1200,
            cfg_slow_tps: 40.0,
            cfg_slow_ttft: 45.0,
            prior_hist_warning: None,
            enum_map: None,
        }
    }

    #[test]
    fn health_grades_t0_warn_t1_t2_t3_and_step_decoupling() {
        let now_ts = 1_700_000_000.0;
        let main_ok = vec![healthy_main_conv("main1111", now_ts)];

        // T0 even when steps exceed alert threshold (steps are independent volume reminder)
        let mut inp = base_health_input(now_ts, &main_ok, &[]);
        inp.eff_steps = 1500;
        let out = evaluate_health(&inp);
        assert_eq!(out.grade, "T0");
        assert_eq!(out.level, "green");
        assert!(out.sub_headline.contains("已超保护红线"));

        // WARN on single 503
        let mut inp_w = base_health_input(now_ts, &main_ok, &[]);
        inp_w.recent_503 = 1;
        let out_w = evaluate_health(&inp_w);
        assert_eq!(out_w.grade, "WARN");
        assert_eq!(out_w.level, "orange");

        // T1 on 3 consecutive misses
        let mut t1_conv = healthy_main_conv("t1conv99", now_ts);
        t1_conv.consec_miss = 3;
        let t1_convs = vec![t1_conv];
        let inp_t1 = base_health_input(now_ts, &t1_convs, &[]);
        assert_eq!(evaluate_health(&inp_t1).grade, "T1");

        // T2 on >=2 server 503/timeouts without recovery
        let mut inp_t2 = base_health_input(now_ts, &main_ok, &[]);
        inp_t2.recent_503 = 2;
        inp_t2.last_t2_error_ts = now_ts - 60.0;
        assert_eq!(evaluate_health(&inp_t2).grade, "T2");

        // T3 on 403 outranks T2
        let mut inp_t3 = base_health_input(now_ts, &main_ok, &[]);
        inp_t3.recent_403 = 1;
        inp_t3.recent_503 = 5;
        assert_eq!(evaluate_health(&inp_t3).grade, "T3");

        // Isolated Verify-your-account 403 WITHOUT enough post main steps stays red T3 (labeled 账号核验)
        let mut inp_v_unrec = base_health_input(now_ts, &main_ok, &[]);
        inp_v_unrec.recent_403 = 1;
        inp_v_unrec.recent_verify_403 = 1;
        inp_v_unrec.post_verify_403_main_steps = 2;
        let out_v_unrec = evaluate_health(&inp_v_unrec);
        assert_eq!(out_v_unrec.grade, "T3");
        assert!(out_v_unrec.headline.contains("T3 账号核验"));
        assert!(out_v_unrec.sub_headline.contains("Verify your account"));

        // Isolated Verify-your-account 403 WITH >=3 post main steps softens to orange WARN
        let mut inp_v_rec = base_health_input(now_ts, &main_ok, &[]);
        inp_v_rec.recent_403 = 1;
        inp_v_rec.recent_verify_403 = 1;
        inp_v_rec.post_verify_403_main_steps = 10;
        let out_v_rec = evaluate_health(&inp_v_rec);
        assert_eq!(out_v_rec.grade, "WARN");
        assert_eq!(out_v_rec.level, "orange");
        assert!(out_v_rec.sub_headline.contains("偶发 1 次 403 账号核验"));
        assert!(out_v_rec.sub_headline.contains("10 步"));

        // Repeated (>=2) Verify-your-account 403 stays red T3 even with post main steps
        let mut inp_v_rep = base_health_input(now_ts, &main_ok, &[]);
        inp_v_rep.recent_403 = 2;
        inp_v_rep.recent_verify_403 = 2;
        inp_v_rep.post_verify_403_main_steps = 20;
        let out_v_rep = evaluate_health(&inp_v_rep);
        assert_eq!(out_v_rep.grade, "T3");
        assert!(out_v_rep.headline.contains("T3 账号核验"));

        // Mixed 1 hard ban 403 + 1 verify 403 MUST remain red T3 封禁告警
        let mut inp_v_mix = base_health_input(now_ts, &main_ok, &[]);
        inp_v_mix.recent_403 = 2;
        inp_v_mix.recent_verify_403 = 1;
        inp_v_mix.post_verify_403_main_steps = 50;
        let out_v_mix = evaluate_health(&inp_v_mix);
        assert_eq!(out_v_mix.grade, "T3");
        assert!(out_v_mix.headline.contains("T3 封禁告警"));
    }

    #[test]
    fn light_immune_model_never_whitewashes_flagship_t2() {
        let now_ts = 1_700_000_000.0;
        let main_ok = vec![healthy_main_conv("main1111", now_ts)];
        let stats = vec![ModelPerfStats {
            model: "Hydrogen XH".to_string(),
            step_count: 10,
            hit_count: 10,
            main_steps_after_last_t2: 8,
            main_ttft_after_last_t2_median: Some(3.2),
            main_ttft_after_last_t2_latest: Some(3.0),
            main_unexempt_ttft_steps_after_last_t2: 8,
            ..Default::default()
        }];
        let mut inp = base_health_input(now_ts, &main_ok, &stats);
        inp.active_model = "Neon XHigh";
        inp.last_t2_error_model = "Neon XHigh";
        inp.recent_503 = 3;
        inp.last_t2_error_ts = now_ts - 700.0;
        let out = evaluate_health(&inp);
        assert_eq!(out.grade, "T2");
    }

    #[test]
    fn subagent_single_miss_denoised_when_mains_fully_healthy() {
        let now_ts = 1_700_000_000.0;
        let main_ok = healthy_main_conv("main1111", now_ts);
        let sub_miss = ConversationSummary {
            conversation_id: "sub11111".to_string(),
            short_id: "sub111".to_string(),
            is_subagent: true,
            single_miss: true,
            consec_miss: 1,
            abnormal_in_recent10: 1,
            cacheable_in_recent10: 3,
            last_abnormal_ts: now_ts - 30.0,
            latest_timestamp: now_ts - 30.0,
            ..Default::default()
        };
        let convs = vec![main_ok, sub_miss];
        let inp = base_health_input(now_ts, &convs, &[]);
        assert_eq!(evaluate_health(&inp).grade, "T0");
    }

    #[test]
    fn annotates_heavy_media_timeout_via_stage2_user_input() {
        let mut evs = vec![LogEvent {
            timestamp: 2000.0,
            category: "timeout".into(),
            summary: "[10:00:00] 流超时 (10m)".into(),
            event_key: "log:timeout:2000:abcd".into(),
            duration_sec: Some(600.0),
            ..Default::default()
        }];
        let sources = vec![ConvErrorMatchSource {
            cid: "abcdef123456".into(),
            title: "测试多图上传排查对话".into(),
            is_subagent: false,
            model: "gemini-4-neon-xhigh".into(),
            step_models: vec![(1400.0, "gemini-4-neon-xhigh".into())],
            error_events: vec![],
            user_input_snaps: vec![(1405.0, 12, 8 * 1024 * 1024, 180_000)],
        }];
        let tailer = LanguageServerLogTailer::new(PathBuf::from("nonexistent_test.log"));
        annotate_log_events_with_conversations(&mut evs, &sources, &tailer, 0.0, None, None);
        assert!(evs[0].is_heavy_media_timeout);
        assert_eq!(evs[0].culprit_cid, "abcdef123456");
        assert_eq!(evs[0].model, "Neon XHigh");
        assert!(evs[0].summary.contains("多模态上传超时"));
        assert!(evs[0].summary.contains("测试多图上传排查对话"));
    }

    #[test]
    fn smoothed_tps_stops_on_family_switch_and_speed_window_catches_sustained_slow() {
        let steps = vec![
            StepRecord {
                model: "gemini-4-hydrogen-xhigh".into(),
                total_tokens: 100_000,
                ..Default::default()
            },
            StepRecord {
                model: "gemini-4-neon-xhigh".into(),
                total_tokens: 100_000,
                ..Default::default()
            },
            StepRecord {
                model: "gemini-4-neon-xhigh".into(),
                total_tokens: 105_000,
                ..Default::default()
            },
        ];
        let g0 = GenMetrics {
            output_tokens: 1000,
            streaming_sec: Some(4.0),
            tps: Some(250.0),
            ttft_sec: Some(2.0),
            model_label: "gemini-4-hydrogen-xhigh".into(),
            ..Default::default()
        };
        let g1 = GenMetrics {
            output_tokens: 600,
            streaming_sec: Some(20.0),
            tps: Some(30.0),
            ttft_sec: Some(5.0),
            model_label: "gemini-4-neon-xhigh".into(),
            ..Default::default()
        };
        let g2 = GenMetrics {
            output_tokens: 600,
            streaming_sec: Some(24.0),
            tps: Some(25.0),
            ttft_sec: Some(5.0),
            model_label: "gemini-4-neon-xhigh".into(),
            ..Default::default()
        };
        let aligned = vec![Some(&g0), Some(&g1), Some(&g2)];
        let smoothed = compute_smoothed_conv_tps(&steps, &aligned, None).unwrap();
        // Only g1 + g2 (1200 / 44s ≈ 27.27), never polluted by Hydrogen 250 t/s
        assert!(smoothed < 30.0);

        let (st, sustained, _, _, _, _) =
            evaluate_conv_speed_window(&steps, &aligned, 512_000, 40.0, 45.0, None);
        assert_eq!(st, "slow");
        assert!(sustained);
    }

    #[test]
    fn v812_short_step_cannot_whitewash_slow_tps_and_empty_error_msg_no_upgrade() {
        // 1. Two sustained slow steps followed by a tiny short-output fast blip (<500 tok / <1.5s)
        //    must NOT whitewash `sustained_slow`!
        let steps = vec![
            StepRecord { model: "gemini-4-neon-xhigh".into(), total_tokens: 100_000, ..Default::default() },
            StepRecord { model: "gemini-4-neon-xhigh".into(), total_tokens: 101_000, ..Default::default() },
            StepRecord { model: "gemini-4-neon-xhigh".into(), total_tokens: 102_000, ..Default::default() },
        ];
        let g0 = GenMetrics { output_tokens: 700, streaming_sec: Some(25.0), tps: Some(28.0), ttft_sec: Some(5.0), model_label: "gemini-4-neon-xhigh".into(), ..Default::default() };
        let g1 = GenMetrics { output_tokens: 700, streaming_sec: Some(28.0), tps: Some(25.0), ttft_sec: Some(5.0), model_label: "gemini-4-neon-xhigh".into(), ..Default::default() };
        let g2_tiny = GenMetrics { output_tokens: 120, streaming_sec: Some(0.6), tps: Some(200.0), ttft_sec: Some(2.0), model_label: "gemini-4-neon-xhigh".into(), ..Default::default() };
        let aligned = vec![Some(&g0), Some(&g1), Some(&g2_tiny)];
        let (st, sustained, _, _, _, _) =
            evaluate_conv_speed_window(&steps, &aligned, 512_000, 40.0, 45.0, None);
        assert_eq!(st, "slow");
        assert!(sustained, "short fast step (<500 tok / <1.5s) must not whitewash sustained slow TPS");

        // 2. Stage 1 empty ERROR_MESSAGE preview must NOT upgrade an unverified timeout into
        //    InferenceServer and must NOT downgrade it into heavy_media_timeout
        let mut evs = vec![LogEvent {
            timestamp: 2000.0,
            category: "timeout".to_string(),
            summary: "stream timeout".to_string(),
            duration_sec: Some(90.0),
            event_key: "to_empty_err".to_string(),
            timeout_kind: TimeoutKind::UnverifiedSource as u8,
            ..Default::default()
        }];
        let sources = vec![ConvErrorMatchSource {
            cid: "c_empty_123456".to_string(),
            title: "空报错测试".to_string(),
            is_subagent: false,
            model: "gemini-4-neon-xhigh".to_string(),
            step_models: vec![(1900.0, "gemini-4-neon-xhigh".to_string())],
            error_events: vec![(1999.0, String::new(), 12, 8 * 1024 * 1024, 200_000)],
            user_input_snaps: vec![],
        }];
        let tailer = LanguageServerLogTailer::new(PathBuf::from("nonexistent_test_empty.log"));
        annotate_log_events_with_conversations(&mut evs, &sources, &tailer, 0.0, None, None);
        assert_eq!(evs[0].timeout_kind, TimeoutKind::UnverifiedSource as u8);
        assert!(!evs[0].is_stage1_bound);
        assert!(!evs[0].is_heavy_media_timeout);
    }
}
