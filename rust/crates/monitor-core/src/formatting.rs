//! Formatting utilities, email masking, model family/thresholds, TTFT allowance, freshness, pbtxt titles.
//! 1:1 with `core/monitor/formatting.py`.

use crate::constants::{
    duration_token_re, email_re, FRESHNESS_RESCUE_WINDOW_SEC, MODEL_ENUM_FALLBACK_MAP,
    MODEL_SHORT_MAP, T1_CONSEC_MISS_THRESHOLD,
};
use crate::models::{GenMetrics, ModelSpeedThresholds};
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

pub fn is_light_immune_model(model_name: &str) -> bool {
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

pub fn format_media_size(num_bytes: u64) -> String {
    if num_bytes >= 1024 * 1024 {
        format!("{:.1}M", (num_bytes as f64) / (1024.0 * 1024.0))
    } else if num_bytes >= 1024 {
        format!("{:.0}K", (num_bytes as f64) / 1024.0)
    } else {
        format!("{num_bytes}B")
    }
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
    let norm = norm.trim_matches('-').to_string();
    norm.replace("hydrogen-tiered-", "hydrogen-")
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
    for &(prefix, short) in MODEL_SHORT_MAP {
        if low.contains(prefix) || norm.contains(prefix) {
            return short.to_string();
        }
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
}
