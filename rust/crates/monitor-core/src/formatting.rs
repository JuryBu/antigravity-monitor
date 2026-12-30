//! Formatting utilities, email masking, model family/thresholds, TTFT allowance, freshness, pbtxt titles.
//! 1:1 with `core/monitor/formatting.py`.

use crate::constants::{
    duration_token_re, email_re, FRESHNESS_RESCUE_WINDOW_SEC, MODEL_ENUM_FALLBACK_MAP,
    MODEL_SHORT_MAP, T1_CONSEC_MISS_THRESHOLD,
};
use crate::models::{GenMetrics, ModelSpeedThresholds, StepRecord};
use chrono::{DateTime, Local, TimeZone, Utc};
use std::collections::HashMap;

pub fn round_n(val: f64, decimals: i32) -> f64 {
    let f = 10_f64.powi(decimals);
    (val * f).round_ties_even() / f
}

pub fn max_plausible_tps_for_model(model_label: &str) -> f64 {
    let low = model_label.to_ascii_lowercase();
    if low.contains("carbon") || low.contains("m427") || low.contains("m437") || low.contains("m438")
    {
        return 320.0;
    }
    if low.contains("hydrogen")
        || low.contains("flash")
        || low.contains("m525")
        || low.contains("m526")
        || low.contains("m527")
        || low.contains("m528")
        || low.contains("m530")
        || low.contains("m318")
        || low.contains("m319")
        || low.contains("m320")
    {
        return 650.0;
    }
    if low.contains("helium")
        || low.contains("m556")
        || low.contains("m557")
        || low.contains("m558")
        || low.contains("m559")
    {
        return 550.0;
    }
    420.0
}

pub fn compute_clean_step_tps(
    output_tokens: i64,
    streaming_sec: Option<f64>,
    retry_error: &str,
    model_label: &str,
) -> Option<f64> {
    if !retry_error.trim().is_empty() {
        return None;
    }
    let strm = streaming_sec?;
    if !strm.is_finite() || strm < 0.50 || output_tokens < 30 {
        return None;
    }
    let tps = (output_tokens as f64) / strm;
    if !tps.is_finite() || tps <= 0.0 || tps > max_plausible_tps_for_model(model_label) {
        return None;
    }
    Some(tps)
}

pub fn compute_weighted_avg_tps(samples: &[(Option<f64>, Option<f64>, i64)]) -> Option<f64> {
    let mut w_out: i64 = 0;
    let mut w_strm: f64 = 0.0;
    let mut valid = Vec::new();
    for &(tps_opt, strm_opt, out_val) in samples {
        let Some(tf) = tps_opt else { continue };
        if !tf.is_finite() || tf <= 0.0 {
            continue;
        }
        valid.push(tf);
        if let Some(sf) = strm_opt {
            if sf.is_finite() && sf >= 0.5 && out_val > 0 {
                w_out += out_val;
                w_strm += sf;
            }
        }
    }
    if w_strm >= 0.5 && w_out > 0 {
        let res = (w_out as f64) / w_strm;
        if res.is_finite() && res > 0.0 {
            return Some(res);
        }
    }
    if valid.is_empty() {
        None
    } else {
        Some(valid.iter().sum::<f64>() / (valid.len() as f64))
    }
}

// ---------------------------------------------------------------------------
// Robust recent-window average speed (single source of truth for "平均速度").
// 1:1 with `core/monitor/formatting.py::compute_robust_avg_tps`; golden vectors in
// `tests/fixtures/tps_robust_golden.json`.
// ---------------------------------------------------------------------------

/// Steps considered by the default per-conversation estimator.
pub const ROBUST_TPS_WINDOW_STEPS: usize = 10;
/// Look-back span used only when the default window holds too few strong samples.
pub const ROBUST_TPS_LOOKBACK_STEPS: usize = 20;
const ROBUST_TPS_MIN_STRONG: usize = 3;
const RT_CAP: usize = 32;
const RT_STRONG_MIN_OUT: i64 = 64;
const RT_STRONG_MIN_STRM: f64 = 1.0;
const RT_WEAK_MIN_OUT: i64 = 30;
const RT_WEAK_MIN_STRM: f64 = 0.5;
const RT_BURST_RATIO: f64 = 1.6;
const RT_BURST_MAX_STRM: f64 = 2.5;
const RT_STALL_RATIO: f64 = 0.4;
const RT_STALL_MAX_OUT: i64 = 200;
const RT_SHIFT_LOW: f64 = 0.75;
const RT_SHIFT_HIGH: f64 = 1.33;
const RT_WEIGHT_CAP_RATIO: f64 = 3.0;

/// One generation step as seen by the speed estimator (`tps` must already be the clean,
/// ceiling-checked value from `resolve_gen_clean_tps`; `None` marks a non-measurable step).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TpsStepSample {
    pub tps: Option<f64>,
    pub streaming_sec: Option<f64>,
    pub output_tokens: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RobustTpsStats {
    /// Weight-capped, trimmed duration-weighted mean (tok/s).
    pub value: Option<f64>,
    /// Samples that survived filtering and entered the final estimate.
    pub samples: usize,
    /// Robust dispersion `MAD / median * 100` (needs >= 3 samples).
    pub spread_pct: Option<f64>,
    /// The latest samples formed a new speed level and older ones were dropped.
    pub regime_shift: bool,
    /// Only weak (short) samples were available; low confidence.
    pub weak: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct RtSlot {
    tps: f64,
    strm: f64,
    out: i64,
}

fn rt_max_tps(family_max_tps: f64) -> f64 {
    if family_max_tps.is_finite() && family_max_tps > 0.0 {
        family_max_tps
    } else {
        f64::INFINITY
    }
}

fn rt_eligible(s: &TpsStepSample, max_tps: f64, min_out: i64, min_strm: f64) -> Option<RtSlot> {
    let tps = s.tps?;
    let strm = s.streaming_sec?;
    if !tps.is_finite()
        || tps <= 0.0
        || tps > max_tps
        || !strm.is_finite()
        || strm < min_strm
        || s.output_tokens < min_out
    {
        return None;
    }
    Some(RtSlot {
        tps,
        strm,
        out: s.output_tokens,
    })
}

fn rt_median(vals: &mut [f64]) -> f64 {
    vals.sort_by(f64::total_cmp);
    let n = vals.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        vals[n / 2]
    } else {
        (vals[n / 2 - 1] + vals[n / 2]) * 0.5
    }
}

fn rt_median_tps(slots: &[RtSlot], scratch: &mut [f64]) -> f64 {
    let n = slots.len();
    for (i, s) in slots.iter().enumerate() {
        scratch[i] = s.tps;
    }
    rt_median(&mut scratch[..n])
}

fn rt_is_outlier(s: &RtSlot, median_tps: f64) -> bool {
    let burst = s.tps > RT_BURST_RATIO * median_tps && s.strm < RT_BURST_MAX_STRM;
    let stall = s.tps < RT_STALL_RATIO * median_tps && s.out < RT_STALL_MAX_OUT;
    burst || stall
}

/// Collect up to `limit` eligible samples from the trailing `span` steps (newest first), returned
/// in chronological order.
fn rt_collect_tail(
    samples: &[TpsStepSample],
    span: usize,
    limit: usize,
    max_tps: f64,
    min_out: i64,
    min_strm: f64,
    out: &mut [RtSlot; RT_CAP],
) -> usize {
    let start = samples.len().saturating_sub(span);
    let limit = limit.min(RT_CAP);
    let mut n = 0usize;
    for s in samples[start..].iter().rev() {
        if n >= limit {
            break;
        }
        if let Some(slot) = rt_eligible(s, max_tps, min_out, min_strm) {
            out[n] = slot;
            n += 1;
        }
    }
    out[..n].reverse();
    n
}

