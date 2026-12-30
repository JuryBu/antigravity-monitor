//! Adaptive 24h step protection line (v3), 1:1 aligned with `core/adaptive_steps.py`.
//!
//! - Censored high-water envelope `F_a`: max over zero-overlap settled 24h windows (window ends
//!   `<= max_settled_h`, 14-day horizon, flat for 7 days then half-life 7 days) whose degradation
//!   validity `nu(h) = prod(1 - w_e) >= 0.75`. Rest days are right-censored and never lower `F_a`.
//! - Exogeneity weight per account-wide degradation event:
//!   `w_e = sigmoid((r_e - 0.75) / 0.08) * v_src`, `r_e = L_e / max(E_minus, base_alert)`, where
//!   `E_minus` is the largest valid window before the event. Events refuted by a valid window that
//!   reaches `L_e` within the next 48h get `w_e *= 0.1`. Two monotone passes.
//! - Tier-isolated empirical-Bayes prior on log capacity (`mu_k0 = ln(base_alert)`, `kappa0 = 1`);
//!   peers can only lift the estimate, never lower the own envelope.
//! - Throttle belief from events with `w_e >= 0.5`: `b = 1 - prod(1 - w_e * 2^(-dt/24h) * 0.85^clean_h)`,
//!   `C* = C_hat^(1-b) * min(C_hat, 0.9 U)^b`.
//! - Asymmetric anti-drop limit against the persisted anchor (`>= anchor * 0.85^days` unless strong
//!   evidence), live-degradation freeze, and 5h / weekly quota tightening.

use std::collections::HashMap;

use chrono::{Local, Offset, TimeZone};

use crate::formatting::{mask_short_account, normalize_tier_norm};
use crate::ledger::{is_major_degraded_kind, normalize_degraded_kind, pick_preferred_deg_at, HourlyBucket};

/// Legacy v2 half-life (kept for API compatibility; v3 uses the flat-then-decay envelope).
pub const HALF_LIFE_DAYS: f64 = 3.5;

const HORIZON_H: i64 = 360;
const ENVELOPE_WINDOW_ENDS_H: i64 = 336;
const ENVELOPE_FLAT_DAYS: f64 = 7.0;
const ENVELOPE_DECAY_HALF_DAYS: f64 = 7.0;
const EXO_CENTER: f64 = 0.75;
const EXO_SCALE: f64 = 0.08;
const VALID_NU: f64 = 0.75;
const REFUTE_WINDOW_H: usize = 48;
const REFUTE_FACTOR: f64 = 0.1;
const IGNORE_W: f64 = 0.25;
const THROTTLE_W: f64 = 0.5;
const STRONG_W: f64 = 0.8;
const THROTTLE_LOOKBACK_H: i64 = 168;
const THROTTLE_HALF_H: f64 = 24.0;
const CLEAN_HOUR_DECAY: f64 = 0.85;
const THROTTLE_TARGET_RATIO: f64 = 0.9;
const SIGMA_W: f64 = 0.25;
const TAU_MIN: f64 = 0.15;
const TAU_DEFAULT: f64 = 0.35;
const KAPPA0: f64 = 1.0;
const SATURATED_RATIO: f64 = 0.5;
const HEADROOM_MATURE: f64 = 1.05;
const MATURE_DAYS: usize = 3;
const DAILY_DROP_RATIO: f64 = 0.85;

#[derive(Debug, Clone, Default)]
pub struct AdaptiveStepsResult {
    pub warn_limit: usize,
    pub alert_limit: usize,
    pub base_alert: usize,
    pub mode: String,
    pub note: String,
    /// Own high-water envelope `F_a` (rounded); same value as `capacity_envelope`.
    pub hist_safe_peak: usize,
    pub peer_prior_peak: usize,
    pub peer_weight_pct: i32,
    pub effective_weighted_24h: usize,
    pub quota_headroom: Option<usize>,
    pub soft_over_limit: bool,
    pub low_quota_tightened: bool,
    /// True when a confirmed throttle belief actively lowered the line.
    pub high_deg_capped: bool,
    pub high_deg_ref_steps: usize,
    pub detail_lines: Vec<String>,
    /// v3: own high-water envelope `F_a`.
    pub capacity_envelope: usize,
    /// v3: `envelope` | `peer_lift` | `throttled` | `cold_prior` | `quota_tight` | `default`.
    pub adaptive_basis: String,
    /// v3: throttle belief `b` in percent (0..100).
    pub throttle_belief_pct: i32,
    /// v3: alert line before transient quota tightening; persist with `now_ts` as the next anchor.
    pub anchor_alert: usize,
    /// v3: degradation events judged unrelated to load (`w_e < 0.25`).
    pub ignored_deg_events: usize,
    /// v3: degradation events refuted by a later healthy window at the same or higher load.
    pub refuted_deg_events: usize,
    /// v3: true when the daily anti-drop limit held the line up.
    pub rate_limited_hold: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AdaptiveStepsInput {
    pub account_label: String,
    pub account_tier: String,
    pub base_warn: usize,
    pub base_alert: usize,
    pub current_24h_steps: usize,
    pub current_24h_light_steps: usize,
    pub current_24h_3p_steps: usize,
    pub current_24h_uncached_k: usize,
    pub current_24h_has_degradation: bool,
    pub live_grade: String,
    pub quota_family: String,
    pub five_hour_pct: Option<f64>,
    pub weekly_pct: Option<f64>,
    pub burn_pct_per_hour: Option<f64>,
    pub weekly_burn_pct_per_hour: Option<f64>,
    pub will_exhaust_before_reset: bool,
    pub last_1h_steps: Option<usize>,
    pub now_ts: f64,
}

/// Returns `(norm_tier, tier_floor, base_cap, sanity_cap, deg_min)`.
fn tier_bounds(account_tier: &str, base_alert: usize) -> (&'static str, usize, usize, usize, usize) {
    let norm = normalize_tier_norm(account_tier);
    match norm {
        "pro" => (norm, 100, (2 * base_alert).max(3000).min(12_000), 12_000, 50),
        "free" => (norm, 80, base_alert.min(600), 3_000, 30),
        _ => (norm, 600, (3 * base_alert).max(5000).min(30_000), 30_000, 400),
    }
}

fn tier_display_label(norm_tier: &str) -> &'static str {
    match norm_tier {
        "ultra" => "Ultra",
        "pro" => "Pro",
        "free" => "Free",
        _ => "",
    }
}

fn is_major_degradation_rec(rec: &HourlyBucket) -> bool {
    // Explicit account-wide degraded flag is never whitewashed by a co-occurring t1_single label.
    rec.degraded || is_major_degraded_kind(&normalize_degraded_kind(&rec.deg_kind))
}

/// Degradation source: `0`=legacy, `1`=verified, `2`=inference timeout, `3`=non-inference.
fn bucket_deg_src(rec: &HourlyBucket) -> u8 {
    rec.deg_src
}

/// Source credibility `v_src` in `w_e = sigmoid(..) * v_src`.
fn source_weight(rec: &HourlyBucket) -> f64 {
    match bucket_deg_src(rec) {
        1 => 1.0,
        2 => 0.6,
        3 => 0.0,
        _ => match normalize_degraded_kind(&rec.deg_kind).as_str() {
            "t3" => 0.8,
            "t1_multi" => 0.4,
            _ => 0.25,
        },
    }
}

