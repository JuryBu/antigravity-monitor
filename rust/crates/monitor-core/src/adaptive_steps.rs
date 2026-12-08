//! Next-generation time-decayed sliding-window adaptive 24h step-limit model (v7.3.0 / v8.0).
//!
//! 1:1 aligned with `core/adaptive_steps.py` and `core/monitor/step_classifier.py`:
//! - Strictly zero-overlap settled 24h sliding windows (`max_settled_h = floor((now - 86400)/3600) - 1`).
//! - Closing-second local day boundary (`(h + 1) * 3600 - 1`) immune to half-hour timezone leakage.
//! - 3.5-day exponential half-life weighting (`0.5^(age_days / 3.5)`).
//! - Tier parameter bounds (Ultra / Pro / Free), same-tier peer prior shrinkage, lightweight 0.75x +
//!   large uncached-input weighting, quota headroom tightening, and high-load degradation fallback cap.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Local, TimeZone};

use crate::formatting::{mask_short_account, normalize_tier_norm};
use crate::ledger::{is_major_degraded_kind, normalize_degraded_kind, pick_preferred_deg_at, HourlyBucket};

pub const HALF_LIFE_DAYS: f64 = 3.5;

#[derive(Debug, Clone, Default)]
pub struct AdaptiveStepsResult {
    pub warn_limit: usize,
    pub alert_limit: usize,
    pub base_alert: usize,
    pub mode: String,
    pub note: String,
    pub hist_safe_peak: usize,
    pub peer_prior_peak: usize,
    pub peer_weight_pct: i32,
    pub effective_weighted_24h: usize,
    pub quota_headroom: Option<usize>,
    pub soft_over_limit: bool,
    pub low_quota_tightened: bool,
    pub high_deg_capped: bool,
    pub high_deg_ref_steps: usize,
    pub detail_lines: Vec<String>,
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

fn resolve_tier_params(account_tier: &str, base_alert: usize) -> (&'static str, usize, usize, usize, usize) {
    let norm = normalize_tier_norm(account_tier);
    match norm {
        "pro" => (norm, 50, 100, (2 * base_alert).max(3000), 40),
        "free" => (norm, 30, 80, base_alert.min(600), 20),
        _ => (norm, 400, 600, (3 * base_alert).max(5000), 200),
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

fn is_major_degradation_rec(rec: &HourlyBucket) -> (bool, bool) {
    let dk = normalize_degraded_kind(&rec.deg_kind);
    if rec.degraded {
        // Explicit account-wide degraded flag MUST NEVER be whitewashed by co-occurring t1_single
        return (true, false);
    }
    if is_major_degraded_kind(&dk) {
        return (true, false);
    }
    if dk == "t1_single" {
        return (false, true);
    }
    (false, false)
}

fn extract_bucket_counts(rec: &HourlyBucket) -> (usize, usize, usize, usize, usize) {
    let total_s = rec.steps;
    let p3_s = rec.third_party_steps.min(total_s);
    let gem_s = total_s.saturating_sub(p3_s);
    // Lightweight immune models strictly belong to Gemini pool — never subtracted from 3P
    let lt_s = rec.light_steps.min(gem_s);
    let uc_k = rec.uncached_k;
    (total_s, gem_s, p3_s, lt_s, uc_k)
}

fn day_of_hour(h_epoch: i64) -> String {
    let closing_sec = (h_epoch + 1).saturating_mul(3600).saturating_sub(1);
    Local
        .timestamp_opt(closing_sec, 0)
        .earliest()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string())
}

fn sum_24h_pools(hourly_buckets: &HashMap<i64, HourlyBucket>, now_ts: f64) -> (usize, usize, usize) {
    if hourly_buckets.is_empty() {
        return (0, 0, 0);
    }
    let cur_h = (now_ts / 3600.0).floor() as i64;
    let start_h = cur_h - 23;
    let mut tot = 0usize;
    let mut gem = 0usize;
    let mut p3 = 0usize;
    for (&hk, rec) in hourly_buckets {
        if hk < start_h || hk > cur_h {
            continue;
        }
        let (ts, gs, ps, _, _) = extract_bucket_counts(rec);
        tot += ts;
        gem += gs;
        p3 += ps;
    }
    (tot, gem, p3)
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

#[derive(Debug, Clone)]
struct DailyPeak {
    date: String,
    safe_steps: usize,
    degraded_at: Option<usize>,
    post_deg_safe_steps: usize,
    age_days: f64,
    weight: f64,
}

#[derive(Debug, Clone, Default)]
struct TimeDecayedRecords {
    daily_peaks: Vec<DailyPeak>,
    settled_day_count: usize,
    has_unsettled_major_deg: bool,
    unsettled_major_degs: Vec<(i64, Option<usize>)>,
    recov_steps: usize,
    recov_hours: usize,
    bridge_steps: usize,
    bridge_hours: usize,
    bridge_has_unsettled: bool,
}

fn best_24h_clean_window(cmap: &HashMap<i64, usize>) -> (usize, usize) {
    if cmap.is_empty() {
        return (0, 0);
    }
    let min_c = *cmap.keys().min().unwrap();
    let max_c = *cmap.keys().max().unwrap();
    let mut win_steps = 0usize;
    let mut win_hours = 0usize;
    let mut best_3h_steps = 0usize;
    let mut best_3h_hours = 0usize;
    let mut max_any_hours = 0usize;
    let mut max_any_steps = 0usize;

    for end_h in min_c..=max_c {
        let enter_s = cmap.get(&end_h).copied().unwrap_or(0);
        if enter_s > 0 {
            win_steps += enter_s;
            win_hours += 1;
        }
        let leave_h = end_h - 24;
        if leave_h >= min_c {
            let leave_s = cmap.get(&leave_h).copied().unwrap_or(0);
            if leave_s > 0 {
                win_steps = win_steps.saturating_sub(leave_s);
                win_hours = win_hours.saturating_sub(1);
            }
        }
        if win_hours > max_any_hours || (win_hours == max_any_hours && win_steps > max_any_steps) {
            max_any_hours = win_hours;
            max_any_steps = win_steps;
        }
        if win_hours >= 3
            && (win_steps > best_3h_steps
                || (win_steps == best_3h_steps && win_hours > best_3h_hours))
        {
            best_3h_steps = win_steps;
            best_3h_hours = win_hours;
        }
    }
    if best_3h_hours >= 3 {
        (best_3h_steps, best_3h_hours)
    } else {
        (max_any_steps, max_any_hours)
    }
}

fn compute_account_time_decayed_records(
    hourly_buckets: &HashMap<i64, HourlyBucket>,
    now_ts: f64,
    pool_family: &str,
    half_life_days: f64,
    deg_min: usize,
) -> TimeDecayedRecords {
    let hl = half_life_days.max(0.5);
    let eff_deg_min = deg_min.max(1);
    if hourly_buckets.is_empty() {
        return TimeDecayedRecords::default();
    }

    let pf = match pool_family.trim().to_ascii_lowercase().as_str() {
        "3p" => "3p",
        "all" => "all",
        _ => "gemini",
    };

    let cur_h = (now_ts / 3600.0).floor() as i64;
    let max_settled_h = ((now_ts - 86400.0) / 3600.0).floor() as i64 - 1;
    let min_horizon_h = max_settled_h - 360;

    let mut settled_map: HashMap<i64, (usize, bool, Option<usize>)> = HashMap::new();
    let mut all_parsed: HashMap<i64, (usize, bool, Option<usize>)> = HashMap::new();
    let mut unsettled_degraded_days: HashSet<String> = HashSet::new();
    let mut unsettled_deg_hours: Vec<i64> = Vec::new();
    let mut unsettled_major_degs: Vec<(i64, Option<usize>)> = Vec::new();
    let mut last_major_deg_h: Option<i64> = None;

    for (&hk, rec) in hourly_buckets {
        if hk < min_horizon_h || hk > cur_h + 1 {
            continue;
        }
        let (total_s, gem_s, p3_s, _, _) = extract_bucket_counts(rec);
        let steps_v = match pf {
            "3p" => p3_s,
            "gemini" => gem_s,
            _ => total_s,
        };
        let (is_major_deg, _is_t1_single) = is_major_degradation_rec(rec);
        let deg_at_v = if is_major_deg {
            rec.degraded_at.filter(|&v| v > 0)
        } else {
            None
        };

        if is_major_deg && last_major_deg_h.map_or(true, |prev| hk > prev) {
            last_major_deg_h = Some(hk);
        }

        if steps_v > 0 || is_major_deg {
            all_parsed.insert(hk, (steps_v, is_major_deg, deg_at_v));
        }

        if hk > max_settled_h {
            if is_major_deg {
                unsettled_degraded_days.insert(day_of_hour(hk));
                unsettled_deg_hours.push(hk);
                unsettled_major_degs.push((hk, deg_at_v));
            }
            continue;
        }

        if steps_v == 0 && !is_major_deg {
            continue;
        }
        settled_map.insert(hk, (steps_v, is_major_deg, deg_at_v));
    }

    unsettled_major_degs.sort_by_key(|item| item.0);
    for (uhk, u_at) in &mut unsettled_major_degs {
        if u_at.is_none() {
            let win_sum: usize = (*uhk - 23..=*uhk)
                .filter_map(|h| all_parsed.get(&h).map(|v| v.0))
                .sum();
            if win_sum > 0 {
                *u_at = Some(win_sum);
            }
        }
    }

    // 1) Refutation recovery window strictly after last_major_deg_h
    let recov_min_h = match last_major_deg_h {
        Some(h) => h + 1,
        None => min_horizon_h.max(cur_h - 48),
    };
    let mut clean_map: HashMap<i64, usize> = HashMap::new();
    for (&hk, &(steps_v, is_major_deg, _)) in &all_parsed {
        if hk < cur_h && hk >= recov_min_h && !is_major_deg && steps_v > 0 {
            clean_map.insert(hk, steps_v);
        }
    }
    let (recov_steps, recov_hours) = best_24h_clean_window(&clean_map);

    // 2) Recent cross-midnight bridge window (<=48h and must include unsettled hours)
    let bridge_min_h = match last_major_deg_h {
        Some(h) => (cur_h - 48).max(h + 1),
        None => cur_h - 48,
    };
    let mut bridge_map: HashMap<i64, usize> = HashMap::new();
    for (&hk, &(steps_v, is_major_deg, _)) in &all_parsed {
        if hk >= bridge_min_h && hk < cur_h && !is_major_deg && steps_v > 0 {
            bridge_map.insert(hk, steps_v);
        }
    }
    let bridge_has_unsettled = bridge_map
        .keys()
        .max()
        .map_or(false, |&max_bk| max_bk > max_settled_h);
    let (bridge_steps, bridge_hours) = if bridge_has_unsettled {
        best_24h_clean_window(&bridge_map)
    } else {
        (0, 0)
    };

    if settled_map.is_empty() {
        return TimeDecayedRecords {
            daily_peaks: Vec::new(),
            settled_day_count: 0,
            has_unsettled_major_deg: !unsettled_deg_hours.is_empty(),
            unsettled_major_degs,
            recov_steps,
            recov_hours,
            bridge_steps,
            bridge_hours,
            bridge_has_unsettled,
        };
    }

    let touches_unsettled_deg = |h_val: i64| -> bool {
        unsettled_deg_hours
            .iter()
            .any(|&u_hk| h_val >= u_hk - 23 && h_val <= u_hk)
    };

    let mut day_own_steps: HashMap<String, usize> = HashMap::new();
    let mut day_first_deg_h: HashMap<String, i64> = HashMap::new();
    let mut day_last_deg_h: HashMap<String, i64> = HashMap::new();
    let mut day_last_active_h: HashMap<String, i64> = HashMap::new();

    for (&hk, &(steps_v, is_deg, _)) in &settled_map {
        let d_str = day_of_hour(hk);
        *day_own_steps.entry(d_str.clone()).or_insert(0) += steps_v;
        day_last_active_h
            .entry(d_str.clone())
            .and_modify(|prev| {
                if hk > *prev {
                    *prev = hk;
                }
            })
            .or_insert(hk);
        if is_deg {
            day_first_deg_h
                .entry(d_str.clone())
                .and_modify(|prev| {
                    if hk < *prev {
                        *prev = hk;
                    }
                })
                .or_insert(hk);
            day_last_deg_h
                .entry(d_str)
                .and_modify(|prev| {
                    if hk > *prev {
                        *prev = hk;
                    }
                })
                .or_insert(hk);
        }
    }

    let mut day_post_deg_hours: HashMap<String, usize> = HashMap::new();
    let mut day_post_deg_steps: HashMap<String, usize> = HashMap::new();
    let mut day_post_deg_touched_unsettled: HashSet<String> = HashSet::new();

    for (&hk, &(steps_v, is_deg, _)) in &settled_map {
        let d_str = day_of_hour(hk);
        let Some(&last_deg) = day_last_deg_h.get(&d_str) else {
            continue;
        };
        if unsettled_degraded_days.contains(&d_str) {
            continue;
        }
        if hk > last_deg && !is_deg && steps_v > 0 {
            if touches_unsettled_deg(hk) {
                day_post_deg_touched_unsettled.insert(d_str.clone());
            }
            *day_post_deg_hours.entry(d_str.clone()).or_insert(0) += 1;
            *day_post_deg_steps.entry(d_str).or_insert(0) += steps_v;
        }
    }

    let min_h = *settled_map.keys().min().unwrap();
    let max_h = *settled_map.keys().max().unwrap();
    let scan_end = (max_h + 23).min(max_settled_h);

    let mut contaminated_hours: HashSet<i64> = HashSet::new();
    for h in min_h..=scan_end {
        let d_str = day_of_hour(h);
        if let Some(&first_deg) = day_first_deg_h.get(&d_str) {
            if h >= first_deg {
                contaminated_hours.insert(h);
            }
        }
    }

    // BTreeMap keeps daily peaks sorted chronologically by date
    let mut by_day: BTreeMap<String, (usize, Option<usize>)> = BTreeMap::new();
    let mut win_steps = 0usize;
    let mut bad_in_win = 0usize;

    for end_h in min_h..=scan_end {
        let enter_rec = settled_map.get(&end_h).copied();
        if let Some((s, _, _)) = enter_rec {
            win_steps += s;
        }
        if contaminated_hours.contains(&end_h) || enter_rec.map_or(false, |(_, d, _)| d) {
            bad_in_win += 1;
        }

        let leave_h = end_h - 24;
        if leave_h >= min_h {
            let leave_rec = settled_map.get(&leave_h).copied();
            if let Some((s, _, _)) = leave_rec {
                win_steps = win_steps.saturating_sub(s);
            }
            if contaminated_hours.contains(&leave_h) || leave_rec.map_or(false, |(_, d, _)| d) {
                bad_in_win = bad_in_win.saturating_sub(1);
            }
        }

        let d_str = day_of_hour(end_h);
        if let Some((_, true, deg_at_opt)) = enter_rec {
            let deg_load = deg_at_opt.unwrap_or(win_steps);
            if deg_load > 0 {
                let slot = by_day.entry(d_str).or_insert((0, None));
                slot.1 = pick_preferred_deg_at(slot.1, Some(deg_load), eff_deg_min);
            }
            continue;
        }

        if win_steps == 0 {
            continue;
        }

        if bad_in_win == 0
            && day_own_steps.get(&d_str).copied().unwrap_or(0) > 0
            && !unsettled_degraded_days.contains(&d_str)
            && !touches_unsettled_deg(end_h)
        {
            let slot = by_day.entry(d_str).or_insert((0, None));
            if win_steps > slot.0 {
                slot.0 = win_steps;
            }
        }
    }

    let post_deg_min_floor = if eff_deg_min < 400 {
        (eff_deg_min * 3).min(1200)
    } else {
        1200
    };

    let mut daily_peaks = Vec::with_capacity(by_day.len());
    for (d_str, (mut safe_s, deg_at)) in by_day {
        if let Some(d) = deg_at {
            safe_s = safe_s.min(d.saturating_sub(1));
        }
        let age_days = match day_last_active_h.get(&d_str) {
            Some(&last_act_h) => ((now_ts - ((last_act_h + 1) as f64) * 3600.0) / 86400.0).max(0.0),
            None => 1.0,
        };
        let weight = 0.5_f64.powf(age_days / hl);
        let mut post_deg_safe_steps = 0usize;
        if let Some(d) = deg_at {
            if !unsettled_degraded_days.contains(&d_str)
                && !day_post_deg_touched_unsettled.contains(&d_str)
            {
                let post_h_cnt = day_post_deg_hours.get(&d_str).copied().unwrap_or(0);
                let post_steps = day_post_deg_steps.get(&d_str).copied().unwrap_or(0);
                let needed = post_deg_min_floor.max(((d as f64) * 1.5) as usize);
                if post_h_cnt >= 3 && post_steps >= needed {
                    post_deg_safe_steps = post_steps;
                }
            }
        }
        daily_peaks.push(DailyPeak {
            date: d_str,
            safe_steps: safe_s,
            degraded_at: deg_at,
            post_deg_safe_steps,
            age_days: (age_days * 10000.0).round() / 10000.0,
            weight,
        });
    }

    let settled_day_count = daily_peaks.len();
    TimeDecayedRecords {
        daily_peaks,
        settled_day_count,
        has_unsettled_major_deg: !unsettled_deg_hours.is_empty(),
        unsettled_major_degs,
        recov_steps,
        recov_hours,
        bridge_steps,
        bridge_hours,
        bridge_has_unsettled,
    }
}

fn evaluate_account_history(
    daily_peaks: &[DailyPeak],
    b_alert: usize,
    deg_min: usize,
    tier_floor: usize,
    low_load_min: usize,
    norm_tier: &str,
) -> (f64, f64, usize, Option<usize>, String) {
    let mut latest_high_deg_date = String::new();
    let mut latest_high_deg_steps: Option<usize> = None;
    let mut valid_safe_days: Vec<(f64, usize)> = Vec::new();
    let post_ref = if norm_tier.is_empty() || norm_tier == "ultra" {
        b_alert
    } else {
        b_alert.min(tier_floor.max(deg_min * 3))
    };

    for rec in daily_peaks {
        let weight = rec.weight.max(1e-6);
        match rec.degraded_at {
            None => {
                if rec.safe_steps > 0 {
                    valid_safe_days.push((weight, rec.safe_steps));
                }
                if let Some(hd) = latest_high_deg_steps {
                    if rec.date > latest_high_deg_date && rec.safe_steps >= hd {
                        latest_high_deg_steps = None;
                        latest_high_deg_date.clear();
                    }
                }
            }
            Some(deg_at) => {
                let d_val = deg_at.max(1);
                if d_val >= deg_min {
                    latest_high_deg_date = rec.date.clone();
                    latest_high_deg_steps = Some(d_val);
                }
                if rec.post_deg_safe_steps >= post_ref.max(d_val) {
                    valid_safe_days.push((weight, rec.post_deg_safe_steps));
                    if let Some(hd) = latest_high_deg_steps {
                        if rec.date >= latest_high_deg_date && rec.post_deg_safe_steps >= hd {
                            latest_high_deg_steps = None;
                            latest_high_deg_date.clear();
                        }
                    }
                }
            }
        }
    }

    if valid_safe_days.is_empty() {
        return (0.0, 0.0, 0, latest_high_deg_steps, latest_high_deg_date);
    }

    let max_wp = valid_safe_days
        .iter()
        .map(|&(w, p)| w * (p as f64))
        .fold(0.0_f64, f64::max);
    let min_keep = (low_load_min as f64).max(0.25 * max_wp);
    let filtered: Vec<(f64, usize)> = valid_safe_days
        .iter()
        .copied()
        .filter(|&(_, p)| (p as f64) >= min_keep)
        .collect();
    let chosen = if filtered.is_empty() {
        &valid_safe_days
    } else {
        &filtered
    };

    let w_own: f64 = chosen.iter().map(|&(w, _)| w).sum();
    if w_own <= 0.0 {
        return (0.0, 0.0, 0, latest_high_deg_steps, latest_high_deg_date);
    }
    let own_est = chosen.iter().map(|&(w, p)| w * (p as f64)).sum::<f64>() / w_own;
    (
        own_est,
        w_own,
        own_est.round().max(0.0) as usize,
        latest_high_deg_steps,
        latest_high_deg_date,
    )
}

#[allow(clippy::too_many_arguments)]
fn compute_same_tier_peer_prior(
    norm_tier: &str,
    self_low: &str,
    all_buckets: &HashMap<String, HashMap<i64, HourlyBucket>>,
    account_tiers: &HashMap<String, String>,
    now_ts: f64,
    b_alert: usize,
    deg_min: usize,
    tier_floor: usize,
    low_load_min: usize,
    half_life_days: f64,
) -> f64 {
    if !matches!(norm_tier, "ultra" | "pro" | "free") {
        return 0.0;
    }

    let mut tiers_by_low: HashMap<String, &'static str> = HashMap::new();
    for (k, raw_t) in account_tiers {
        let masked = mask_short_account(k);
        let kl = if masked.is_empty() {
            k.trim().to_ascii_lowercase()
        } else {
            masked.to_ascii_lowercase()
        };
        let nt = normalize_tier_norm(raw_t);
        if !kl.is_empty() && !nt.is_empty() {
            tiers_by_low.insert(kl, nt);
        }
    }

    let mut peer_ests = Vec::new();
    for (p_acct, p_buckets) in all_buckets {
        let masked_p = mask_short_account(p_acct);
        let pl = if masked_p.is_empty() {
            p_acct.trim().to_ascii_lowercase()
        } else {
            masked_p.to_ascii_lowercase()
        };
        if pl.is_empty() || (!self_low.is_empty() && pl == self_low) {
            continue;
        }
        if tiers_by_low.get(&pl).copied() != Some(norm_tier) {
            continue;
        }
        if p_buckets.is_empty() {
            continue;
        }
        let p_rec = compute_account_time_decayed_records(
            p_buckets,
            now_ts,
            "all",
            half_life_days,
            deg_min,
        );
        if p_rec.has_unsettled_major_deg {
            continue;
        }
        let (p_est, p_w, _p_pk, p_deg_steps, p_deg_date) = evaluate_account_history(
            &p_rec.daily_peaks,
            b_alert,
            deg_min,
            tier_floor,
            low_load_min,
            norm_tier,
        );
        if let Some(pd) = p_deg_steps {
            if pd < b_alert {
                let recent_deg = p_rec
                    .daily_peaks
                    .iter()
                    .any(|r| r.date == p_deg_date && r.age_days <= 7.0);
                if recent_deg {
                    continue;
                }
            }
        }
        if p_w > 0.0 && p_est > 0.0 {
            peer_ests.push(p_est);
        }
    }

    if peer_ests.is_empty() {
        0.0
    } else {
        peer_ests.iter().sum::<f64>() / (peer_ests.len() as f64)
    }
}

fn collect_own_hourly_buckets(
    account_label: &str,
    all_buckets: &HashMap<String, HashMap<i64, HourlyBucket>>,
    deg_min: usize,
) -> HashMap<i64, HourlyBucket> {
    let masked = mask_short_account(account_label);
    let target_low = if masked.is_empty() {
        account_label.trim().to_ascii_lowercase()
    } else {
        masked.to_ascii_lowercase()
    };
    if target_low.is_empty() {
        return HashMap::new();
    }
    let mut merged: HashMap<i64, HourlyBucket> = HashMap::new();
    for (k, hmap) in all_buckets {
        let mk = mask_short_account(k);
        let kl = if mk.is_empty() {
            k.trim().to_ascii_lowercase()
        } else {
            mk.to_ascii_lowercase()
        };
        if kl != target_low {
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
                    prev.deg_kind = crate::ledger::merge_degraded_kind(
                        &prev.deg_kind,
                        &rec.deg_kind,
                        m_deg,
                    );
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

/// Compute six-layer adaptive 24h step protection limits with plain-Chinese explanations.
pub fn compute_adaptive_steps_v2(
    input: &AdaptiveStepsInput,
    all_buckets: &HashMap<String, HashMap<i64, HourlyBucket>>,
    account_tiers: &HashMap<String, String>,
) -> AdaptiveStepsResult {
    let b_alert = input.base_alert.max(50);
    let b_warn = input.base_warn.clamp(1, b_alert - 1);
    let warn_ratio = ((b_warn as f64) / (b_alert as f64)).clamp(0.50, 0.95);
    let hl = HALF_LIFE_DAYS;

    let masked_self = mask_short_account(&input.account_label);
    let self_low = if masked_self.is_empty() {
        input.account_label.trim().to_ascii_lowercase()
    } else {
        masked_self.to_ascii_lowercase()
    };

    // Resolve tier (prefer explicit input.account_tier, fallback to account_tiers map)
    let tier_source = if !normalize_tier_norm(&input.account_tier).is_empty() {
        input.account_tier.as_str()
    } else {
        account_tiers
            .iter()
            .find(|(k, _)| {
                let mk = mask_short_account(k);
                let kl = if mk.is_empty() {
                    k.trim().to_ascii_lowercase()
                } else {
                    mk.to_ascii_lowercase()
                };
                !self_low.is_empty() && kl == self_low
            })
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    };

    let (norm_tier, deg_min, tier_floor, tier_cap, low_load_min) =
        resolve_tier_params(tier_source, b_alert);
    let tier_label = tier_display_label(norm_tier);

    let calc_warn = |alert_val: usize| -> usize {
        let raw = (((alert_val as f64) * warn_ratio) / 10.0).round() * 10.0;
        (raw.max(1.0) as usize).clamp(1, alert_val.saturating_sub(1).max(1))
    };

    let own_hourly = collect_own_hourly_buckets(&input.account_label, all_buckets, deg_min);

    // 1. 24h raw & effective weighted steps (1:1 Python core/adaptive_steps.py:696 — bucket-based first, live fallback when empty)
    let (total_24h_bucket, _gem_24h, _p3_24h) = sum_24h_pools(&own_hourly, input.now_ts);
    let (_, bucket_weighted_24h) = compute_effective_weighted_steps(&own_hourly, input.now_ts, "all");
    let live_weighted_24h = compute_live_input_weighted_steps(input);
    let effective_weighted_24h = if bucket_weighted_24h > 0 {
        bucket_weighted_24h
    } else if input.current_24h_steps > 0 {
        live_weighted_24h
    } else {
        0
    };
    let eff_live_24h = if input.current_24h_steps > 0 {
        input.current_24h_steps
    } else {
        total_24h_bucket
    };

    // 2. All-account time-decayed history & recovery window
    let own_rec = compute_account_time_decayed_records(&own_hourly, input.now_ts, "all", hl, deg_min);
    let settled_day_count = own_rec.settled_day_count;
    let has_unsettled_major_deg = own_rec.has_unsettled_major_deg;
    let mut recov_steps = own_rec.recov_steps;
    let mut recov_hours = own_rec.recov_hours;
    let mut bridge_steps = own_rec.bridge_steps;
    let mut bridge_hours = own_rec.bridge_hours;
    let mut bridge_has_unsettled = own_rec.bridge_has_unsettled;

    // Safety iron rule: active degradation strictly locks out recovery refutation and bridge relaxation
    let live_grade_deg = matches!(input.live_grade.as_str(), "T1" | "T2" | "T3");
    let live_is_degraded = input.current_24h_has_degradation || live_grade_deg;
    if live_is_degraded {
        recov_steps = 0;
        recov_hours = 0;
        bridge_steps = 0;
        bridge_hours = 0;
        bridge_has_unsettled = false;
    }

    let (own_est, w_own, hist_safe_peak, mut latest_high_deg_steps, latest_deg_date) =
        evaluate_account_history(
            &own_rec.daily_peaks,
            b_alert,
            deg_min,
            tier_floor,
            low_load_min,
            norm_tier,
        );
    let latest_high_deg_age_days = if latest_high_deg_steps.is_some() && !latest_deg_date.is_empty()
    {
        own_rec
            .daily_peaks
            .iter()
            .find(|r| r.date == latest_deg_date)
            .map(|r| r.age_days)
    } else {
        None
    };

    let eff_base_alert = b_alert.min(tier_cap);
    let eff_cap = if w_own < 1.2 && !norm_tier.is_empty() {
        tier_cap.min(4200)
    } else {
        tier_cap
    };

    // Expire settled high-load degradation (>7 days old) BEFORE merging unsettled degradations
    if let (Some(hd), Some(age_d)) = (latest_high_deg_steps, latest_high_deg_age_days) {
        if hd >= eff_base_alert && age_d > 7.0 {
            latest_high_deg_steps = None;
        }
    }

    // Merge unsettled high-load account-wide degradation (>= deg_min)
    let mut unsettled_high_deg: Option<usize> = None;
    for &(_uhk, u_at) in &own_rec.unsettled_major_degs {
        if let Some(u) = u_at {
            if u >= deg_min {
                unsettled_high_deg = pick_preferred_deg_at(unsettled_high_deg, Some(u), deg_min);
            }
        }
    }

    let mut active_deg_steps = latest_high_deg_steps;
    let mut refute_deg_steps = latest_high_deg_steps;
    if let Some(uhd) = unsettled_high_deg {
        match active_deg_steps {
            None => {
                active_deg_steps = Some(uhd);
                refute_deg_steps = Some(uhd);
            }
            Some(prev_ad) => {
                active_deg_steps = Some(prev_ad.min(uhd));
                refute_deg_steps = Some(refute_deg_steps.unwrap_or(prev_ad).max(uhd));
            }
        }
    }

    // 3. Hard tightening (< eff_base_alert) or smooth high-load fallback cap (>= eff_base_alert)
    let mut eff_alert = eff_base_alert;
    let mut mode = "default".to_string();
    let mut tightening_lifted = false;
    let mut high_deg_capped = false;
    let mut high_deg_lifted = false;
    let mut high_deg_ref_steps = 0usize;
    let mut used_bridge = false;
    let mut used_peer_cold = false;
    let mut used_peer_blend = false;
    let mut peer_prior_peak = 0usize;
    let mut peer_weight_pct = 0i32;

    let mut has_active_tightening = false;
    let mut tight_alert = eff_base_alert;
    if let Some(ad) = active_deg_steps {
        if ad < eff_base_alert {
            let tight_raw = ((((ad as f64) * 0.85) / 50.0).floor() * 50.0).max(0.0) as usize;
            tight_alert = tight_raw.min(eff_base_alert).max(tier_floor);
            has_active_tightening = tight_alert < eff_base_alert;
        }
    }

    if has_active_tightening {
        let refute_base = refute_deg_steps.or(active_deg_steps).unwrap_or(0);
        let refute_th = eff_base_alert.max(refute_base.saturating_mul(2));
        if !live_is_degraded && recov_hours >= 3 && recov_steps >= refute_th {
            tightening_lifted = true;
            has_active_tightening = false;
            mode = "default".to_string();
            eff_alert = eff_base_alert;
        } else {
            mode = "adaptive_down".to_string();
            eff_alert = tight_alert;
        }
    } else if let Some(ad) = active_deg_steps {
        let refute_high_base = refute_deg_steps.unwrap_or(ad);
        let refute_high_th = if has_unsettled_major_deg {
            eff_base_alert.max(((refute_high_base as f64) * 1.15).ceil() as usize)
        } else {
            eff_base_alert.max(refute_high_base)
        };
        if !live_is_degraded && recov_hours >= 3 && recov_steps >= refute_high_th {
            high_deg_lifted = true;
            active_deg_steps = None;
        } else {
            high_deg_capped = true;
            high_deg_ref_steps = ad;
            let high_deg_raw = ((((ad as f64) * 0.85) / 50.0).floor() * 50.0).max(0.0) as usize;
            let high_deg_cap = high_deg_raw.min(eff_cap).max(eff_base_alert);
            let target_hd = if ad >= eff_base_alert && w_own > 0.0 && own_est > (eff_base_alert as f64) {
                let own_ceil_hd = (((own_est * 1.15) / 100.0).ceil() * 100.0) as usize;
                eff_cap.min(own_ceil_hd.max(eff_base_alert)).min(high_deg_cap)
            } else {
                eff_base_alert
            };
            eff_alert = eff_base_alert.max(target_hd);
            mode = if eff_alert > eff_base_alert {
                "adaptive_up".to_string()
            } else {
                "default".to_string()
            };
        }
    }

    // 4. Same-tier peer weak prior & own time-decayed capacity calibration
    let can_use_peer = matches!(norm_tier, "ultra" | "pro" | "free")
        && !has_active_tightening
        && !tightening_lifted
        && !high_deg_capped
        && active_deg_steps.is_none()
        && !has_unsettled_major_deg
        && !live_is_degraded;
    let mut peer_est = 0.0_f64;
    let mut w_peer = 0.0_f64;
    if can_use_peer {
        peer_est = compute_same_tier_peer_prior(
            norm_tier,
            &self_low,
            all_buckets,
            account_tiers,
            input.now_ts,
            eff_base_alert,
            deg_min,
            tier_floor,
            low_load_min,
            hl,
        );
        if peer_est > 0.0 {
            peer_prior_peak = peer_est.round().max(0.0) as usize;
            w_peer = 0.25 / (1.0 + (w_own / 0.8));
            peer_weight_pct = (w_peer * 100.0).round() as i32;
        }
    }

    if !has_active_tightening
        && !tightening_lifted
        && active_deg_steps.is_none()
        && eff_cap > eff_base_alert
    {
        if w_own > 0.0 {
            let own_ceil = eff_base_alert.max((((own_est * 1.15) / 100.0).ceil() * 100.0) as usize);
            if peer_est > 0.0 && w_peer > 0.0 {
                let blended = own_est * (1.0 - w_peer) + peer_est * w_peer;
                let mut raw_target = (((blended * 1.15) / 100.0).ceil() * 100.0) as usize;
                // Hard anti-inflation guard: peer prior NEVER pushes alert above own_ceil
                raw_target = raw_target.min(own_ceil);
                if raw_target > eff_base_alert {
                    eff_alert = eff_cap.min(eff_base_alert.max(raw_target));
                    if eff_alert > eff_base_alert {
                        mode = "adaptive_up".to_string();
                        used_peer_blend = true;
                    }
                }
            } else if own_est > (eff_base_alert as f64) {
                let raw_target = (((own_est * 1.15) / 100.0).ceil() * 100.0) as usize;
                eff_alert = eff_cap.min(eff_base_alert.max(raw_target));
                if eff_alert > eff_base_alert {
                    mode = "adaptive_up".to_string();
                }
            }
        } else if peer_est > 0.0 && w_peer > 0.0 {
            let prior_base = (eff_base_alert as f64) * (1.0 - w_peer) + peer_est * w_peer;
            let cold_target = ((prior_base / 100.0).round() * 100.0).max(0.0) as usize;
            if cold_target > eff_base_alert {
                eff_alert = eff_cap.min(cold_target);
                if eff_alert > eff_base_alert {
                    mode = "adaptive_up".to_string();
                    used_peer_cold = true;
                }
            }
        }
    }

    // 5. Cross-midnight conservative smooth bridge
    let not_brand_new = settled_day_count >= 1 || tightening_lifted;
    if !live_is_degraded
        && mode != "adaptive_down"
        && !has_active_tightening
        && !high_deg_capped
        && not_brand_new
        && bridge_has_unsettled
        && bridge_hours >= 6
        && bridge_steps > eff_alert
    {
        let maturity = (((bridge_hours as f64) - 3.0) / 18.0).clamp(0.0, 0.70);
        let bridge_raw = ((((bridge_steps as f64) * maturity) / 100.0).ceil() * 100.0) as usize;
        let bridge_val = eff_cap.min(bridge_raw);
        if bridge_val > eff_alert {
            eff_alert = bridge_val;
            mode = "adaptive_up".to_string();
            used_bridge = true;
        }
    }

    // 6. 5h / weekly quota headroom estimation, low-quota tightening & ample-quota soft reminder
    let last_1h_steps = input
        .last_1h_steps
        .unwrap_or_else(|| estimate_last_1h_steps(&own_hourly, input.now_ts));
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
                    let wk_buf = ((wk.max(0.0) * 30.0).round().max(0.0) as usize).max(100);
                    tight_cands.push(wk_buf);
                }
            }
        }
        let eff_buf = tight_cands.into_iter().min().unwrap_or(50).max(50);
        let pre_alert = eff_alert;
        let candidate_alert = tier_floor.max(eff_live_24h.saturating_add(eff_buf));
        let new_alert = pre_alert.min(candidate_alert);
        if new_alert < pre_alert {
            eff_alert = new_alert;
            low_quota_tightened = true;
            if eff_alert < eff_base_alert {
                mode = "adaptive_down".to_string();
            } else if eff_alert == eff_base_alert && mode == "adaptive_up" {
                mode = "default".to_string();
            }
        }
    }

    let eff_warn = calc_warn(eff_alert);

    let live_grade_is_t0 = input.live_grade.is_empty() || input.live_grade == "T0";
    let soft_over_limit = live_grade_is_t0
        && !live_is_degraded
        && !input.will_exhaust_before_reset
        && !low_quota_tightened
        && !has_active_tightening
        && !high_deg_capped
        && !has_unsettled_major_deg
        && input
            .five_hour_pct
            .map_or(false, |v| v.is_finite() && v >= 50.0)
        && input
            .weekly_pct
            .map_or(true, |v| v.is_finite() && v >= 50.0)
        && eff_live_24h >= eff_alert;

    // 7. Plain-Chinese note & detail_lines (zero math jargon, 1:1 with core/adaptive_steps.py)
    let tier_text = if tier_label.is_empty() {
        "同档位"
    } else {
        tier_label
    };
    let relax_tail = if eff_cap > eff_base_alert {
        "，连续稳跑后会自动放宽"
    } else {
        ""
    };
    let note = if low_quota_tightened {
        "当前 5 小时或本周余量偏低，已主动收紧提醒线保护额度".to_string()
    } else if high_deg_capped {
        if eff_alert > eff_base_alert {
            format!("近期在 {high_deg_ref_steps} 步遇异常，保护线已回落保护至 {eff_alert} 步{relax_tail}")
        } else {
            format!("近期在 {high_deg_ref_steps} 步遇异常，保护线暂守默认 {eff_base_alert} 步{relax_tail}")
        }
    } else if mode == "adaptive_down" {
        format!("近期曾出现限流/掉缓存，保护线已自动收紧至 {eff_alert} 步，连续稳跑后会自动放宽")
    } else if tightening_lifted && mode == "default" {
        format!("近期已连续健康跑过 {recov_steps} 步，已解除历史旧收紧，恢复默认保护线")
    } else if high_deg_lifted && mode == "default" {
        format!("近期已连续健康跑过 {recov_steps} 步，已解除高位异常保护，恢复默认保护线")
    } else if mode == "adaptive_up" {
        if used_bridge {
            format!("近期已连续稳跑 {bridge_hours} 小时（共 {bridge_steps} 步），保护线已平滑放宽至 {eff_alert} 步")
        } else if used_peer_cold {
            format!("本号记录尚少，暂按同为 {tier_text} 账号近期表现（{peer_weight_pct}% 参考）温和起步")
        } else if used_peer_blend {
            format!("结合本号近期表现与同为 {tier_text} 账号的参考（占 {peer_weight_pct}%）自动调整")
        } else {
            format!("按近期稳跑记录（约 {hist_safe_peak} 步）自动放宽，越近的日子权重越高")
        }
    } else {
        "初始建议值，积累近期稳跑记录后会自动校准".to_string()
    };

    let mut detail_lines = vec![note.clone()];
    if low_quota_tightened && high_deg_capped && high_deg_ref_steps > 0 {
        detail_lines.push(format!("近期在 {high_deg_ref_steps} 步遇异常，当前同步回落保护"));
    }
    if peer_prior_peak > 0 && peer_weight_pct > 0 && !used_peer_cold {
        detail_lines.push(format!(
            "同为 {tier_text} 账号近期稳跑约 {peer_prior_peak} 步（当前参考占比 {peer_weight_pct}%）"
        ));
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
            detail_lines.push(format!(
                "受本周余量封顶，按当前消耗速度预计还可跑约 {qh} 步"
            ));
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
        hist_safe_peak,
        peer_prior_peak,
        peer_weight_pct,
        effective_weighted_24h,
        quota_headroom,
        soft_over_limit,
        low_quota_tightened,
        high_deg_capped,
        high_deg_ref_steps,
        detail_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_overlap_settled_window_excludes_live_24h() {
        let now_ts: f64 = 1_760_000_000.0;
        let cur_h = (now_ts / 3600.0).floor() as i64;
        // Put 2500 steps purely inside the unsettled live 24h window -> must NOT chase Day 1 adaptive_up
        let mut own = HashMap::new();
        own.insert(
            cur_h - 2,
            HourlyBucket {
                steps: 2500,
                ..Default::default()
            },
        );
        let mut all = HashMap::new();
        all.insert("al***3".to_string(), own);
        let mut tiers = HashMap::new();
        tiers.insert("al***3".to_string(), "ultra".to_string());

        let input = AdaptiveStepsInput {
            account_label: "al***3".to_string(),
            account_tier: "ultra".to_string(),
            base_warn: 960,
            base_alert: 1200,
            current_24h_steps: 2500,
            quota_family: "gemini".to_string(),
            now_ts,
            ..Default::default()
        };
        let res = compute_adaptive_steps_v2(&input, &all, &tiers);
        assert_eq!(res.mode, "default");
        assert_eq!(res.alert_limit, 1200);
        assert_eq!(res.hist_safe_peak, 0);
    }

    #[test]
    fn half_life_decay_weights_recent_days_higher_than_old_days() {
        let now_ts: f64 = 1_760_000_000.0;
        let max_settled_h = ((now_ts - 86400.0) / 3600.0).floor() as i64 - 1;
        let mut own = HashMap::new();
        // Recent settled day (~2 days old): 1600 steps
        own.insert(
            max_settled_h - 12,
            HourlyBucket {
                steps: 1600,
                ..Default::default()
            },
        );
        // Old settled day (~9 days old, ~2 half-lives older): 3200 steps
        own.insert(
            max_settled_h - 24 * 7 - 12,
            HourlyBucket {
                steps: 3200,
                ..Default::default()
            },
        );

        let mut all = HashMap::new();
        all.insert("al***3".to_string(), own);
        let mut tiers = HashMap::new();
        tiers.insert("al***3".to_string(), "ultra".to_string());

        let input = AdaptiveStepsInput {
            account_label: "al***3".to_string(),
            account_tier: "ultra".to_string(),
            base_warn: 960,
            base_alert: 1200,
            now_ts,
            ..Default::default()
        };
        let res = compute_adaptive_steps_v2(&input, &all, &tiers);
        assert_eq!(res.mode, "adaptive_up");
        // Weighted average of 1600 (weight ~1.0) and 3200 (weight ~0.25) -> ~1920, much closer to 1600 than 2400
        assert!(res.hist_safe_peak > 1650 && res.hist_safe_peak < 2200, "peak={}", res.hist_safe_peak);
        assert!(res.alert_limit >= 2200);
    }

    #[test]
    fn light_discount_and_cold_input_weighting_and_low_quota_tightening() {
        let now_ts: f64 = 1_760_000_000.0;
        let cur_h = (now_ts / 3600.0).floor() as i64;
        let mut own = HashMap::new();
        own.insert(
            cur_h,
            HourlyBucket {
                steps: 200,
                light_steps: 100, // 0.75x => 200 - 25 = 175
                third_party_steps: 0,
                uncached_k: 15_000, // avg 75K/step => mult = 1.0 + (75-25)/50 = 2.0x => 350
                ..Default::default()
            },
        );
        let mut all = HashMap::new();
        all.insert("al***3".to_string(), own);
        let tiers = HashMap::new();

        let input = AdaptiveStepsInput {
            account_label: "al***3".to_string(),
            account_tier: "ultra".to_string(),
            base_warn: 960,
            base_alert: 1200,
            current_24h_steps: 700,
            five_hour_pct: Some(10.0), // <= 15% triggers low quota tightening
            now_ts,
            ..Default::default()
        };
        let res = compute_adaptive_steps_v2(&input, &all, &tiers);
        assert_eq!(res.effective_weighted_24h, 350);
        assert!(res.low_quota_tightened);
        assert!(res.alert_limit < 1200);
        assert_eq!(res.mode, "adaptive_down");
    }

    #[test]
    fn high_deg_caps_relaxed_limit_and_t1_single_does_not_tighten() {
        let now_ts: f64 = 1_760_000_000.0;
        let max_settled_h = ((now_ts - 86400.0) / 3600.0).floor() as i64 - 1;

        // 1. t1_single must NOT trigger tightening
        let mut own_single = HashMap::new();
        own_single.insert(
            max_settled_h - 4,
            HourlyBucket {
                steps: 600,
                degraded: false,
                deg_kind: "t1_single".to_string(),
                ..Default::default()
            },
        );
        let mut all1 = HashMap::new();
        all1.insert("al***3".to_string(), own_single);
        let input = AdaptiveStepsInput {
            account_label: "al***3".to_string(),
            account_tier: "ultra".to_string(),
            base_warn: 960,
            base_alert: 1200,
            now_ts,
            ..Default::default()
        };
        let res1 = compute_adaptive_steps_v2(&input, &all1, &HashMap::new());
        assert_eq!(res1.mode, "default");
        assert_eq!(res1.alert_limit, 1200);

        // 2. High-load degradation at 2000 steps caps high historical peak (3000) to floor(2000*0.85/50)*50 = 1700
        let mut own_hd = HashMap::new();
        own_hd.insert(
            max_settled_h - 60,
            HourlyBucket {
                steps: 3000,
                ..Default::default()
            },
        );
        own_hd.insert(
            max_settled_h - 4,
            HourlyBucket {
                steps: 200,
                degraded: true,
                degraded_at: Some(2000),
                deg_kind: "t2".to_string(),
                ..Default::default()
            },
        );
        let mut all2 = HashMap::new();
        all2.insert("al***3".to_string(), own_hd);
        let res2 = compute_adaptive_steps_v2(&input, &all2, &HashMap::new());
        assert!(res2.high_deg_capped);
        assert_eq!(res2.high_deg_ref_steps, 2000);
        assert_eq!(res2.alert_limit, 1700);
    }
}