/// Shared estimator over a chronological eligible set (in-place, no allocation).
fn rt_estimate(
    slots: &mut [RtSlot],
    scratch: &mut [f64],
    allow_regime: bool,
    weak: bool,
) -> RobustTpsStats {
    let mut n = slots.len();
    if n == 0 {
        return RobustTpsStats::default();
    }

    // 1. Regime shift (checked BEFORE outlier pruning so a genuine 3-step fast/slow regime is not
    // misclassified as 3 independent bursts): latest 3 samples sit on one side of the older median
    // AND are internally consistent (max/min <= 2.0).
    let mut regime_shift = false;
    if allow_regime && n >= 6 {
        let m_old = rt_median_tps(&slots[..n - 3], scratch);
        let lo = RT_SHIFT_LOW * m_old;
        let hi = RT_SHIFT_HIGH * m_old;
        let tail = &slots[n - 3..n];
        let all_low = tail.iter().all(|s| s.tps < lo);
        let all_high = tail.iter().all(|s| s.tps > hi);
        let t_min = tail.iter().map(|s| s.tps).fold(f64::INFINITY, f64::min);
        let t_max = tail.iter().map(|s| s.tps).fold(0.0_f64, f64::max);
        let tail_consistent = t_min > 0.0 && (t_max / t_min) <= 2.0;
        if (all_low || all_high) && tail_consistent {
            let mut start = n - 3;
            while start > 0 {
                let t = slots[start - 1].tps;
                if (all_low && t < lo) || (all_high && t > hi) {
                    start -= 1;
                } else {
                    break;
                }
            }
            slots.copy_within(start..n, 0);
            n -= start;
            regime_shift = true;
        }
    }

    // 2. Relative burst / stall guard (whole tool-call chunks, tiny stalled replies).
    if n >= 4 {
        let m = rt_median_tps(&slots[..n], scratch);
        let kept = slots[..n].iter().filter(|s| !rt_is_outlier(s, m)).count();
        if kept >= 2 {
            let mut w = 0usize;
            for r in 0..n {
                let s = slots[r];
                if !rt_is_outlier(&s, m) {
                    slots[w] = s;
                    w += 1;
                }
            }
            n = w;
        }
    }

    // 3. Trim one fastest (latest on ties) and one slowest (earliest on ties) sample.
    if n >= 6 {
        let mut imin = 0usize;
        let mut imax = 0usize;
        for i in 1..n {
            if slots[i].tps < slots[imin].tps {
                imin = i;
            }
            if slots[i].tps >= slots[imax].tps {
                imax = i;
            }
        }
        let mut w = 0usize;
        for r in 0..n {
            if r != imin && r != imax {
                slots[w] = slots[r];
                w += 1;
            }
        }
        n = w;
    }

    // 4. Duration-weighted mean with per-sample weight capped at 3x the median duration.
    for i in 0..n {
        scratch[i] = slots[i].strm;
    }
    let med_strm = rt_median(&mut scratch[..n]);
    let cap = RT_WEIGHT_CAP_RATIO * med_strm;
    let mut sw = 0.0f64;
    let mut swt = 0.0f64;
    for s in &slots[..n] {
        let w = s.strm.min(cap);
        sw += w;
        swt += w * s.tps;
    }
    let value = if sw > 0.0 {
        let v = swt / sw;
        if v.is_finite() && v > 0.0 {
            Some(v)
        } else {
            None
        }
    } else {
        None
    };

    let spread_pct = if n >= 3 {
        let med_t = rt_median_tps(&slots[..n], scratch);
        for i in 0..n {
            scratch[i] = (slots[i].tps - med_t).abs();
        }
        let mad = rt_median(&mut scratch[..n]);
        if med_t > 0.0 {
            Some(mad / med_t * 100.0)
        } else {
            None
        }
    } else {
        None
    };

    RobustTpsStats {
        value,
        samples: n,
        spread_pct,
        regime_shift,
        weak,
    }
}

/// Low-variance recent average speed over the trailing 10 steps (chronological input, one entry
/// per step, already restricted to the latest model family by the caller).
///
/// Strong samples need `>= 64` output tokens and `>= 1.0s` streaming; the window extends to 20
/// steps only when fewer than 3 strong samples exist, and weak `30 tok / 0.5s` samples are a last
/// resort (`weak = true`). Zero heap allocation.
pub fn compute_robust_avg_tps(samples: &[TpsStepSample], family_max_tps: f64) -> RobustTpsStats {
    let max_tps = rt_max_tps(family_max_tps);
    let mut buf = [RtSlot::default(); RT_CAP];
    let mut scratch = [0.0f64; RT_CAP];
    let win = ROBUST_TPS_WINDOW_STEPS;
    let mut n = rt_collect_tail(
        samples,
        win,
        win,
        max_tps,
        RT_STRONG_MIN_OUT,
        RT_STRONG_MIN_STRM,
        &mut buf,
    );
    if n < ROBUST_TPS_MIN_STRONG {
        let mut ext = [RtSlot::default(); RT_CAP];
        let n2 = rt_collect_tail(
            samples,
            ROBUST_TPS_LOOKBACK_STEPS,
            win,
            max_tps,
            RT_STRONG_MIN_OUT,
            RT_STRONG_MIN_STRM,
            &mut ext,
        );
        if n2 > n {
            buf = ext;
            n = n2;
        }
    }
    let mut weak = false;
    if n == 0 {
        n = rt_collect_tail(
            samples,
            ROBUST_TPS_LOOKBACK_STEPS,
            win,
            max_tps,
            RT_WEAK_MIN_OUT,
            RT_WEAK_MIN_STRM,
            &mut buf,
        );
        weak = n > 0;
    }
    rt_estimate(&mut buf[..n], &mut scratch[..n], true, weak)
}

/// Scope-wide average speed (detail window ranges, pooled per-model rows): same filters, trim
/// and weight cap as `compute_robust_avg_tps`, over every eligible sample, without regime
/// truncation. Callers bound the input (e.g. latest 30 pooled samples).
pub fn compute_scope_avg_tps(samples: &[TpsStepSample], family_max_tps: f64) -> RobustTpsStats {
    let max_tps = rt_max_tps(family_max_tps);
    let mut slots: Vec<RtSlot> = samples
        .iter()
        .filter_map(|s| rt_eligible(s, max_tps, RT_STRONG_MIN_OUT, RT_STRONG_MIN_STRM))
        .collect();
    let mut weak = false;
    if slots.is_empty() {
        slots = samples
            .iter()
            .filter_map(|s| rt_eligible(s, max_tps, RT_WEAK_MIN_OUT, RT_WEAK_MIN_STRM))
            .collect();
        weak = !slots.is_empty();
    }
    let mut scratch = vec![0.0f64; slots.len()];
    rt_estimate(&mut slots, &mut scratch, false, weak)
}

/// Token-weighted cache hit percentage over cacheable steps only (`hit` + `abnormal_miss`):
/// `sum(cache_read) / sum(request_tokens) * 100`. Expected-cold steps are excluded so a compact /
/// first turn never drags the average. Returns `(pct, cacheable_step_count)`; `pct` is `None`
/// when no cacheable step exists (caller shows the cold badge instead).
pub fn compute_cacheable_hit_avg<'a, I>(steps: I) -> (Option<f64>, usize)
where
    I: IntoIterator<Item = &'a StepRecord>,
{
    let mut cr_sum: i64 = 0;
    let mut tot_sum: i64 = 0;
    let mut n = 0usize;
    for s in steps {
        if s.classification != "hit" && s.classification != "abnormal_miss" {
            continue;
        }
        n += 1;
        let cr = s.cache_read_tokens.max(0);
        let tot = if s.total_tokens > 0 {
            s.total_tokens
        } else {
            cr.saturating_add(s.input_tokens.max(0))
        };
        cr_sum = cr_sum.saturating_add(cr);
        tot_sum = tot_sum.saturating_add(tot.max(0));
    }
    if n == 0 || tot_sum <= 0 {
        return (None, n);
    }
    let pct = ((cr_sum as f64) / (tot_sum as f64) * 100.0).clamp(0.0, 100.0);
    (Some(pct), n)
}