fn sigmoid(z: f64) -> f64 {
    let zc = z.clamp(-40.0, 40.0);
    1.0 / (1.0 + (-zc).exp())
}

fn ceil100(v: f64) -> usize {
    (((v - 1e-6) / 100.0).ceil() * 100.0).max(0.0) as usize
}

fn floor50(v: f64) -> usize {
    (((v + 1e-6) / 50.0).floor() * 50.0).max(0.0) as usize
}

fn round50(v: f64) -> usize {
    ((v / 50.0).round() * 50.0).max(0.0) as usize
}

fn local_offset_sec(now_ts: f64) -> i64 {
    Local
        .timestamp_opt(now_ts.floor() as i64, 0)
        .earliest()
        .map(|dt| dt.offset().fix().local_minus_utc() as i64)
        .unwrap_or(0)
}

fn extract_bucket_counts(rec: &HourlyBucket) -> (usize, usize, usize, usize, usize) {
    let total_s = rec.steps;
    let p3_s = rec.third_party_steps.min(total_s);
    let gem_s = total_s.saturating_sub(p3_s);
    // Lightweight immune models strictly belong to Gemini pool, never subtracted from 3P
    let lt_s = rec.light_steps.min(gem_s);
    let uc_k = rec.uncached_k;
    (total_s, gem_s, p3_s, lt_s, uc_k)
}

fn sum_24h_total(hourly_buckets: &HashMap<i64, HourlyBucket>, now_ts: f64) -> usize {
    let cur_h = (now_ts / 3600.0).floor() as i64;
    let start_h = cur_h - 23;
    hourly_buckets
        .iter()
        .filter(|(&hk, _)| hk >= start_h && hk <= cur_h)
        .map(|(_, rec)| rec.steps)
        .sum()
}

/// Compute `(pool_raw_steps, effective_weighted_steps)` over the latest 24h window.
pub fn compute_effective_weighted_steps(
    hourly_buckets: &HashMap<i64, HourlyBucket>,
    now_ts: f64,
    pool_family: &str,
) -> (usize, usize) {
    if hourly_buckets.is_empty() {
        return (0, 0);
    }
    let cur_h = (now_ts / 3600.0).floor() as i64;
    let start_h = cur_h - 23;
    let pf = match pool_family.trim().to_ascii_lowercase().as_str() {
        "3p" => "3p",
        "all" => "all",
        _ => "gemini",
    };

    let mut pool_raw = 0usize;
    let mut weighted_base = 0.0_f64;
    let mut uc_k_total = 0.0_f64;

    for (&hk, rec) in hourly_buckets {
        if hk < start_h || hk > cur_h {
            continue;
        }
        let (total_s, gem_s, p3_s, lt_s, uc_k) = extract_bucket_counts(rec);
        if total_s == 0 {
            continue;
        }
        match pf {
            "3p" => {
                if p3_s == 0 {
                    continue;
                }
                pool_raw += p3_s;
                weighted_base += p3_s as f64;
                uc_k_total += (uc_k as f64) * ((p3_s as f64) / (total_s as f64));
            }
            "gemini" => {
                if gem_s == 0 {
                    continue;
                }
                pool_raw += gem_s;
                weighted_base += (gem_s as f64) - 0.25 * (lt_s as f64);
                uc_k_total += (uc_k as f64) * ((gem_s as f64) / (total_s as f64));
            }
            _ => {
                pool_raw += total_s;
                weighted_base += (total_s as f64) - 0.25 * (lt_s as f64);
                uc_k_total += uc_k as f64;
            }
        }
    }

    if pool_raw == 0 {
        return (0, 0);
    }
    let avg_uc_k = uc_k_total / (pool_raw.max(1) as f64);
    let cold_mult = if avg_uc_k > 25.0 {
        1.0 + ((avg_uc_k - 25.0) / 50.0).min(1.5)
    } else {
        1.0
    };
    let eff = (weighted_base * cold_mult).round_ties_even().max(0.0) as usize;
    (pool_raw, eff)
}

fn compute_live_input_weighted_steps(input: &AdaptiveStepsInput) -> usize {
    let total_s = input.current_24h_steps;
    if total_s == 0 {
        return 0;
    }
    let p3_s = input.current_24h_3p_steps.min(total_s);
    let gem_s = total_s.saturating_sub(p3_s);
    let lt_s = input.current_24h_light_steps.min(gem_s);
    let weighted_base = (total_s as f64) - 0.25 * (lt_s as f64);
    let avg_uc_k = (input.current_24h_uncached_k as f64) / (total_s.max(1) as f64);
    let cold_mult = if avg_uc_k > 25.0 {
        1.0 + ((avg_uc_k - 25.0) / 50.0).min(1.5)
    } else {
        1.0
    };
    (weighted_base * cold_mult).round().max(0.0) as usize
}

/// Estimate sliding last-1h step throughput from hourly buckets (used for quota headroom).
fn estimate_last_1h_steps(own_buckets: &HashMap<i64, HourlyBucket>, now_ts: f64) -> usize {
    if own_buckets.is_empty() {
        return 0;
    }
    let cur_h = (now_ts / 3600.0).floor() as i64;
    let cur_s = own_buckets.get(&cur_h).map_or(0, |b| b.steps);
    let prev_s = own_buckets.get(&(cur_h - 1)).map_or(0, |b| b.steps);
    let elapsed_frac = ((now_ts - (cur_h as f64) * 3600.0) / 3600.0).clamp(0.0, 1.0);
    let carry = ((prev_s as f64) * (1.0 - elapsed_frac)).round().max(0.0) as usize;
    cur_s + carry
}

fn label_key(raw: &str) -> String {
    let masked = mask_short_account(raw);
    if masked.is_empty() {
        raw.trim().to_ascii_lowercase()
    } else {
        masked.to_ascii_lowercase()
    }
}

fn collect_own_hourly_buckets(
    target_low: &str,
    all_buckets: &HashMap<String, HashMap<i64, HourlyBucket>>,
    deg_min: usize,
) -> HashMap<i64, HourlyBucket> {
    if target_low.is_empty() {
        return HashMap::new();
    }
    let mut merged: HashMap<i64, HourlyBucket> = HashMap::new();
    for (k, hmap) in all_buckets {
        if label_key(k) != target_low {
            continue;
        }
        for (&hk, rec) in hmap {
            match merged.get_mut(&hk) {
                None => {
                    merged.insert(hk, rec.clone());
                }
                Some(prev) => {
                    let m_deg = prev.degraded || rec.degraded;
                    let m_at = if m_deg {
                        pick_preferred_deg_at(prev.degraded_at, rec.degraded_at, deg_min)
                    } else {
                        None
                    };
                    prev.steps = prev.steps.max(rec.steps);
                    prev.degraded = m_deg;
                    prev.degraded_at = m_at;
                    prev.deg_kind =
                        crate::ledger::merge_degraded_kind(&prev.deg_kind, &rec.deg_kind, m_deg);
                    prev.deg_src = if m_deg {
                        crate::ledger::merge_deg_src(prev.deg_src, rec.deg_src)
                    } else {
                        0
                    };
                    prev.main_steps = prev.main_steps.max(rec.main_steps);
                    prev.sub_steps = prev.sub_steps.max(rec.sub_steps);
                    prev.light_steps = prev.light_steps.max(rec.light_steps);
                    prev.third_party_steps = prev.third_party_steps.max(rec.third_party_steps);
                    prev.uncached_k = prev.uncached_k.max(rec.uncached_k);
                }
            }
        }
    }
    merged
}