pub fn resolve_gen_clean_tps(
    gen: &GenMetrics,
    resolved_model: &str,
    enum_map: Option<&HashMap<String, String>>,
) -> Option<f64> {
    let raw_tps = gen.tps.filter(|v| v.is_finite() && *v > 0.0);
    let hint = clean_model_hint(resolved_model);
    if hint.is_empty() {
        return raw_tps;
    }
    let resolved_norm = {
        let r = resolve_model_label(hint, enum_map);
        if r.is_empty() {
            hint.to_string()
        } else {
            r
        }
    };
    let resolved_ceil = max_plausible_tps_for_model(&resolved_norm);
    let gen_label = clean_model_hint(&gen.model_label);
    let gen_ceil = max_plausible_tps_for_model(gen_label);

    if let Some(rt) = raw_tps {
        if rt > resolved_ceil {
            return None;
        }
        return Some(rt);
    }
    if resolved_ceil > gen_ceil {
        if let Some(recomp) = compute_clean_step_tps(
            gen.output_tokens,
            gen.streaming_sec,
            &gen.retry_error,
            &resolved_norm,
        ) {
            if recomp > gen_ceil {
                return Some(recomp);
            }
        }
    }
    None
}

pub fn clean_model_hint(raw: &str) -> &str {
    let t = raw.trim();
    if t.is_empty() || t == "未知模型" {
        ""
    } else {
        t
    }
}

pub fn parse_duration_to_sec(raw: &str) -> Option<f64> {
    if raw.is_empty() {
        return None;
    }
    let mut total = 0.0;
    let mut matched = false;
    for cap in duration_token_re().captures_iter(raw) {
        let Ok(val) = cap[1].parse::<f64>() else {
            continue;
        };
        matched = true;
        match cap[2].to_ascii_lowercase().as_str() {
            "h" => total += val * 3600.0,
            "m" => total += val * 60.0,
            "s" => total += val,
            "ms" => total += val / 1000.0,
            _ => {}
        }
    }
    if matched { Some(total) } else { None }
}

/// Lightweight models (Hydrogen / Flash / Helium) are largely immune to flagship throttling and
/// must never whitewash a flagship T2 nor raise single-step cache noise for subagents.
pub fn is_light_immune_model(model_name: &str) -> bool {
    let low = model_name.to_ascii_lowercase();
    low.contains("hydrogen") || low.contains("flash") || low.contains("helium")
}

/// Models whose steps count at the discounted 0.75x weight in the adaptive step limit.
/// Helium is deliberately excluded (1.0x) until quota evidence says otherwise.
pub fn is_step_discount_light_model(model_name: &str) -> bool {
    let low = model_name.to_ascii_lowercase();
    low.contains("hydrogen") || low.contains("flash")
}

pub fn compute_large_ctx_ttft_allowance(context_tokens: i64, max_context_tokens: i64) -> f64 {
    if context_tokens < 300_000 {
        return 0.0;
    }
    let mut eff_ratio = (context_tokens as f64) / 512_000.0;
    if max_context_tokens >= 300_000 {
        eff_ratio = eff_ratio.max((context_tokens as f64) / (max_context_tokens as f64));
    }
    let r_start = 300_000.0 / 512_000.0;
    let r_knee = 360_000.0 / 512_000.0;
    let r_cap = 480_000.0 / 512_000.0;
    if eff_ratio <= r_start {
        return 0.0;
    }
    let val = if eff_ratio <= r_knee {
        10.0 * (eff_ratio - r_start) / (r_knee - r_start)
    } else {
        10.0 + 20.0 * ((eff_ratio - r_knee) / (r_cap - r_knee)).min(1.0)
    };
    round_n(val.clamp(0.0, 30.0), 1)
}

pub fn is_severe_freshness_invalid(reason: &str, consec_miss: usize) -> bool {
    if consec_miss > 0 {
        return consec_miss >= T1_CONSEC_MISS_THRESHOLD;
    }
    if let Some(pos) = reason.find("连掉") {
        let rest = &reason[pos + "连掉".len()..];
        let digits: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(n) = digits.parse::<usize>() {
            return n >= T1_CONSEC_MISS_THRESHOLD;
        }
    }
    false
}

pub fn normalize_tier_norm(raw_tier: &str) -> &'static str {
    let low = raw_tier.trim().to_ascii_lowercase();
    if low.contains("ultra") {
        "ultra"
    } else if low.contains("pro") {
        "pro"
    } else if low.contains("free") {
        "free"
    } else {
        ""
    }
}

pub fn resolve_tier_display(tier_id: &str) -> (&'static str, &'static str) {
    match normalize_tier_norm(tier_id) {
        "ultra" => ("Ultra", "[U]"),
        "pro" => ("Pro", "[P]"),
        "free" => ("Free", "[F]"),
        _ => ("", ""),
    }
}

pub fn resolve_cache_visual_tier(
    classification: &str,
    reason: &str,
    is_compact: bool,
    is_revert: bool,
) -> &'static str {
    if classification == "abnormal_miss" {
        "red"
    } else if (is_compact || reason == "compact_reset") && !is_revert {
        "purple"
    } else if is_revert || classification == "expected_cold" {
        "orange"
    } else {
        "green"
    }
}

pub fn format_freshness_invalid_reason(consec_miss: usize, latest_reason: &str) -> String {
    if consec_miss >= 2 {
        format!("无热缓存 (连掉 {consec_miss} 步)")
    } else if latest_reason == "partial_miss" {
        "本步部分掉缓存".to_string()
    } else {
        "本步 cr=0 无热缓存".to_string()
    }
}

pub const MEDIA_CAT_IMAGE: u8 = 0;
pub const MEDIA_CAT_VIDEO: u8 = 1;
pub const MEDIA_CAT_AUDIO: u8 = 2;
pub const MEDIA_CAT_DOC: u8 = 3;

/// Classify a media attachment into Image / Video / Audio / Doc(Other) using MIME type first,
/// falling back to local file extension.
pub fn classify_media_category(mime_type: &str, uri: &str) -> u8 {
    let m = mime_type.trim().to_ascii_lowercase();
    if m.starts_with("image/") {
        return MEDIA_CAT_IMAGE;
    }
    if m.starts_with("video/") {
        return MEDIA_CAT_VIDEO;
    }
    if m.starts_with("audio/") {
        return MEDIA_CAT_AUDIO;
    }
    if m == "application/pdf"
        || m.contains("document")
        || m.contains("spreadsheet")
        || m.contains("presentation")
        || m.contains("msword")
    {
        return MEDIA_CAT_DOC;
    }
    let clean_uri = uri.split(&['?', '#'][..]).next().unwrap_or(uri).trim();
    if let Some(dot) = clean_uri.rfind('.') {
        let ext = clean_uri[dot + 1..].to_ascii_lowercase();
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "heic" | "heif" | "avif" | "svg"
            | "ico" | "tif" | "tiff" => return MEDIA_CAT_IMAGE,
            "mp4" | "webm" | "mov" | "mkv" | "avi" | "m4v" | "flv" | "wmv" | "ts" => {
                return MEDIA_CAT_VIDEO
            }
            "mp3" | "wav" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "wma" | "amr" => {
                return MEDIA_CAT_AUDIO
            }
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "odp" | "ods" => {
                return MEDIA_CAT_DOC
            }
            _ => {}
        }
    }
    MEDIA_CAT_DOC
}