#[derive(Debug, Clone, Copy)]
struct DegEvent {
    idx: usize,
    load: f64,
    v: f64,
    w0: f64,
    w: f64,
    refuted: bool,
}

#[derive(Debug, Clone, Default)]
struct AccountAnalysis {
    envelope: f64,
    saturated_days: usize,
    top_log_mean: f64,
    throttle_b: f64,
    throttle_u: Option<f64>,
    max_recent_w: f64,
    ignored: usize,
    refuted: usize,
}

struct PassOut {
    win_ln: Vec<f64>,
    win_hard: Vec<u32>,
    nu: Vec<f64>,
}

/// One chronological pass: assigns `w` (and `w0` on the first pass) and returns window validity.
/// `E_minus` of an event only uses windows ending strictly before it, whose validity depends
/// solely on earlier events, so a single forward sweep is causal and O(H).
fn run_pass(
    events: &mut [DegEvent],
    lsum: &[f64],
    x: &[f64],
    prior_cap: f64,
    apply_refuted: bool,
) -> PassOut {
    let n = lsum.len();
    let mut ln_c = vec![0.0_f64; n];
    let mut hard_c = vec![0u32; n];
    let mut win_ln_arr = vec![0.0_f64; n];
    let mut win_hard_arr = vec![0u32; n];
    let mut nu = vec![1.0_f64; n];
    let mut win_ln = 0.0_f64;
    let mut win_hard = 0u32;
    let mut run_max = 0.0_f64;
    let mut k = 0usize;
    for i in 0..n {
        while k < events.len() && events[k].idx == i {
            let denom = run_max.max(prior_cap).max(1.0);
            let r = events[k].load / denom;
            let mut w = sigmoid((r - EXO_CENTER) / EXO_SCALE) * events[k].v;
            if apply_refuted && events[k].refuted {
                w *= REFUTE_FACTOR;
            }
            let w = w.clamp(0.0, 1.0);
            if !apply_refuted {
                events[k].w0 = w;
            }
            events[k].w = w;
            if w >= 1.0 - 1e-9 {
                hard_c[i] += 1;
            } else if w > 0.0 {
                ln_c[i] += (1.0 - w).ln();
            }
            k += 1;
        }
        win_ln += ln_c[i];
        win_hard += hard_c[i];
        if i >= 24 {
            win_ln -= ln_c[i - 24];
            win_hard -= hard_c[i - 24];
        }
        let nu_i = if win_hard > 0 { 0.0 } else { win_ln.exp().min(1.0) };
        win_ln_arr[i] = win_ln;
        win_hard_arr[i] = win_hard;
        nu[i] = nu_i;
        if nu_i >= VALID_NU && x[i] > 0.0 && lsum[i] > run_max {
            run_max = lsum[i];
        }
    }
    PassOut {
        win_ln: win_ln_arr,
        win_hard: win_hard_arr,
        nu,
    }
}

/// Post-hoc refutation: strictly post-event healthy steps (excluding empty hours and pre-event load)
/// reaching `L_e` within 48h.
fn mark_refuted(events: &mut [DegEvent], pass: &PassOut, ps: &[f64], x: &[f64]) {
    let n = x.len();
    if n <= 1 {
        return;
    }
    let last_settled = n - 2; // exclude unsettled current hour `cur_h` (n - 1)
    for e in events.iter_mut() {
        let i = e.idx;
        if i >= last_settled {
            e.refuted = false;
            continue;
        }
        let end = (i + REFUTE_WINDOW_H).min(last_settled);
        let mut refuted = false;
        for j in (i + 1)..=end {
            if x[j] <= 0.0 {
                continue;
            }
            let mut wl = pass.win_ln[j];
            let mut wh = pass.win_hard[j];
            if j <= i + 23 {
                if e.w0 >= 1.0 - 1e-9 {
                    wh = wh.saturating_sub(1);
                } else if e.w0 > 0.0 {
                    wl -= (1.0 - e.w0).ln();
                }
            }
            let nu_ex = if wh > 0 { 0.0 } else { wl.exp().min(1.0) };
            let post_start = (i + 1).max((j + 1).saturating_sub(24));
            let post_steps = ps[j + 1] - ps[post_start];
            if nu_ex >= VALID_NU && post_steps >= e.load {
                refuted = true;
                break;
            }
        }
        e.refuted = refuted;
    }
}

fn analyze_account(
    buckets: &HashMap<i64, HourlyBucket>,
    now_ts: f64,
    prior_cap: f64,
) -> AccountAnalysis {
    let mut out = AccountAnalysis::default();
    if buckets.is_empty() {
        return out;
    }
    let cur_h = (now_ts / 3600.0).floor() as i64;
    let max_settled_h = ((now_ts - 86400.0) / 3600.0).floor() as i64 - 1;
    let start_h = cur_h - HORIZON_H;
    let n = (cur_h - start_h + 1) as usize;

    let mut x = vec![0.0_f64; n];
    let mut events: Vec<DegEvent> = Vec::new();
    for (&hk, rec) in buckets {
        if hk < start_h || hk > cur_h {
            continue;
        }
        let idx = (hk - start_h) as usize;
        x[idx] += rec.steps as f64;
        if is_major_degradation_rec(rec) {
            events.push(DegEvent {
                idx,
                load: rec.degraded_at.filter(|&v| v > 0).map_or(-1.0, |v| v as f64),
                v: source_weight(rec),
                w0: 0.0,
                w: 0.0,
                refuted: false,
            });
        }
    }

    let mut ps = vec![0.0_f64; n + 1];
    for i in 0..n {
        ps[i + 1] = ps[i] + x[i];
    }
    let mut lsum: Vec<f64> = (0..n).map(|i| ps[i + 1] - ps[(i + 1).saturating_sub(24)]).collect();
    // Seed prior_cap with any genuinely event-free 24h rolling peak so left-edge cold-start
    // `run_max = 0` never inflates a moderate-load transient 503 into w0 = 1.0 domino deadlock.
    let mut event_hours = vec![false; n];
    for e in &events {
        event_hours[e.idx] = true;
    }
    let mut clean_win_max = 0.0_f64;
    let mut ev_in_win = 0usize;
    for i in 0..n {
        if event_hours[i] {
            ev_in_win += 1;
        }
        if i >= 24 && event_hours[i - 24] {
            ev_in_win = ev_in_win.saturating_sub(1);
        }
        if ev_in_win == 0 && x[i] > 0.0 && lsum[i] > clean_win_max {
            clean_win_max = lsum[i];
        }
    }
    // Also estimate robust rolling-window scale from 75th percentile of active 24h sums when all
    // 24h windows contain periodic low-load noise events (prevents domino lockout on 10k/day accounts).
    let mut active_lsums: Vec<f64> = (0..n)
        .filter(|&i| i >= 23 && x[i] > 0.0 && lsum[i] > 0.0)
        .map(|i| lsum[i])
        .collect();
    let p75_lsum = if active_lsums.len() >= 24 {
        active_lsums.sort_by(|a, b| a.total_cmp(b));
        active_lsums[(active_lsums.len() * 3) / 4]
    } else {
        0.0
    };
    let eff_prior_cap = prior_cap.max(clean_win_max).max(p75_lsum * 0.85);
    let _ = &mut lsum;

    events.sort_by_key(|e| e.idx);
    for e in events.iter_mut() {
        if e.load <= 0.0 {
            e.load = lsum[e.idx].max(1.0);
        }
    }
    if !events.is_empty() {
        let p0 = run_pass(&mut events, &lsum, &x, eff_prior_cap, false);
        mark_refuted(&mut events, &p0, &ps, &x);
    }
    let pass = run_pass(&mut events, &lsum, &x, eff_prior_cap, true);

    // Envelope over zero-overlap settled windows ending at active hours
    let off = local_offset_sec(now_ts);
    let min_end_h = max_settled_h - (ENVELOPE_WINDOW_ENDS_H - 1);
    let mut day_peaks: HashMap<i64, f64> = HashMap::new();
    let mut env = 0.0_f64;
    for i in 0..n {
        let h = start_h + i as i64;
        if h > max_settled_h || h < min_end_h || x[i] <= 0.0 || pass.nu[i] < VALID_NU {
            continue;
        }
        let l = lsum[i];
        if l <= 0.0 {
            continue;
        }
        let age_days = ((now_ts - ((h + 1) as f64) * 3600.0) / 86400.0).max(0.0);
        let g = if age_days <= ENVELOPE_FLAT_DAYS {
            1.0
        } else {
            0.5_f64.powf((age_days - ENVELOPE_FLAT_DAYS) / ENVELOPE_DECAY_HALF_DAYS)
        };
        let val = l * g;
        if val > env {
            env = val;
        }
        let day = ((h + 1) * 3600 - 1 + off).div_euclid(86400);
        let slot = day_peaks.entry(day).or_insert(0.0);
        if val > *slot {
            *slot = val;
        }
    }
    out.envelope = env;
    if env > 0.0 {
        let mut sat: Vec<f64> = day_peaks
            .values()
            .copied()
            .filter(|&p| p >= SATURATED_RATIO * env)
            .collect();
        sat.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        out.saturated_days = sat.len();
        let top_n = sat.len().min(3);
        if top_n > 0 {
            out.top_log_mean = sat[..top_n].iter().map(|v| v.ln()).sum::<f64>() / (top_n as f64);
        }
    }

    // Throttle belief from recent confirmed events
    let mut maxw_at = vec![0.0_f64; n];
    for e in &events {
        if e.w > maxw_at[e.idx] {
            maxw_at[e.idx] = e.w;
        }
    }
    let mut clean_suffix = vec![0u32; n + 1];
    for j in (0..n).rev() {
        let is_clean = j + 1 < n && x[j] > 0.0 && maxw_at[j] < IGNORE_W;
        clean_suffix[j] = clean_suffix[j + 1] + u32::from(is_clean);
    }
    let lookback_h = cur_h - THROTTLE_LOOKBACK_H;
    let mut prod = 1.0_f64;
    for e in &events {
        let h = start_h + e.idx as i64;
        let refuted_meaningful = e.refuted && e.w0 >= IGNORE_W;
        if refuted_meaningful {
            out.refuted += 1;
        } else if e.w < IGNORE_W {
            out.ignored += 1;
        }
        if h < lookback_h {
            continue;
        }
        let dt_h = ((now_ts - ((h + 1) as f64) * 3600.0) / 3600.0).max(0.0);
        let clean = clean_suffix[e.idx + 1];
        let eff_w = (e.w * 0.5_f64.powf(dt_h / THROTTLE_HALF_H) * CLEAN_HOUR_DECAY.powi(clean as i32))
            .clamp(0.0, 1.0);
        if eff_w > out.max_recent_w {
            out.max_recent_w = eff_w;
        }
        if e.w < THROTTLE_W {
            continue;
        }
        prod *= 1.0 - eff_w;
        out.throttle_u = Some(out.throttle_u.map_or(e.load, |u| u.min(e.load)));
    }
    out.throttle_b = (1.0 - prod).clamp(0.0, 1.0);
    out
}

#[derive(Debug, Clone, Copy)]
struct PeerStat {
    z: f64,
    n: f64,
}

/// Tier prior `(mu_k, tau_k)` in log space; the configured base alert is the hyper-prior (kappa0 = 1).
fn tier_prior(base: f64, peers: &[PeerStat]) -> (f64, f64) {
    let mut num = KAPPA0 * base.max(1.0).ln();
    let mut den = KAPPA0;
    for p in peers {
        num += p.n * p.z;
        den += p.n;
    }
    let mu = num / den;
    let tau = if peers.len() >= 2 {
        let sw: f64 = peers.iter().map(|p| p.n).sum();
        let zbar = peers.iter().map(|p| p.n * p.z).sum::<f64>() / sw;
        let var = peers.iter().map(|p| p.n * (p.z - zbar).powi(2)).sum::<f64>() / sw;
        let nbar = sw / (peers.len() as f64);
        (var - SIGMA_W * SIGMA_W / nbar).max(TAU_MIN * TAU_MIN).sqrt()
    } else {
        TAU_DEFAULT
    };
    (mu, tau)
}

/// Legacy entry point (no persisted anchor). Prefer [`compute_adaptive_steps_v3`].
pub fn compute_adaptive_steps_v2(
    input: &AdaptiveStepsInput,
    all_buckets: &HashMap<String, HashMap<i64, HourlyBucket>>,
    account_tiers: &HashMap<String, String>,
) -> AdaptiveStepsResult {
    compute_adaptive_steps_v3(input, all_buckets, account_tiers, None)
}