pub fn format_media_size(num_bytes: u64) -> String {
    if num_bytes >= 1024 * 1024 {
        format!("{:.1}M", (num_bytes as f64) / (1024.0 * 1024.0))
    } else if num_bytes >= 1024 {
        format!("{:.0}K", (num_bytes as f64) / 1024.0)
    } else {
        format!("{num_bytes}B")
    }
}

/// Format compact multimodal tag distinguishing image/video/audio/doc, e.g.:
/// `图8·视4·音3(15.5M)`, `音20(34.1M)`, `图2(2.7M)`, or `附件2(2.0M)` when uncategorized.
pub fn format_media_tag(
    count: i32,
    images: u16,
    videos: u16,
    audios: u16,
    docs: u16,
    bytes: u64,
) -> String {
    if count <= 0 {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if images > 0 {
        parts.push(format!("图{images}"));
    }
    if videos > 0 {
        parts.push(format!("视{videos}"));
    }
    if audios > 0 {
        parts.push(format!("音{audios}"));
    }
    if docs > 0 {
        parts.push(format!("文档{docs}"));
    }
    let label = if parts.is_empty() {
        format!("附件{count}")
    } else {
        parts.join("·")
    };
    format!("{label}({})", format_media_size(bytes))
}

pub fn format_bytes_human(num_bytes: u64) -> String {
    if num_bytes >= 1024_u64.pow(3) {
        format!("{:.2} GiB", (num_bytes as f64) / (1024.0_f64.powi(3)))
    } else if num_bytes >= 1024_u64.pow(2) {
        format!("{:.1} MiB", (num_bytes as f64) / (1024.0_f64.powi(2)))
    } else if num_bytes >= 1024 {
        format!("{:.0} KiB", (num_bytes as f64) / 1024.0)
    } else {
        format!("{num_bytes} B")
    }
}

pub fn mask_identifier(ident: &str) -> String {
    let clean = ident.trim();
    if clean.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = clean.chars().collect();
    match chars.len() {
        1 => "*".to_string(),
        2 => format!("{}***", chars[0]),
        3 => format!("{}{}***", chars[0], chars[1]),
        n => format!("{}{}***{}", chars[0], chars[1], chars[n - 1]),
    }
}

pub fn mask_email(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let re = email_re();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for cap in re.captures_iter(text) {
        let m = cap.get(0).unwrap();
        let start = m.start();
        let preceded_by_star = start > 0 && text.as_bytes()[start - 1] == b'*';
        out.push_str(&text[last..start]);
        let user = &cap[1];
        let domain = &cap[2];
        if preceded_by_star || user.contains("***") {
            out.push_str(m.as_str());
        } else {
            out.push_str(&mask_identifier(user));
            out.push('@');
            out.push_str(domain);
        }
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

pub fn short_email_label(email: &str) -> String {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return "离线".to_string();
    }
    let masked = mask_email(trimmed);
    if let Some((user, _)) = masked.split_once('@') {
        user.to_string()
    } else {
        let id = mask_identifier(&masked);
        if id.is_empty() { "离线".to_string() } else { id }
    }
}

/// Mask emails, OS usernames, and absolute home/profile paths across any Windows drive letter.
pub fn sanitize_local_paths(text: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    if text.is_empty() {
        return String::new();
    }
    let mut s = mask_email(text);
    for (env_k, token) in [
        ("LOCALAPPDATA", "%LOCALAPPDATA%"),
        ("APPDATA", "%APPDATA%"),
        ("USERPROFILE", "%USERPROFILE%"),
        ("TEMP", "%TEMP%"),
    ] {
        if let Ok(val) = std::env::var(env_k) {
            let v = val.trim();
            if v.len() >= 4 {
                for pat in [v.to_string(), v.replace('\\', "/")] {
                    let pat_low = pat.to_ascii_lowercase();
                    loop {
                        let s_low = s.to_ascii_lowercase();
                        let Some(pos) = s_low.find(&pat_low) else { break };
                        s.replace_range(pos..pos + pat.len(), token);
                    }
                }
            }
        }
    }
    static WIN_USERS_RE: OnceLock<Regex> = OnceLock::new();
    let re = WIN_USERS_RE.get_or_init(|| {
        Regex::new(r#"(?i)([A-Za-z]:[\\/](?:Users|Documents and Settings)[\\/])([^\\/\s'"\)\],;]+)"#).unwrap()
    });
    re.replace_all(&s, "${1}***").into_owned()
}

pub fn mask_short_account(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let low = s.to_ascii_lowercase();
    if low == "offline" || low == "unknown" || s == "离线" || s.starts_with("离***") {
        return String::new();
    }
    let head = s.split('@').next().unwrap_or(s).trim();
    if head.contains("***") {
        return head.to_string();
    }
    mask_identifier(head)
}

pub fn resolve_model_label(raw: &str, enum_map: Option<&HashMap<String, String>>) -> String {
    let clean = raw.trim();
    if clean.is_empty() {
        return String::new();
    }
    let up = clean.to_ascii_uppercase();
    if let Some(m) = enum_map {
        if let Some(v) = m.get(&up) {
            return v.clone();
        }
    }
    for &(k, v) in MODEL_ENUM_FALLBACK_MAP {
        if k == up {
            return v.to_string();
        }
    }
    clean.to_string()
}

pub fn normalize_model_compare_key(raw: &str, enum_map: Option<&HashMap<String, String>>) -> String {
    let resolved = resolve_model_label(raw, enum_map);
    if resolved.is_empty() {
        return String::new();
    }
    let mut norm = String::with_capacity(resolved.len());
    let mut prev_dash = true;
    for ch in resolved.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            norm.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            norm.push('-');
            prev_dash = true;
        }
    }
    let mut norm = norm.trim_matches('-').to_string();
    // Canonical form drops the `4-` generation tag (GetUserStatus labels omit it).
    for fam in ["neon", "carbon", "hydrogen", "helium", "argon"] {
        let from = format!("gemini-4-{fam}");
        if norm.contains(&from) {
            norm = norm.replace(&from, &format!("gemini-{fam}"));
        }
    }
    if norm.contains("hydrogen-tiered-") {
        norm = norm.replace("hydrogen-tiered-", "hydrogen-");
    }
    if norm.contains("gemini-pro-orchestrator") {
        norm = norm.replace("gemini-pro-orchestrator", "orchestrator");
    }
    norm
}

pub fn classify_speed_model_family(
    model_name: &str,
    enum_map: Option<&HashMap<String, String>>,
) -> &'static str {
    if model_name.is_empty() {
        return "default";
    }
    let low = resolve_model_label(model_name, enum_map).to_ascii_lowercase();
    if low.is_empty() {
        return "default";
    }
    if low.contains("carbon") {
        "carbon"
    } else if low.contains("neon") || low.contains("argon") {
        "neon"
    } else if low.contains("helium")
        || low.contains("m556")
        || low.contains("m557")
        || low.contains("m558")
        || low.contains("m559")
    {
        "helium"
    } else if low.contains("hydrogen") || low.contains("flash") {
        "light"
    } else if low.contains("claude")
        || low.contains("opus")
        || low.contains("sonnet")
        || low.contains("fable")
        || low.contains("gpt")
    {
        "3p"
    } else {
        "default"
    }
}

pub fn resolve_model_speed_thresholds(
    model_name: &str,
    cfg_slow_tps: f64,
    cfg_slow_ttft: f64,
    enum_map: Option<&HashMap<String, String>>,
) -> ModelSpeedThresholds {
    let fam = classify_speed_model_family(model_name, enum_map);
    let c_tps = if cfg_slow_tps > 0.0 { cfg_slow_tps } else { 40.0 }.max(5.0);
    let c_ttft = if cfg_slow_ttft > 0.0 { cfg_slow_ttft } else { 45.0 }.max(10.0);
    let (s_tps, s_ttft, fs_tps, base_deg, base_ok, base_spk, base_ext) = match fam {
        "carbon" => {
            let st = round_n(c_tps * 0.875, 2).max(25.0);
            (
                st,
                round_n(c_ttft * (60.0 / 45.0), 2).max(55.0),
                round_n(st * 2.0, 2).max(70.0),
                60.0,
                40.0,
                75.0,
                180.0,
            )
        }
        "light" => {
            let st = round_n(c_tps * 1.75, 2).max(60.0);
            (
                st,
                round_n(c_ttft * (35.0 / 45.0), 2).max(25.0).min(c_ttft),
                round_n(st * 1.8, 2).max(120.0),
                35.0,
                25.0,
                50.0,
                120.0,
            )
        }
        "helium" => {
            let st = round_n(c_tps * 1.25, 2).max(45.0);
            (
                st,
                round_n(c_ttft * (40.0 / 45.0), 2).max(30.0).min(c_ttft),
                round_n(st * 2.0, 2).max(100.0),
                40.0,
                28.0,
                55.0,
                135.0,
            )
        }
        "3p" => {
            let st = round_n(c_tps * 0.625, 2).max(20.0);
            (
                st,
                c_ttft,
                round_n(st * 2.0, 2).max(55.0),
                45.0,
                30.0,
                60.0,
                150.0,
            )
        }
        _ => (
            c_tps,
            c_ttft,
            round_n(c_tps * 2.0, 2).max(80.0),
            45.0,
            30.0,
            60.0,
            150.0,
        ),
    };
    let scale = c_ttft / 45.0;
    let clamp_t2 = |v: f64| round_n(v.clamp(20.0, 300.0), 2);
    let mut extreme = clamp_t2(base_ext * scale);
    let mut spike = clamp_t2(base_spk * scale);
    let mut deg_med = clamp_t2(base_deg * scale);
    let mut ok_med = clamp_t2(base_ok * scale);
    if spike >= extreme {
        spike = round_n(extreme - 15.0, 2);
    }
    if deg_med >= spike {
        deg_med = round_n(spike - 10.0, 2);
    }
    if ok_med >= deg_med {
        ok_med = round_n(deg_med - 5.0, 2);
    }
    if ok_med < 20.0 {
        ok_med = 20.0;
    }
    if deg_med <= ok_med {
        deg_med = round_n(ok_med + 5.0, 2);
    }
    if spike <= deg_med {
        spike = round_n(deg_med + 10.0, 2);
    }
    if extreme <= spike {
        extreme = round_n(spike + 15.0, 2);
    }
    ModelSpeedThresholds {
        family: fam,
        slow_tps: s_tps,
        slow_ttft: s_ttft,
        full_speed_tps: fs_tps,
        t2_deg_median: deg_med,
        t2_healthy_median: ok_med,
        t2_latest_spike: spike,
        t2_extreme_spike: extreme,
    }
}

pub fn resolve_model_freshness_window_sec(model_name: &str, base_window_sec: i64) -> i64 {
    let base = (if base_window_sec > 0 { base_window_sec } else { 210 }).clamp(60, 900);
    let fam = classify_speed_model_family(model_name, None);
    let val = match fam {
        "carbon" => ((base as f64) * (180.0 / 210.0)).round() as i64,
        "neon" | "3p" => ((base as f64) * (240.0 / 210.0)).round() as i64,
        "helium" => ((base as f64) * (150.0 / 210.0)).round() as i64,
        _ => base,
    };
    val.clamp(60, 900)
}

pub fn compute_freshness_zone(
    remaining_sec: Option<i64>,
    invalid_reason: &str,
    rescue_window_sec: i64,
) -> &'static str {
    if !invalid_reason.is_empty() {
        return "invalid";
    }
    let Some(rem) = remaining_sec else {
        return "";
    };
    let rw = rescue_window_sec.max(1);
    if rem > 60 {
        "safe"
    } else if rem > 0 {
        "warn"
    } else if rem >= -rw {
        "rescue"
    } else {
        "expired"
    }
}

pub fn format_model_name(raw: &str, enum_map: Option<&HashMap<String, String>>) -> String {
    let resolved = resolve_model_label(raw, enum_map);
    if resolved.is_empty() {
        return "未知模型".to_string();
    }
    let low = resolved.trim().to_ascii_lowercase();
    let norm = normalize_model_compare_key(&resolved, None);
    // Longest matching prefix wins, so `...-xhigh` never collapses into the bare family entry.
    let mut best: Option<(&str, &str)> = None;
    for &(prefix, short) in MODEL_SHORT_MAP {
        if (low.contains(prefix) || norm.contains(prefix))
            && best.map_or(true, |(bp, _)| prefix.len() > bp.len())
        {
            best = Some((prefix, short));
        }
    }
    if let Some((_, short)) = best {
        return short.to_string();
    }
    if let Some(short) = format_model_short(&norm) {
        return short;
    }
    let chars: Vec<char> = resolved.chars().collect();
    if chars.len() > 18 {
        let mut s: String = chars[..17].iter().collect();
        s.push('…');
        s
    } else {
        resolved
    }
}