/// Compute the v3 adaptive 24h step protection line.
///
/// `prev_anchor = Some((anchor_alert, anchor_ts))` is the previously persisted
/// `AdaptiveStepsResult::anchor_alert` of this account and the time it was computed.
pub fn compute_adaptive_steps_v3(
    input: &AdaptiveStepsInput,
    all_buckets: &HashMap<String, HashMap<i64, HourlyBucket>>,
    account_tiers: &HashMap<String, String>,
    prev_anchor: Option<(usize, f64)>,
) -> AdaptiveStepsResult {
    let now_ts = input.now_ts;
    let b_alert = input.base_alert.max(50);
    let b_warn = input.base_warn.clamp(1, b_alert - 1);
    let warn_ratio = ((b_warn as f64) / (b_alert as f64)).clamp(0.50, 0.95);
    let self_low = label_key(&input.account_label);

    let mut tiers_by_low: HashMap<String, &'static str> = HashMap::new();
    for (k, raw_t) in account_tiers {
        let kl = label_key(k);
        let nt = normalize_tier_norm(raw_t);
        if !kl.is_empty() && !nt.is_empty() {
            tiers_by_low.insert(kl, nt);
        }
    }
    let tier_source: &str = if !normalize_tier_norm(&input.account_tier).is_empty() {
        input.account_tier.as_str()
    } else {
        tiers_by_low.get(&self_low).copied().unwrap_or("")
    };
    let (norm_tier, tier_floor, base_cap, sanity_cap, deg_min) = tier_bounds(tier_source, b_alert);
    let tier_label = tier_display_label(norm_tier);
    let eff_base = b_alert.min(base_cap);
    let eff_base_f = eff_base as f64;

    let calc_warn = |alert_val: usize| -> usize {
        let raw = (((alert_val as f64) * warn_ratio) / 10.0).round() * 10.0;
        (raw.max(1.0) as usize).clamp(1, alert_val.saturating_sub(1).max(1))
    };

    let own_hourly = collect_own_hourly_buckets(&self_low, all_buckets, deg_min);

    // 1. 24h raw & effective weighted steps (bucket-based first, live fallback when empty)
    let total_24h_bucket = sum_24h_total(&own_hourly, now_ts);
    let (_, bucket_weighted_24h) = compute_effective_weighted_steps(&own_hourly, now_ts, "all");
    let effective_weighted_24h = if bucket_weighted_24h > 0 {
        bucket_weighted_24h
    } else if input.current_24h_steps > 0 {
        compute_live_input_weighted_steps(input)
    } else {
        0
    };
    let eff_live_24h = if input.current_24h_steps > 0 {
        input.current_24h_steps
    } else {
        total_24h_bucket
    };

    let live_grade_deg = matches!(input.live_grade.as_str(), "T1" | "T2" | "T3");
    let live_is_degraded = input.current_24h_has_degradation || live_grade_deg;

    // 2. Own censored envelope, exogeneity-weighted events and throttle belief
    let own = analyze_account(&own_hourly, now_ts, eff_base_f);

    // 3. Same-tier peers (strict tier isolation; merge split keys per canonical label first)
    let mut peers: Vec<PeerStat> = Vec::new();
    if matches!(norm_tier, "ultra" | "pro" | "free") {
        let mut merged_peer_buckets: HashMap<String, HashMap<i64, HourlyBucket>> = HashMap::new();
        for (p_acct, p_buckets) in all_buckets {
            let pl = label_key(p_acct);
            if pl.is_empty() || pl == self_low || p_buckets.is_empty() {
                continue;
            }
            if tiers_by_low.get(&pl).copied() != Some(norm_tier) {
                continue;
            }
            let entry = merged_peer_buckets.entry(pl).or_default();
            for (&hk, rec) in p_buckets {
                match entry.get_mut(&hk) {
                    None => {
                        entry.insert(hk, rec.clone());
                    }
                    Some(prev) => {
                        prev.steps = prev.steps.max(rec.steps);
                        if rec.degraded {
                            prev.degraded = true;
                        }
                        if rec.deg_src > prev.deg_src {
                            prev.deg_src = rec.deg_src;
                        }
                    }
                }
            }
        }
        for (_pl, p_buckets) in merged_peer_buckets {
            let pa = analyze_account(&p_buckets, now_ts, eff_base_f);
            if pa.envelope <= 0.0 {
                continue;
            }
            peers.push(PeerStat {
                z: pa.envelope.ln(),
                n: (pa.saturated_days.max(1)) as f64,
            });
        }
        peers.sort_by(|a, b| a.z.partial_cmp(&b.z).unwrap_or(std::cmp::Ordering::Equal));
    }
    let (mu_k, tau_k) = tier_prior(eff_base_f, &peers);

    // 4. Empirical-Bayes capacity: peers only lift, never lower the own envelope.
    // Guard hour-25 cliff drop: while an account's earliest active bucket is < 48h old
    // (partial first settled day), do not let a 1-hour tail pull c_hat below the cold peer prior.
    let cur_h = (now_ts / 3600.0).floor() as i64;
    let earliest_active_h = own_hourly
        .iter()
        .filter(|(_, r)| r.steps > 0)
        .map(|(&hk, _)| hk)
        .min();
    let has_full_settled_day = earliest_active_h.map_or(false, |eh| cur_h - eh >= 48);

    let mut basis: &'static str = "default";
    let mut peer_weight_pct = 0i32;
    let peer_prior_peak = if peers.is_empty() {
        0
    } else {
        mu_k.exp().round().max(0.0) as usize
    };
    let cold_prior_val = if peers.is_empty() {
        0.0
    } else {
        (mu_k - tau_k).exp()
    };
    let mut c_hat = eff_base_f;
    if own.envelope > 0.0 && own.saturated_days > 0 {
        let prec_own = (own.saturated_days as f64) / (SIGMA_W * SIGMA_W);
        let prec_pr = 1.0 / (tau_k * tau_k);
        let theta = (prec_own * own.top_log_mean + prec_pr * mu_k) / (prec_own + prec_pr);
        let eb = theta.exp();
        if !peers.is_empty() {
            peer_weight_pct = ((prec_pr / (prec_own + prec_pr)) * 100.0).round() as i32;
        }
        c_hat = own.envelope.max(eb).max(eff_base_f);
        if !peers.is_empty() && !has_full_settled_day && cold_prior_val > c_hat {
            c_hat = cold_prior_val;
            peer_weight_pct = peer_weight_pct.max(80);
            basis = "peer_lift";
        } else if c_hat > eff_base_f + 0.5 {
            basis = if eb > own.envelope * 1.0001 { "peer_lift" } else { "envelope" };
        }
    } else if !peers.is_empty() {
        peer_weight_pct = 100;
        c_hat = cold_prior_val.max(eff_base_f);
        if c_hat > eff_base_f + 0.5 {
            basis = "cold_prior";
        }
    }

    // 5. Confirmed throttle belief (geometric blend toward 0.9 * U)
    let mut c_star = c_hat;
    let mut throttled = false;
    let mut throttle_ref = 0usize;
    if own.throttle_b > 1e-6 {
        if let Some(u) = own.throttle_u {
            let target = c_hat.min(THROTTLE_TARGET_RATIO * u).max(1.0);
            c_star = ((1.0 - own.throttle_b) * c_hat.ln() + own.throttle_b * target.ln()).exp();
            if c_star < c_hat - 0.5 {
                throttled = true;
                throttle_ref = u.round().max(0.0) as usize;
                basis = "throttled";
            }
        }
    }

    let headroom = if !throttled
        && own.throttle_b < 0.05
        && c_hat > eff_base_f + 0.5
        && own.saturated_days >= MATURE_DAYS
    {
        HEADROOM_MATURE
    } else {
        1.0
    };
    let raw_alert = c_star * headroom;
    let mut eff_alert = if raw_alert > eff_base_f + 0.5 {
        ceil100(raw_alert)
    } else if raw_alert < eff_base_f - 0.5 {
        floor50(raw_alert)
    } else {
        eff_base
    };
    eff_alert = eff_alert.clamp(tier_floor.min(sanity_cap), sanity_cap);

    // 6. Asymmetric anti-drop limit & live-degradation freeze against the persisted anchor
    let mut rate_limited_hold = false;
    let mut live_hold = false;
    if let Some((p, p_ts)) = prev_anchor {
        if p > 0 {
            let dd = if p_ts.is_finite() && p_ts > 0.0 {
                ((now_ts - p_ts) / 86400.0).max(0.0)
            } else {
                0.0
            };
            // Use nearest-50 rounding (round50) instead of floor50 so 2.5s polls never ratchet -50/poll.
            let floor_v = round50((p as f64) * DAILY_DROP_RATIO.powf(dd)).min(sanity_cap);
            if own.max_recent_w < STRONG_W && eff_alert <= floor_v && eff_alert < p {
                if eff_alert < floor_v {
                    eff_alert = floor_v;
                }
                rate_limited_hold = true;
            }
            if live_is_degraded && eff_alert > p {
                eff_alert = p;
                live_hold = true;
                rate_limited_hold = false;
            }
        }
    }
    let anchor_alert = eff_alert;

    // 7. 5h / weekly quota headroom estimation, low-quota tightening & ample-quota soft reminder
    let last_1h_steps = input
        .last_1h_steps
        .unwrap_or_else(|| estimate_last_1h_steps(&own_hourly, now_ts));
    let mut quota_headroom: Option<usize> = None;
    let mut headroom_capped_by_weekly = false;
    let mut steps_per_pct_5h: Option<f64> = None;

    if let Some(burn) = input.burn_pct_per_hour {
        if burn.is_finite() && burn > 0.1 && last_1h_steps >= 5 {
            let spp = (last_1h_steps as f64) / burn;
            steps_per_pct_5h = Some(spp);
            if let Some(fh) = input.five_hour_pct {
                if fh.is_finite() {
                    let est_h5 = (fh.max(0.0) * spp).round().clamp(0.0, 50_000.0) as usize;
                    quota_headroom = Some(est_h5);
                }
            }
        }
    }

    let mut steps_per_pct_wk: Option<f64> = None;
    if let Some(wburn) = input.weekly_burn_pct_per_hour {
        if wburn.is_finite() && wburn > 0.05 && last_1h_steps >= 5 {
            steps_per_pct_wk = Some((last_1h_steps as f64) / wburn);
        }
    }

    if let Some(wk) = input.weekly_pct {
        if wk.is_finite() {
            if wk <= 0.0 {
                if quota_headroom.is_some() || steps_per_pct_wk.is_some() {
                    quota_headroom = Some(0);
                    headroom_capped_by_weekly = true;
                }
            } else if let Some(spp_wk) = steps_per_pct_wk {
                let est_wk = (wk.max(0.0) * spp_wk).round().clamp(0.0, 50_000.0) as usize;
                if quota_headroom.map_or(true, |h| est_wk < h) {
                    quota_headroom = Some(est_wk);
                    headroom_capped_by_weekly = true;
                }
            }
        }
    }

    let low_5h = input
        .five_hour_pct
        .map_or(false, |v| v.is_finite() && v <= 15.0);
    let low_wk = input
        .weekly_pct
        .map_or(false, |v| v.is_finite() && v <= 10.0);
    let mut low_quota_tightened = false;

    if (low_5h || low_wk) && eff_live_24h > 0 {
        let hist_ref_day = own.envelope.max(c_hat).max(eff_base_f);
        let mut tight_cands: Vec<usize> = Vec::new();
        if low_5h {
            if let Some(fh) = input.five_hour_pct {
                if let Some(spp) = steps_per_pct_5h {
                    tight_cands.push((fh.max(0.0) * spp).round().clamp(0.0, 50_000.0) as usize);
                } else {
                    tight_cands.push(50);
                }
            }
        }
        if low_wk {
            if let Some(wk) = input.weekly_pct {
                if let Some(spp_wk) = steps_per_pct_wk {
                    tight_cands.push((wk.max(0.0) * spp_wk).round().clamp(0.0, 50_000.0) as usize);
                } else if !low_5h {
                    let wk_scale = (hist_ref_day * 3.5).max(eff_base_f * 3.0);
                    let wk_buf = ((wk.max(0.0) / 100.0) * wk_scale)
                        .round()
                        .clamp(100.0, 50_000.0) as usize;
                    tight_cands.push(wk_buf);
                }
            }
        }
        let eff_buf = tight_cands.into_iter().min().unwrap_or(50).max(50);
        let candidate_alert = tier_floor.max(eff_live_24h.saturating_add(eff_buf));
        if candidate_alert < eff_alert {
            eff_alert = candidate_alert;
            low_quota_tightened = true;
            basis = "quota_tight";
        }
    }

    let mode = if eff_alert > eff_base {
        "adaptive_up"
    } else if eff_alert < eff_base {
        "adaptive_down"
    } else {
        "default"
    }
    .to_string();
    let eff_warn = calc_warn(eff_alert);

    let live_grade_is_t0 = input.live_grade.is_empty() || input.live_grade == "T0";
    let soft_over_limit = live_grade_is_t0
        && !live_is_degraded
        && !input.will_exhaust_before_reset
        && !low_quota_tightened
        && !throttled
        && own.max_recent_w < THROTTLE_W
        && input
            .five_hour_pct
            .map_or(false, |v| v.is_finite() && v >= 50.0)
        && input
            .weekly_pct
            .map_or(true, |v| v.is_finite() && v >= 50.0)
        && eff_live_24h >= eff_alert;

    // 8. Plain-Chinese note & detail lines (zero math jargon, 1:1 with core/adaptive_steps.py)
    let tier_text = if tier_label.is_empty() {
        "同档位"
    } else {
        tier_label
    };
    let env_steps = own.envelope.round().max(0.0) as usize;
    let note = if low_quota_tightened {
        "当前 5 小时或本周余量偏低，已主动收紧提醒线保护额度".to_string()
    } else if live_hold {
        format!("当前状态异常，保护线暂不放宽，保持 {eff_alert} 步，恢复健康后继续自动校准")
    } else if throttled {
        format!("近期在约 {throttle_ref} 步出现经核实的限流，保护线已收紧至 {eff_alert} 步，健康稳跑后会逐步恢复")
    } else if rate_limited_hold {
        format!("保护线每天最多回落 15%，当前平稳保持在 {eff_alert} 步")
    } else {
        match basis {
            "envelope" => format!("本号近 14 天已验证可稳跑约 {env_steps} 步，保护线按实测放宽至 {eff_alert} 步"),
            "peer_lift" => format!(
                "本号已验证约 {env_steps} 步，结合同为 {tier_text} 账号的实测托高至 {eff_alert} 步"
            ),
            "cold_prior" => format!("本号记录尚少，参考同为 {tier_text} 账号的实测起步 {eff_alert} 步"),
            _ => "初始建议值，积累稳跑记录后会自动校准".to_string(),
        }
    };

    let mut detail_lines = vec![note.clone()];
    if peer_prior_peak > 0 && peer_weight_pct > 0 {
        detail_lines.push(format!(
            "同为 {tier_text} 账号实测参考约 {peer_prior_peak} 步（参考占比 {peer_weight_pct}%）"
        ));
    }
    if own.ignored > 0 {
        detail_lines.push(format!("已自动忽略 {} 次与负载无关的偶发异常记录", own.ignored));
    }
    if own.refuted > 0 {
        detail_lines.push(format!("另有 {} 次旧异常已被之后的健康高负载证伪", own.refuted));
    }
    let eff_cmp_denom = if total_24h_bucket > 0 {
        total_24h_bucket
    } else {
        eff_live_24h
    };
    if effective_weighted_24h > 0
        && eff_cmp_denom >= 20
        && effective_weighted_24h > ((eff_cmp_denom as f64) * 1.25).round() as usize
    {
        detail_lines.push(format!(
            "近期冷启动/大输入较多，实际算力消耗约折合 {effective_weighted_24h} 步"
        ));
    }
    if let Some(qh) = quota_headroom {
        if headroom_capped_by_weekly {
            detail_lines.push(format!("受本周余量封顶，按当前消耗速度预计还可跑约 {qh} 步"));
        } else if let (Some(wk), Some(fh)) = (input.weekly_pct, input.five_hour_pct) {
            if wk.is_finite() && fh.is_finite() && wk + 1.0 < fh {
                detail_lines.push(format!(
                    "按当前消耗速度，5 小时余量预计还可跑约 {qh} 步（实际受本周余量封顶）"
                ));
            } else {
                detail_lines.push(format!("按当前消耗速度，5 小时余量预计还可跑约 {qh} 步"));
            }
        } else {
            detail_lines.push(format!("按当前消耗速度，5 小时余量预计还可跑约 {qh} 步"));
        }
    }
    if soft_over_limit {
        detail_lines.push("当前 24 小时步数较多，但剩余额度充裕且状态健康，可放心继续".to_string());
    }
    detail_lines.truncate(4);

    AdaptiveStepsResult {
        warn_limit: eff_warn,
        alert_limit: eff_alert,
        base_alert: b_alert,
        mode,
        note,
        hist_safe_peak: env_steps,
        peer_prior_peak,
        peer_weight_pct,
        effective_weighted_24h,
        quota_headroom,
        soft_over_limit,
        low_quota_tightened,
        high_deg_capped: throttled,
        high_deg_ref_steps: throttle_ref,
        detail_lines,
        capacity_envelope: env_steps,
        adaptive_basis: basis.to_string(),
        throttle_belief_pct: (own.throttle_b * 100.0).round() as i32,
        anchor_alert,
        ignored_deg_events: own.ignored,
        refuted_deg_events: own.refuted,
        rate_limited_hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_760_000_000.0;

    fn cur_h() -> i64 {
        (NOW / 3600.0).floor() as i64
    }

    fn max_settled_h() -> i64 {
        ((NOW - 86400.0) / 3600.0).floor() as i64 - 1
    }

    fn steps(n: usize) -> HourlyBucket {
        HourlyBucket {
            steps: n,
            ..Default::default()
        }
    }

    fn deg(n: usize, kind: &str, at: Option<usize>) -> HourlyBucket {
        HourlyBucket {
            steps: n,
            degraded: true,
            degraded_at: at,
            deg_kind: kind.to_string(),
            ..Default::default()
        }
    }

    fn input_for(label: &str, tier: &str) -> AdaptiveStepsInput {
        AdaptiveStepsInput {
            account_label: label.to_string(),
            account_tier: tier.to_string(),
            base_warn: 960,
            base_alert: 1200,
            quota_family: "gemini".to_string(),
            now_ts: NOW,
            ..Default::default()
        }
    }

    /// Seven 1000-step hours plus one 1300-step hour inside one settled day: envelope 8300.
    fn envelope_8300(own: &mut HashMap<i64, HourlyBucket>) {
        let ms = max_settled_h();
        for k in 0..7 {
            own.insert(ms - 10 + k, steps(1000));
        }
        own.insert(ms - 3, steps(1300));
    }

    fn single(label: &str, own: HashMap<i64, HourlyBucket>) -> HashMap<String, HashMap<i64, HourlyBucket>> {
        let mut all = HashMap::new();
        all.insert(label.to_string(), own);
        all
    }

    #[test]
    fn cold_start_without_history_or_peers_keeps_base_alert() {
        let res = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &HashMap::new(), &HashMap::new(), None);
        assert_eq!(res.alert_limit, 1200);
        assert_eq!(res.mode, "default");
        assert_eq!(res.adaptive_basis, "default");
    }

    #[test]
    fn zero_overlap_settled_window_excludes_live_24h() {
        let mut own = HashMap::new();
        own.insert(cur_h() - 2, steps(2500));
        let mut input = input_for("al***3", "ultra");
        input.current_24h_steps = 2500;
        let res = compute_adaptive_steps_v2(&input, &single("al***3", own), &HashMap::new());
        assert_eq!(res.mode, "default");
        assert_eq!(res.alert_limit, 1200);
        assert_eq!(res.hist_safe_peak, 0);
    }

    #[test]
    fn envelope_learns_real_capacity_without_4200_cap() {
        let mut own = HashMap::new();
        envelope_8300(&mut own);
        let res = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &single("al***3", own), &HashMap::new(), None);
        assert_eq!(res.capacity_envelope, 8300);
        assert_eq!(res.alert_limit, 8300);
        assert_eq!(res.mode, "adaptive_up");
        assert_eq!(res.adaptive_basis, "envelope");
    }

    #[test]
    fn older_peak_decays_gently_instead_of_collapsing() {
        let ms = max_settled_h();
        let mut own = HashMap::new();
        own.insert(ms - 12, steps(1600));
        own.insert(ms - 24 * 7 - 12, steps(3200));
        let res = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &single("al***3", own), &HashMap::new(), None);
        // 3200 aged ~8.5 days -> 3200 * 0.5^(1.54/7) ~= 2748 -> ceil100 = 2800
        assert_eq!(res.alert_limit, 2800);
        assert_eq!(res.adaptive_basis, "envelope");
    }

    #[test]
    fn legacy_low_load_fake_t2_is_ignored_and_never_tightens() {
        let mut own = HashMap::new();
        envelope_8300(&mut own);
        own.insert(max_settled_h() - 2, deg(5, "t2", Some(65)));
        own.insert(cur_h() - 3, deg(5, "t2", Some(40)));
        let res = compute_adaptive_steps_v3(&input_for("da***3", "ultra"), &single("da***3", own), &HashMap::new(), None);
        assert_eq!(res.ignored_deg_events, 2);
        assert_eq!(res.alert_limit, 8400); // envelope 8305 -> ceil100
        assert_eq!(res.adaptive_basis, "envelope");
        assert!(!res.high_deg_capped);
    }

    #[test]
    fn t1_single_does_not_tighten_and_low_usage_keeps_base() {
        let mut own = HashMap::new();
        own.insert(
            max_settled_h() - 4,
            HourlyBucket {
                steps: 600,
                deg_kind: "t1_single".to_string(),
                ..Default::default()
            },
        );
        let res = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &single("al***3", own), &HashMap::new(), None);
        assert_eq!(res.mode, "default");
        assert_eq!(res.alert_limit, 1200);
    }

    #[test]
    fn confirmed_high_load_throttle_tightens_then_recovers_with_clean_hours() {
        let mut own = HashMap::new();
        envelope_8300(&mut own);
        // Legacy t3 (v=0.8) at 7000 steps vs envelope 8300 -> r=0.843, w~=0.61
        own.insert(cur_h() - 5, deg(10, "t3", Some(7000)));
        let res1 = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &single("al***3", own.clone()), &HashMap::new(), None);
        assert_eq!(res1.adaptive_basis, "throttled");
        assert!(res1.high_deg_capped);
        assert_eq!(res1.high_deg_ref_steps, 7000);
        assert!(res1.alert_limit >= 7000 && res1.alert_limit <= 7400, "a1={}", res1.alert_limit);

        for k in 1..=4 {
            own.insert(cur_h() - 5 + k, steps(100));
        }
        let res2 = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &single("al***3", own), &HashMap::new(), None);
        assert!(res2.alert_limit > res1.alert_limit, "a1={} a2={}", res1.alert_limit, res2.alert_limit);
        assert!(res2.alert_limit >= 7500, "a2={}", res2.alert_limit);
    }

    #[test]
    fn later_healthy_higher_load_refutes_old_degradation() {
        let ms = max_settled_h();
        let e = ms - 100;
        let mut own = HashMap::new();
        own.insert(e, deg(10, "t3", Some(3000)));
        for k in 1..=8 {
            own.insert(e + k, steps(1000));
        }
        let res = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &single("al***3", own), &HashMap::new(), None);
        assert_eq!(res.refuted_deg_events, 1);
        assert!(res.alert_limit >= 8000, "a={}", res.alert_limit);
        assert!(!res.high_deg_capped);
    }

    #[test]
    fn peers_lift_cold_start_only_within_same_tier() {
        let ms = max_settled_h();
        let mut peer = HashMap::new();
        for k in 0..8 {
            peer.insert(ms - 10 + k, steps(1500));
        }
        let mut all = HashMap::new();
        all.insert("pe***2".to_string(), peer);
        let mut tiers = HashMap::new();
        tiers.insert("pe***2".to_string(), "ultra".to_string());
        tiers.insert("se***1".to_string(), "ultra".to_string());

        let res_u = compute_adaptive_steps_v3(&input_for("se***1", "ultra"), &all, &tiers, None);
        assert_eq!(res_u.adaptive_basis, "cold_prior");
        assert!(res_u.alert_limit > 1200 && res_u.alert_limit < 12_000, "a={}", res_u.alert_limit);

        tiers.insert("se***1".to_string(), "pro".to_string());
        let res_p = compute_adaptive_steps_v3(&input_for("se***1", "pro"), &all, &tiers, None);
        assert_eq!(res_p.alert_limit, 1200);
        assert_eq!(res_p.adaptive_basis, "default");
        assert_eq!(res_p.peer_prior_peak, 0);
    }

    #[test]
    fn anchor_limits_daily_drop_and_live_degradation_freezes_relaxation() {
        let res = compute_adaptive_steps_v3(
            &input_for("al***3", "ultra"),
            &HashMap::new(),
            &HashMap::new(),
            Some((9000, NOW - 86400.0)),
        );
        assert_eq!(res.alert_limit, 7650);
        assert!(res.rate_limited_hold);

        let mut own = HashMap::new();
        envelope_8300(&mut own);
        let mut input = input_for("al***3", "ultra");
        input.live_grade = "T2".to_string();
        let res2 = compute_adaptive_steps_v3(&input, &single("al***3", own), &HashMap::new(), Some((2000, NOW)));
        assert_eq!(res2.alert_limit, 2000);
        assert_eq!(res2.anchor_alert, 2000);
    }

    #[test]
    fn light_discount_and_cold_input_weighting_and_low_quota_tightening() {
        let mut own = HashMap::new();
        own.insert(
            cur_h(),
            HourlyBucket {
                steps: 200,
                light_steps: 100,   // 0.75x => 200 - 25 = 175
                uncached_k: 15_000, // avg 75K/step => 2.0x => 350
                ..Default::default()
            },
        );
        let mut input = input_for("al***3", "ultra");
        input.current_24h_steps = 700;
        input.five_hour_pct = Some(10.0);
        let res = compute_adaptive_steps_v3(&input, &single("al***3", own), &HashMap::new(), None);
        assert_eq!(res.effective_weighted_24h, 350);
        assert!(res.low_quota_tightened);
        assert_eq!(res.alert_limit, 750);
        assert_eq!(res.mode, "adaptive_down");
        assert_eq!(res.adaptive_basis, "quota_tight");
        assert_eq!(res.anchor_alert, 1200);
    }

    #[test]
    fn empty_hours_never_self_refute_confirmed_degradation() {
        let mut own = HashMap::new();
        own.insert(cur_h() - 3, steps(900));
        own.insert(cur_h() - 2, steps(900));
        own.insert(
            cur_h() - 1,
            HourlyBucket {
                steps: 200,
                degraded: true,
                degraded_at: None,
                deg_kind: "t2".to_string(),
                deg_src: 1,
                ..Default::default()
            },
        );
        // cur_h() is an empty hour right after the degradation; it must NEVER self-refute via pre-event steps!
        own.insert(max_settled_h() - 24, steps(2200));
        let res = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &single("al***3", own), &HashMap::new(), None);
        assert_eq!(res.refuted_deg_events, 0);
        assert!(res.high_deg_capped);
        assert!(res.alert_limit < 2200, "a={}", res.alert_limit);
    }

    #[test]
    fn v812_round50_anchor_no_ratchet_and_left_edge_no_domino_lock() {
        // 1. Repeated polls with small elapsed delta (dd=0.01d) must NOT ratchet -50 per poll!
        let mut own = HashMap::new();
        own.insert(max_settled_h() - 24, steps(6000));
        let inp = input_for("al***3", "ultra");
        let r1 = compute_adaptive_steps_v3(
            &inp,
            &single("al***3", own),
            &HashMap::new(),
            Some((6000, NOW - 900.0)),
        );
        assert_eq!(r1.alert_limit, 6000, "tiny elapsed delta must not ratchet -50");

        // 2. High-load first day (10,000 steps) where pre-event run_max was 0 must NOT domino-lock
        //    on a mild 100-step degradation hour via left-edge 0 cap!
        let mut own2 = HashMap::new();
        own2.insert(max_settled_h() - 5, steps(5000));
        own2.insert(max_settled_h() - 4, steps(5000));
        own2.insert(
            max_settled_h() - 3,
            HourlyBucket {
                steps: 100,
                degraded: true,
                deg_kind: "t2".to_string(),
                deg_src: 1,
                ..Default::default()
            },
        );
        let r2 = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &single("al***3", own2), &HashMap::new(), None);
        assert!(r2.alert_limit >= 3000, "left-edge run_max=0 must not lock to base 1200, got {}", r2.alert_limit);
    }

    #[test]
    fn v812_hour25_partial_day_peer_cliff_guard_and_low_wk_buffer() {
        // 1. Account with only 1 settled hour (hour-25 partial day) + strong peer (8000) must NOT cliff to 1200
        let mut own = HashMap::new();
        own.insert(max_settled_h(), steps(250));
        let mut peer = HashMap::new();
        for d in 1..=3 {
            peer.insert(max_settled_h() - d * 24, steps(8000));
        }
        let mut all = HashMap::new();
        all.insert("al***3".to_string(), own);
        all.insert("pe***9".to_string(), peer);
        let mut tiers = HashMap::new();
        tiers.insert("al***3".to_string(), "ultra".to_string());
        tiers.insert("pe***9".to_string(), "ultra".to_string());
        let r_peer = compute_adaptive_steps_v3(&input_for("al***3", "ultra"), &all, &tiers, None);
        assert!(
            r_peer.alert_limit >= 3500,
            "hour-25 partial settled day should retain peer prior instead of cliffing, got {}",
            r_peer.alert_limit
        );

        // 2. Sunday low weekly quota (9.5%) while paused (no burn rate) uses envelope-scaled buffer, not 50-step cliff
        let mut own_wk = HashMap::new();
        for d in 1..=3 {
            own_wk.insert(max_settled_h() - d * 24, steps(6000));
        }
        let mut inp_wk = input_for("al***3", "ultra");
        inp_wk.current_24h_steps = 500;
        inp_wk.five_hour_pct = Some(80.0);
        inp_wk.weekly_pct = Some(9.5);
        inp_wk.burn_pct_per_hour = None;
        inp_wk.weekly_burn_pct_per_hour = None;
        let r_wk = compute_adaptive_steps_v3(&inp_wk, &single("al***3", own_wk), &HashMap::new(), None);
        assert!(
            r_wk.alert_limit >= 1500,
            "low_wk paused fallback must scale with envelope rather than cliffing near 550, got {}",
            r_wk.alert_limit
        );
    }
}