fn title_ascii_word(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for (i, ch) in word.chars().enumerate() {
        if i == 0 {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn effort_short(part: &str) -> Option<&'static str> {
    match part {
        "xhigh" => Some("XHigh"),
        "high" => Some("High"),
        "medium" | "med" => Some("Med"),
        "low" => Some("Low"),
        _ => None,
    }
}

/// Regex-free generic short name for canonical keys not covered by `MODEL_SHORT_MAP`:
/// `gemini-<name>-<effort>` -> `Name Effort`, `orchestrator-<name>` -> `Orch Name`,
/// `orchestrator` -> `Orchestrator`. Returns `None` when the key does not fit the pattern.
pub fn format_model_short(norm_key: &str) -> Option<String> {
    let key = norm_key.trim().trim_matches('-');
    if let Some(rest) = key.strip_prefix("orchestrator") {
        let rest = rest.trim_start_matches('-');
        if rest.is_empty() {
            return Some("Orchestrator".to_string());
        }
        let name = rest.split('-').next().unwrap_or("");
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        return Some(format!("Orch {}", title_ascii_word(name)));
    }
    let rest = key.strip_prefix("gemini-")?;
    let rest = rest.strip_prefix("4-").unwrap_or(rest);
    let mut parts = rest.split('-').filter(|p| !p.is_empty());
    let name = parts.next()?;
    if !name.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut effort: Option<&'static str> = None;
    let mut unknown = false;
    for p in parts {
        if p == "tiered" {
            continue;
        }
        match effort_short(p) {
            Some(e) if effort.is_none() => effort = Some(e),
            Some(_) => {}
            None => unknown = true,
        }
    }
    match effort {
        Some(e) => Some(format!("{} {e}", title_ascii_word(name))),
        None if !unknown => Some(title_ascii_word(name)),
        None => None,
    }
}

pub fn format_tokens(count: i64) -> String {
    if count >= 1_000_000 {
        format!("{:.2}M", (count as f64) / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}K", (count as f64) / 1_000.0)
    } else {
        count.to_string()
    }
}

pub fn format_delta_tokens(delta: i64) -> String {
    if delta == 0 {
        return "+0".to_string();
    }
    let sign = if delta > 0 { "+" } else { "-" };
    let mag = delta.unsigned_abs();
    if mag >= 1_000_000 {
        format!("{sign}{:.2}M", (mag as f64) / 1_000_000.0)
    } else if mag >= 1_000 {
        format!("{sign}{:.1}K", (mag as f64) / 1_000.0)
    } else {
        format!("{sign}{mag}")
    }
}

pub fn epoch_to_iso_utc(ts: f64) -> String {
    let sec = ts.floor() as i64;
    Utc.timestamp_opt(sec, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

pub fn epoch_to_iso_local(ts: f64) -> String {
    let sec = ts.floor() as i64;
    Local
        .timestamp_opt(sec, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%:z").to_string())
        .unwrap_or_default()
}

pub fn epoch_to_local_ymdhms(ts: f64) -> String {
    let sec = ts.floor() as i64;
    Local
        .timestamp_opt(sec, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

pub fn epoch_to_local_mdhms(ts: f64) -> String {
    let sec = ts.floor() as i64;
    Local
        .timestamp_opt(sec, 0)
        .single()
        .map(|dt| dt.format("%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "-- --:--:--".to_string())
}

pub fn normalize_reset_time(raw: &serde_json::Value) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    if let Some(f) = raw.as_f64() {
        if !f.is_finite() || f <= 0.0 {
            return None;
        }
        let sec = if f > 1e11 { f / 1000.0 } else { f };
        let s = epoch_to_iso_utc(sec);
        return if s.is_empty() { None } else { Some(s) };
    }
    if let Some(s) = raw.as_str() {
        let t = s.trim();
        if t.is_empty() {
            return None;
        }
        if t.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(v) = t.parse::<f64>() {
                return normalize_reset_time(&serde_json::json!(v));
            }
        }
        return Some(t.to_string());
    }
    None
}

pub fn parse_iso_timestamp(raw: &str) -> Option<f64> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some((dt.timestamp() as f64) + (dt.timestamp_subsec_nanos() as f64) / 1e9);
    }
    // Support space separator & +/-HHMM without colon
    let mut norm = text.replace(' ', "T");
    if norm.ends_with('z') || norm.ends_with('Z') {
        norm.pop();
        norm.push_str("+00:00");
    } else if norm.len() >= 5 {
        let tail = &norm[norm.len() - 5..];
        if (tail.starts_with('+') || tail.starts_with('-'))
            && tail[1..].bytes().all(|b| b.is_ascii_digit())
        {
            let fixed = format!("{}:{}", &tail[..3], &tail[3..]);
            norm.truncate(norm.len() - 5);
            norm.push_str(&fixed);
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&norm) {
        return Some((dt.timestamp() as f64) + (dt.timestamp_subsec_nanos() as f64) / 1e9);
    }
    if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%dT%H:%M:%S"))
    {
        if let Some(dt) = Local.from_local_datetime(&ndt).earliest() {
            return Some((dt.timestamp() as f64) + (dt.timestamp_subsec_nanos() as f64) / 1e9);
        }
    }
    None
}

pub fn format_countdown(seconds: Option<i64>) -> String {
    let Some(s) = seconds else {
        return "闲置".to_string();
    };
    if s <= 0 {
        return "已过期".to_string();
    }
    format!("{}:{:02}", s / 60, s % 60)
}

pub fn format_freshness_status(
    remaining_sec: Option<i64>,
    invalid_reason: &str,
    rescue_window_sec: i64,
    compact: bool,
) -> (String, &'static str) {
    if !invalid_reason.is_empty() {
        let col = if is_severe_freshness_invalid(invalid_reason, 0) {
            "red"
        } else {
            "orange"
        };
        return (
            if compact {
                "已失效".to_string()
            } else {
                invalid_reason.to_string()
            },
            col,
        );
    }
    let Some(rem) = remaining_sec else {
        return ("闲置".to_string(), "muted");
    };
    let rw = if rescue_window_sec > 0 {
        rescue_window_sec
    } else {
        FRESHNESS_RESCUE_WINDOW_SEC
    };
    if rem > 60 {
        (format!("剩 {}", format_countdown(Some(rem))), "green")
    } else if rem > 0 {
        (
            if compact {
                format!("快冷 {}", format_countdown(Some(rem)))
            } else {
                format!("即将冷却 剩 {}", format_countdown(Some(rem)))
            },
            "orange",
        )
    } else if rem >= -rw {
        let left = (rw + rem).max(0);
        let ls = if left > 0 {
            format_countdown(Some(left))
        } else {
            "0:00".to_string()
        };
        (
            if compact {
                format!("抢救 {ls}")
            } else {
                format!("临界抢救 剩 {ls}")
            },
            "red",
        )
    } else {
        ("已冷却".to_string(), "orange")
    }
}

/// Grey prefix label always drawn before the capsule freshness value (keeps bar width stable).
pub const FRESHNESS_BAR_PREFIX: &str = "保鲜 ";

/// Capsule freshness value (without prefix) and semantic color key
/// (`green` | `orange` | `red` | `muted`) for core zones `safe/warn/rescue/expired/invalid`.
pub fn format_freshness_bar_value(
    zone: &str,
    remaining_sec: Option<i64>,
    hit_prob_pct: Option<u8>,
) -> (String, &'static str) {
    format_freshness_bar_value_ex(zone, remaining_sec, hit_prob_pct, 0, "")
}

/// Same as [`format_freshness_bar_value`], respecting `consec_miss` / `invalid_reason` severity
/// so `consec_miss == 2` renders orange (matching the expanded card) and `>= 3` renders red.
pub fn format_freshness_bar_value_ex(
    zone: &str,
    remaining_sec: Option<i64>,
    hit_prob_pct: Option<u8>,
    consec_miss: usize,
    invalid_reason: &str,
) -> (String, &'static str) {
    match zone {
        "invalid" => {
            let col = if consec_miss == 0 && invalid_reason.is_empty() {
                "red"
            } else if is_severe_freshness_invalid(invalid_reason, consec_miss) {
                "red"
            } else {
                "orange"
            };
            ("失效".to_string(), col)
        }
        "safe" | "warn" => match remaining_sec {
            Some(rem) if rem > 0 => (
                format_countdown(Some(rem)),
                if zone == "safe" && rem > 60 { "green" } else { "orange" },
            ),
            _ => ("—".to_string(), "muted"),
        },
        "rescue" => (
            match hit_prob_pct {
                Some(p) => format!("抢救{p}%"),
                None => "抢救".to_string(),
            },
            "orange",
        ),
        "expired" => ("已冷".to_string(), "red"),
        _ => ("—".to_string(), "muted"),
    }
}

/// Freshness card main value and color key.
/// `expire_remaining_sec` is `T_expired - elapsed` (only shown in the rescue zone).
pub fn format_freshness_card_main(
    zone: &str,
    remaining_sec: Option<i64>,
    expire_remaining_sec: Option<i64>,
    hit_prob_pct: Option<u8>,
    consec_miss: usize,
) -> (String, &'static str) {
    format_freshness_card_main_ex(
        zone,
        remaining_sec,
        expire_remaining_sec,
        hit_prob_pct,
        consec_miss,
        "",
    )
}

/// Same as [`format_freshness_card_main`], additionally inspecting `invalid_reason` when `consec_miss == 0`.
pub fn format_freshness_card_main_ex(
    zone: &str,
    remaining_sec: Option<i64>,
    expire_remaining_sec: Option<i64>,
    hit_prob_pct: Option<u8>,
    consec_miss: usize,
    invalid_reason: &str,
) -> (String, &'static str) {
    let prob = |p: Option<u8>| p.map(|v| format!(" · 命中 {v}%")).unwrap_or_default();
    match zone {
        "invalid" => {
            let txt = if consec_miss >= 2 {
                format!("缓存失效（连掉 {consec_miss} 步）")
            } else {
                "缓存失效".to_string()
            };
            let is_sev = if consec_miss > 0 || !invalid_reason.is_empty() {
                is_severe_freshness_invalid(invalid_reason, consec_miss)
            } else {
                false
            };
            let col = if is_sev { "red" } else { "orange" };
            (txt, col)
        }
        "safe" | "warn" => match remaining_sec {
            Some(rem) if rem > 60 && zone == "safe" => (
                format!("剩 {}{}", format_countdown(Some(rem)), prob(hit_prob_pct)),
                "green",
            ),
            Some(rem) if rem > 0 => (
                format!("即将转抢救 {}{}", format_countdown(Some(rem)), prob(hit_prob_pct)),
                "orange",
            ),
            _ => ("闲置".to_string(), "muted"),
        },
        "rescue" => {
            let mut txt = format!("抢救中{}", prob(hit_prob_pct));
            if let Some(left) = expire_remaining_sec.filter(|v| *v > 0) {
                txt.push_str(&format!(" · 再 {} 转冷", format_countdown(Some(left))));
            }
            (txt, "orange")
        }
        "expired" => {
            if let Some(p) = hit_prob_pct.filter(|&v| v >= 40) {
                (format!("超观测窗 · 估命中 {p}%"), "orange")
            } else {
                ("已冷 · 命中 <40%".to_string(), "red")
            }
        }
        _ => ("闲置".to_string(), "muted"),
    }
}

/// Compact window length: `45s`, `3m`, `2m45s`.
pub fn format_window_short(sec: i64) -> String {
    let s = sec.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s % 60 == 0 {
        format!("{}m", s / 60)
    } else {
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

/// Freshness card header: `大上下文缓存保鲜 · 安全 10m / 过期 30m`, `· 长效 ≥30m`, plus a
/// `(先验)` tag whenever the windows are not yet backed by measured survival data.
pub fn format_freshness_card_header(t_safe_sec: i64, t_expire_sec: Option<i64>, basis: &str) -> String {
    let mut s = if t_safe_sec >= 1800 {
        "大上下文缓存保鲜 · 长效 ≥30m".to_string()
    } else {
        let mut h = format!("大上下文缓存保鲜 · 安全 {}", format_window_short(t_safe_sec));
        if let Some(te) = t_expire_sec.filter(|v| *v > t_safe_sec) {
            h.push_str(&format!(" / 过期 {}", format_window_short(te)));
        }
        h
    };
    let b = basis.trim();
    if !b.is_empty() && b != "measured" {
        s.push_str(" (先验)");
    }
    s
}

/// `68969` -> `68,969`.
pub fn format_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Survival line for tooltips: `Neon 实测：3m 92%｜5m 89%｜10m 82% · 近3天加权 n=68,969`.
pub fn format_freshness_survival_line(family_label: &str, points: &[(i64, f64)], n_eff: u64) -> String {
    let body: Vec<String> = points
        .iter()
        .map(|&(gap, p)| format!("{} {:.0}%", format_window_short(gap), (p * 100.0).clamp(0.0, 100.0)))
        .collect();
    format!(
        "{family_label} 实测：{} · 近3天加权 n={}",
        body.join("｜"),
        format_thousands(n_eff)
    )
}

pub fn is_wide_char(ch: char) -> bool {
    let c = ch as u32;
    matches!(
        c,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    )
}

pub fn truncate_display_width(text: &str, max_cols: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() || max_cols <= 2 {
        return clean;
    }
    let mut cols = 0usize;
    let mut out: Vec<char> = Vec::new();
    for ch in clean.chars() {
        let w = if is_wide_char(ch) { 2 } else { 1 };
        if cols + w > max_cols {
            while let Some(&last) = out.last() {
                if cols + 1 <= max_cols {
                    break;
                }
                out.pop();
                cols = cols.saturating_sub(if is_wide_char(last) { 2 } else { 1 });
            }
            let mut s: String = out.into_iter().collect();
            let trimmed = s.trim_end().to_string();
            s = trimmed;
            s.push('…');
            return s;
        }
        out.push(ch);
        cols += w;
    }
    clean
}

pub fn format_relative_age(seconds: f64) -> String {
    let sec = seconds.round().max(0.0) as i64;
    if sec < 60 {
        format!("{sec}秒前")
    } else if sec < 3600 {
        format!("{}分钟前", sec / 60)
    } else if sec < 86400 {
        let h = sec / 3600;
        let m = (sec % 3600) / 60;
        if m > 0 {
            format!("{h}小时{m}分前")
        } else {
            format!("{h}小时前")
        }
    } else {
        let d = sec / 86400;
        let h = (sec % 86400) / 3600;
        if h > 0 {
            format!("{d}天{h}小时前")
        } else {
            format!("{d}天前")
        }
    }
}

/// Decode `title:"..."` from `annotations/*.pbtxt` (supports octal `\ooo` & hex `\xHH` UTF-8 escapes).
pub fn parse_pbtxt_title(raw: &[u8]) -> String {
    let n = raw.len();
    let mut i = 0usize;
    while i + 5 < n {
        if &raw[i..i + 5] == b"title" {
            let boundary = i == 0 || raw[i - 1].is_ascii_whitespace() || raw[i - 1] == b'{';
            if boundary {
                let mut j = i + 5;
                while j < n && raw[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < n && raw[j] == b':' {
                    j += 1;
                    while j < n && raw[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < n && raw[j] == b'"' {
                        j += 1;
                        let mut out = Vec::new();
                        while j < n {
                            let ch = raw[j];
                            if ch == b'"' {
                                break;
                            }
                            if ch == b'\\' && j + 1 < n {
                                let nxt = raw[j + 1];
                                if (b'0'..=b'7').contains(&nxt) {
                                    let mut k = j + 1;
                                    let mut val = 0u16;
                                    while k < n && k < j + 4 && (b'0'..=b'7').contains(&raw[k]) {
                                        val = (val << 3) + (raw[k] - b'0') as u16;
                                        k += 1;
                                    }
                                    out.push((val & 0xFF) as u8);
                                    j = k;
                                    continue;
                                }
                                if (nxt == b'x' || nxt == b'X') && j + 3 < n {
                                    if let Ok(s) = std::str::from_utf8(&raw[j + 2..j + 4]) {
                                        if let Ok(v) = u8::from_str_radix(s, 16) {
                                            out.push(v);
                                            j += 4;
                                            continue;
                                        }
                                    }
                                }
                                let mapped = match nxt {
                                    b'"' => b'"',
                                    b'\'' => b'\'',
                                    b'\\' => b'\\',
                                    b'n' | b'r' | b't' => b' ',
                                    other => other,
                                };
                                out.push(mapped);
                                j += 2;
                            } else {
                                out.push(ch);
                                j += 1;
                            }
                        }
                        let s = String::from_utf8_lossy(&out);
                        return s.split_whitespace().collect::<Vec<_>>().join(" ");
                    }
                }
            }
        }
        i += 1;
    }
    String::new()
}

pub fn now_epoch_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_ctx_allowance_and_email_masking() {
        assert_eq!(compute_large_ctx_ttft_allowance(299_999, 512_000), 0.0);
        assert_eq!(compute_large_ctx_ttft_allowance(360_000, 512_000), 10.0);
        assert_eq!(compute_large_ctx_ttft_allowance(480_000, 512_000), 30.0);
        assert_eq!(mask_email("user alice123@example.com ok"), "user al***3@example.com ok");
        assert_eq!(short_email_label("alice123@example.com"), "al***3");
        assert_eq!(parse_pbtxt_title(br#"title: "\346\265\213\350\257\225""#), "测试");
    }

    fn golden_opt_f64(v: &serde_json::Value) -> Option<f64> {
        v.as_f64()
    }

    #[test]
    fn robust_tps_matches_shared_golden_vectors() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../tests/fixtures/tps_robust_golden.json");
        let raw = std::fs::read_to_string(&path).expect("golden fixture readable");
        let root: serde_json::Value = serde_json::from_str(&raw).expect("golden fixture json");
        let cases = root["cases"].as_array().expect("cases array");
        assert!(cases.len() >= 10);
        for case in cases {
            let name = case["name"].as_str().unwrap_or("?");
            let fam_max = case["family_max_tps"].as_f64().unwrap_or(0.0);
            let samples: Vec<TpsStepSample> = case["samples"]
                .as_array()
                .expect("samples")
                .iter()
                .map(|s| TpsStepSample {
                    tps: golden_opt_f64(&s["tps"]),
                    streaming_sec: golden_opt_f64(&s["streaming_sec"]),
                    output_tokens: s["output_tokens"].as_i64().unwrap_or(0),
                })
                .collect();
            let mode = case["mode"].as_str().unwrap_or("recent");
            let got = if mode == "scope" {
                compute_scope_avg_tps(&samples, fam_max)
            } else {
                compute_robust_avg_tps(&samples, fam_max)
            };
            let exp = &case["expect"];
            match golden_opt_f64(&exp["value"]) {
                Some(v) => {
                    let g = got.value.unwrap_or_else(|| panic!("{name}: expected value {v}, got None"));
                    assert!((g - v).abs() < 1e-6, "{name}: value {g} != {v}");
                }
                None => assert!(got.value.is_none(), "{name}: expected None, got {:?}", got.value),
            }
            assert_eq!(got.samples as i64, exp["samples"].as_i64().unwrap(), "{name}: samples");
            assert_eq!(got.regime_shift, exp["regime_shift"].as_bool().unwrap(), "{name}: regime");
            assert_eq!(got.weak, exp["weak"].as_bool().unwrap(), "{name}: weak");
            match golden_opt_f64(&exp["spread_pct"]) {
                Some(v) => {
                    let g = got.spread_pct.unwrap_or_else(|| panic!("{name}: expected spread {v}"));
                    assert!((g - v).abs() < 1e-6, "{name}: spread {g} != {v}");
                }
                None => assert!(got.spread_pct.is_none(), "{name}: expected no spread"),
            }
        }
    }

    fn step(cls: &str, cr: i64, input: i64) -> StepRecord {
        StepRecord {
            classification: cls.to_string(),
            cache_read_tokens: cr,
            input_tokens: input,
            total_tokens: cr + input,
            ..Default::default()
        }
    }

    #[test]
    fn cacheable_hit_avg_excludes_expected_cold_and_weights_tokens() {
        let steps = vec![
            step("expected_cold", 0, 300_000),
            step("hit", 99_000, 1_000),
            step("hit", 198_000, 2_000),
            step("abnormal_miss", 0, 100_000),
        ];
        let (pct, n) = compute_cacheable_hit_avg(&steps);
        assert_eq!(n, 3);
        // (99k + 198k) / (100k + 200k + 100k) = 74.25%
        assert!((pct.unwrap() - 74.25).abs() < 1e-9);
        let cold_only = vec![step("expected_cold", 0, 5_000)];
        assert_eq!(compute_cacheable_hit_avg(&cold_only), (None, 0));
    }

    #[test]
    fn helium_family_short_names_and_canonical_keys() {
        assert_eq!(classify_speed_model_family("gemini-helium-xhigh", None), "helium");
        assert_eq!(classify_speed_model_family("MODEL_PLACEHOLDER_M559", None), "helium");
        assert_eq!(classify_speed_model_family("gemini-4-hydrogen-tiered-high", None), "light");
        assert_eq!(max_plausible_tps_for_model("Gemini Helium (XHigh)"), 550.0);
        let th = resolve_model_speed_thresholds("gemini-helium-high", 40.0, 45.0, None);
        assert_eq!(th.family, "helium");
        assert_eq!(th.slow_tps, 50.0);
        assert_eq!(th.slow_ttft, 40.0);
        assert_eq!(th.full_speed_tps, 100.0);
        assert_eq!(resolve_model_freshness_window_sec("gemini-helium-low", 210), 150);
        assert!(is_light_immune_model("Gemini Helium (High)"));
        assert!(!is_step_discount_light_model("Gemini Helium (High)"));
        assert!(is_step_discount_light_model("gemini-4-hydrogen-high"));
        assert_eq!(
            normalize_model_compare_key("gemini-4-neon-high", None),
            normalize_model_compare_key("Gemini Neon (High)", None)
        );
        assert_eq!(normalize_model_compare_key("gemini-4-hydrogen-tiered-high", None), "gemini-hydrogen-high");
        assert_eq!(normalize_model_compare_key("gemini-pro-orchestrator-neon", None), "orchestrator-neon");
        assert_eq!(normalize_model_compare_key("gemini-3-8-flash-high", None), "gemini-3-8-flash-high");
        assert_eq!(format_model_short("gemini-helium-xhigh").as_deref(), Some("Helium XHigh"));
        assert_eq!(format_model_short("gemini-helium-medium").as_deref(), Some("Helium Med"));
        assert_eq!(format_model_short("orchestrator-carbon").as_deref(), Some("Orch Carbon"));
        assert_eq!(format_model_short("orchestrator").as_deref(), Some("Orchestrator"));
        assert_eq!(format_model_short("gemini-3-8-flash"), None);
        assert_eq!(format_model_short("gemini-exp-1206"), None);
        assert_eq!(format_model_name("gemini-helium-xhigh", None), "Helium XHigh");
        assert_eq!(format_model_name("Gemini Helium (Low)", None), "Helium Low");
    }

    #[test]
    fn freshness_display_helpers() {
        assert_eq!(format_freshness_bar_value("safe", Some(440), Some(92)), ("7:20".to_string(), "green"));
        assert_eq!(format_freshness_bar_value("warn", Some(45), Some(86)), ("0:45".to_string(), "orange"));
        assert_eq!(format_freshness_bar_value("rescue", Some(-30), Some(78)), ("抢救78%".to_string(), "orange"));
        assert_eq!(format_freshness_bar_value("expired", None, None), ("已冷".to_string(), "red"));
        assert_eq!(format_freshness_bar_value("invalid", None, None), ("失效".to_string(), "red"));
        assert_eq!(
            format_freshness_bar_value_ex("invalid", None, None, 2, "无热缓存 (连掉 2 步)"),
            ("失效".to_string(), "orange")
        );
        assert_eq!(
            format_freshness_bar_value_ex("invalid", None, None, 3, "无热缓存 (连掉 3 步)"),
            ("失效".to_string(), "red")
        );
        assert_eq!(format_freshness_bar_value("", None, None), ("—".to_string(), "muted"));
        assert_eq!(
            format_freshness_card_main("safe", Some(440), None, Some(92), 0).0,
            "剩 7:20 · 命中 92%"
        );
        assert_eq!(
            format_freshness_card_main("rescue", Some(-30), Some(190), Some(78), 0).0,
            "抢救中 · 命中 78% · 再 3:10 转冷"
        );
        assert_eq!(format_freshness_card_main("invalid", None, None, None, 3), ("缓存失效（连掉 3 步）".to_string(), "red"));
        assert_eq!(format_freshness_card_header(600, Some(1800), "measured"), "大上下文缓存保鲜 · 安全 10m / 过期 30m");
        assert_eq!(format_freshness_card_header(1800, Some(1800), "prior"), "大上下文缓存保鲜 · 长效 ≥30m (先验)");
        assert_eq!(format_window_short(165), "2m45s");
        assert_eq!(format_thousands(68_969), "68,969");
        assert_eq!(
            format_freshness_survival_line("Neon", &[(180, 0.92), (300, 0.89), (600, 0.82)], 68_969),
            "Neon 实测：3m 92%｜5m 89%｜10m 82% · 近3天加权 n=68,969"
        );
    }

    #[test]
    fn privacy_sanitizes_cjk_adjacent_email_and_cross_drive_user_paths() {
        assert_eq!(
            mask_email("账号alice123@example.com的配额异常"),
            "账号al***3@example.com的配额异常"
        );
        let raw = r"tar_archive_failed:Permission denied: 'D:\Users\RealName\AgyArchives\sub.tar' for bob99@corp.com";
        let clean = sanitize_local_paths(raw);
        assert!(!clean.contains("RealName"), "leaked username: {clean}");
        assert!(!clean.contains("bob99@"), "leaked email: {clean}");
        assert!(clean.contains(r"D:\Users\***\AgyArchives\sub.tar"), "clean={clean}");
    }
}
