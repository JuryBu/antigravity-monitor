//! Dynamic cache freshness statistics, 1:1 aligned with `core/monitor/freshness_stats.py`.
//!
//! Per model family, gap buckets keep exponentially decayed `(hit, miss)` counts of physical cache
//! outcomes between consecutive cacheable steps. The survival curve is the Beta-Binomial posterior
//! mean per bucket (logistic cold-start prior, `kappa0 = 6`) made non-increasing by weighted PAVA.
//! Derived boundaries:
//! - `t_safe`: first gap where the lower confidence band drops below 0.80.
//! - `t_exp`: first gap where the upper confidence band drops below 0.40.
//! - `g_idle`: earliest gap where a single miss is attributable to natural expiry with
//!   `P_nat >= 0.85`, floored at 120s.
//!
//! Persistence is a small sidecar (`fresh_stats_v1.json`) holding only counts, a watermark and
//! FNV-1a hashes of conversation ids (no plain ids, titles or account data).

use std::path::Path;

use serde_json::{json, Map, Value};

pub const FRESH_FAMILIES: [&str; 6] = ["neon", "carbon", "hydrogen", "helium", "claude", "default"];
pub const N_FAMILIES: usize = 6;
pub const N_BUCKETS: usize = 16;
/// Upper edges of buckets 0..=14; bucket 15 is `[1800, inf)`.
pub const GAP_EDGES_SEC: [f64; 15] = [
    30.0, 60.0, 90.0, 120.0, 150.0, 180.0, 210.0, 240.0, 300.0, 360.0, 420.0, 480.0, 600.0, 900.0, 1800.0,
];
/// Representative gap of each bucket (open-ended last bucket uses 2400s).
pub const BUCKET_MID_SEC: [f64; 16] = [
    15.0, 45.0, 75.0, 105.0, 135.0, 165.0, 195.0, 225.0, 270.0, 330.0, 390.0, 450.0, 540.0, 750.0, 1350.0,
    2400.0,
];
pub const DECAY_HALF_LIFE_SEC: f64 = 72.0 * 3600.0;
pub const PRIOR_KAPPA: f64 = 6.0;
pub const SAFE_SURVIVAL: f64 = 0.80;
pub const EXPIRE_SURVIVAL: f64 = 0.40;
pub const CONF_Z: f64 = 1.0;
pub const T_CAP_SEC: i64 = 1800;
pub const T_SAFE_MIN_SEC: i64 = 60;
pub const MIN_MEASURED_N: f64 = 50.0;
pub const REDERIVE_EVERY: u32 = 20;
pub const LRU_CAP: usize = 64;
pub const EPS_FLOOR: f64 = 0.003;
pub const IDLE_ATTRIB: f64 = 0.85;
pub const IDLE_MIN_GAP_SEC: f64 = 120.0;
pub const STREAK_HIGH_SURVIVAL: f64 = 0.90;
pub const FREQ_SURVIVAL: f64 = 0.80;
pub const FREQ_MAX_IDLE: usize = 3;
pub const FRESH_STATS_FILE_NAME: &str = "fresh_stats_v1.json";

/// Family index for a raw model id, display label or `MODEL_PLACEHOLDER_Mxxx` enum.
pub fn fresh_family_index(model: &str) -> usize {
    let low = model.trim().to_ascii_lowercase();
    if let Some(pos) = low.find("placeholder_m") {
        let num: String = low[pos + "placeholder_m".len()..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        match num.parse::<u32>().unwrap_or(0) {
            556..=559 => return 3,
            532..=535 | 537 => return 0,
            525..=528 | 530 | 318..=320 => return 2,
            427 | 437 | 438 | 667 => return 1,
            26 | 35 | 400..=405 => return 4,
            _ => {}
        }
    }
    if low.contains("helium") {
        3
    } else if low.contains("hydrogen") || low.contains("flash") {
        2
    } else if low.contains("carbon") {
        1
    } else if low.contains("neon") || low.contains("argon") {
        0
    } else if low.contains("claude")
        || low.contains("sonnet")
        || low.contains("opus")
        || low.contains("fable")
        || low.contains("gpt")
        || low.contains("oss")
    {
        4
    } else {
        5
    }
}

/// Cold-start prior safe window per family (seconds).
pub fn prior_window_sec(fam: usize) -> f64 {
    match fam {
        0 => 240.0,
        1 => 180.0,
        2 => 210.0,
        3 => 150.0,
        4 => 240.0,
        _ => 210.0,
    }
}

/// Logistic prior survival `S0(g)` calibrated so that `S0(window) = 0.91` (prior-only `t_safe ~= window`).
pub fn prior_survival(fam: usize, gap_sec: f64) -> f64 {
    let w_sec = prior_window_sec(fam);
    let scale = w_sec / 4.0;
    let g50 = w_sec + scale * (0.91_f64 / 0.09).ln();
    let z = ((gap_sec - g50) / scale).clamp(-40.0, 40.0);
    1.0 / (1.0 + z.exp())
}

pub fn bucket_index(gap_sec: f64) -> usize {
    GAP_EDGES_SEC
        .iter()
        .position(|&e| gap_sec < e)
        .unwrap_or(N_BUCKETS - 1)
}

/// Deterministic FNV-1a 64-bit hash of a conversation id (same value in Python).
pub fn hash_cid(cid: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in cid.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Physical cache outcome of a cacheable step: `Some(true)` hit, `Some(false)` miss,
/// `None` when the previous context is below the cacheable threshold.
pub fn survival_outcome(prev_total_input: i64, cache_read: i64, min_cacheable: i64) -> Option<bool> {
    if prev_total_input <= 0 || prev_total_input < min_cacheable.max(1) {
        return None;
    }
    Some(cache_read.max(0).saturating_mul(2) >= prev_total_input)
}

/// Gap since the previous cache write. Exact when `prev_streaming_sec` is known (aligned tail
/// rows), otherwise approximated by `min(30, prev_output_tokens / 150)` without any SQLite IO.
pub fn observation_gap_sec(
    ts_cur: f64,
    ts_prev: f64,
    prev_streaming_sec: Option<f64>,
    prev_output_tokens: i64,
) -> Option<f64> {
    if !ts_cur.is_finite() || !ts_prev.is_finite() || ts_cur <= 0.0 || ts_prev <= 0.0 {
        return None;
    }
    let stream = match prev_streaming_sec {
        Some(s) if s.is_finite() && s > 0.0 => s,
        _ => ((prev_output_tokens.max(0) as f64) / 150.0).min(30.0),
    };
    let gap = ts_cur - ts_prev - stream;
    if gap.is_finite() {
        Some(gap.max(0.0))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FamilyHist {
    pub last_ts: f64,
    pub hit: [f32; N_BUCKETS],
    pub miss: [f32; N_BUCKETS],
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FreshnessCurve {
    pub t_safe: i64,
    pub t_exp: i64,
    pub t_rescue: i64,
    pub g_idle: i64,
    pub eps: f64,
    pub sample_count: f64,
    pub is_prior: bool,
    pub bucket_probs: [f32; N_BUCKETS],
    pub bucket_lo: [f32; N_BUCKETS],
    pub bucket_hi: [f32; N_BUCKETS],
}

fn interp_curve(vals: &[f64; N_BUCKETS], gap_sec: f64) -> f64 {
    let g = gap_sec.max(0.0);
    let mut prev_g = 0.0_f64;
    let mut prev_v = 1.0_f64;
    for b in 0..N_BUCKETS {
        let mg = BUCKET_MID_SEC[b];
        let v = vals[b];
        if g <= mg {
            let span = mg - prev_g;
            if span <= 0.0 {
                return v;
            }
            return prev_v + (v - prev_v) * ((g - prev_g) / span);
        }
        prev_g = mg;
        prev_v = v;
    }
    prev_v
}

/// First gap where `vals` (anchored at `(0, 1.0)`) drops strictly below `th`; `T_CAP_SEC` if never.
fn first_crossing_below(vals: &[f64; N_BUCKETS], th: f64) -> f64 {
    let mut prev_g = 0.0_f64;
    let mut prev_v = 1.0_f64;
    for b in 0..N_BUCKETS {
        let g = BUCKET_MID_SEC[b];
        let v = vals[b];
        if v < th {
            let denom = prev_v - v;
            let frac = if denom > 1e-12 {
                ((prev_v - th) / denom).clamp(0.0, 1.0)
            } else {
                0.0
            };
            return (prev_g + frac * (g - prev_g)).min(T_CAP_SEC as f64);
        }
        prev_g = g;
        prev_v = v;
    }
    T_CAP_SEC as f64
}

/// Weighted pool-adjacent-violators for a non-increasing sequence.
/// Returns per-bucket fitted values and the total weight of the block each bucket belongs to.
fn pava_decreasing(p: &[f64; N_BUCKETS], w: &[f64; N_BUCKETS]) -> ([f64; N_BUCKETS], [f64; N_BUCKETS]) {
    // Blocks: (value, weight, start, end_exclusive)
    let mut blocks: Vec<(f64, f64, usize, usize)> = Vec::with_capacity(N_BUCKETS);
    for i in 0..N_BUCKETS {
        blocks.push((p[i], w[i].max(1e-12), i, i + 1));
        while blocks.len() >= 2 {
            let n = blocks.len();
            if blocks[n - 2].0 >= blocks[n - 1].0 {
                break;
            }
            let (v2, w2, _, e2) = blocks[n - 1];
            let (v1, w1, s1, _) = blocks[n - 2];
            let wt = w1 + w2;
            blocks.truncate(n - 2);
            blocks.push(((v1 * w1 + v2 * w2) / wt, wt, s1, e2));
        }
    }
    let mut vals = [0.0_f64; N_BUCKETS];
    let mut wts = [0.0_f64; N_BUCKETS];
    for (v, wt, s, e) in blocks {
        for i in s..e {
            vals[i] = v;
            wts[i] = wt;
        }
    }
    (vals, wts)
}

/// Derive the survival curve and boundaries for one family histogram.
pub fn derive_curve(fam: usize, hist: &FamilyHist) -> FreshnessCurve {
    let fam = fam.min(N_FAMILIES - 1);
    let mut p = [0.0_f64; N_BUCKETS];
    let mut w = [0.0_f64; N_BUCKETS];
    let mut n_total = 0.0_f64;
    for b in 0..N_BUCKETS {
        let h = f64::from(hist.hit[b]).max(0.0);
        let m = f64::from(hist.miss[b]).max(0.0);
        let n = h + m;
        n_total += n;
        let s0 = prior_survival(fam, BUCKET_MID_SEC[b]);
        p[b] = (h + PRIOR_KAPPA * s0) / (n + PRIOR_KAPPA);
        w[b] = n + PRIOR_KAPPA;
    }
    let (s, wb) = pava_decreasing(&p, &w);
    let mut lo = [0.0_f64; N_BUCKETS];
    let mut hi = [0.0_f64; N_BUCKETS];
    for b in 0..N_BUCKETS {
        let se = (s[b] * (1.0 - s[b]) / (wb[b] + 1.0)).max(0.0).sqrt();
        lo[b] = (s[b] - CONF_Z * se).clamp(0.0, 1.0);
        hi[b] = (s[b] + CONF_Z * se).clamp(0.0, 1.0);
    }
    let t_safe = (first_crossing_below(&lo, SAFE_SURVIVAL).round() as i64).clamp(T_SAFE_MIN_SEC, T_CAP_SEC);
    let t_exp = (first_crossing_below(&hi, EXPIRE_SURVIVAL).round() as i64).clamp(t_safe, T_CAP_SEC);

    let w01 = w[0] + w[1];
    let s01 = if w01 > 0.0 {
        (s[0] * w[0] + s[1] * w[1]) / w01
    } else {
        s[1]
    };
    let eps = (1.0 - s01).clamp(EPS_FLOOR, 0.5);
    // Exact inverse of Gate A posterior P_nat = (1 - S) / ((1 - S) + eps * S) >= IDLE_ATTRIB:
    // S <= (1 - q) / (1 - q + q * eps)
    let th_idle = (1.0 - IDLE_ATTRIB) / ((1.0 - IDLE_ATTRIB) + IDLE_ATTRIB * eps);
    let g_cross = first_crossing_below(&s, th_idle);
    let g_idle = (g_cross.max(IDLE_MIN_GAP_SEC).round() as i64).min(T_CAP_SEC);

    let mut probs = [0.0_f32; N_BUCKETS];
    let mut lo32 = [0.0_f32; N_BUCKETS];
    let mut hi32 = [0.0_f32; N_BUCKETS];
    for b in 0..N_BUCKETS {
        probs[b] = s[b] as f32;
        lo32[b] = lo[b] as f32;
        hi32[b] = hi[b] as f32;
    }
    FreshnessCurve {
        t_safe,
        t_exp,
        t_rescue: t_exp - t_safe,
        g_idle,
        eps,
        sample_count: n_total,
        is_prior: n_total < MIN_MEASURED_N,
        bucket_probs: probs,
        bucket_lo: lo32,
        bucket_hi: hi32,
    }
}

impl FreshnessCurve {
    pub fn prior(fam: usize) -> Self {
        derive_curve(fam, &FamilyHist::default())
    }

    fn probs_f64(&self) -> [f64; N_BUCKETS] {
        let mut out = [0.0_f64; N_BUCKETS];
        for b in 0..N_BUCKETS {
            out[b] = f64::from(self.bucket_probs[b]);
        }
        out
    }

    /// Posterior cache survival probability if the next request is sent `gap_sec` after the last write.
    pub fn hit_prob_at(&self, gap_sec: f64) -> f64 {
        interp_curve(&self.probs_f64(), gap_sec).clamp(0.0, 1.0)
    }

    pub fn hit_prob_pct(&self, gap_sec: f64) -> u8 {
        (self.hit_prob_at(gap_sec) * 100.0).round().clamp(0.0, 100.0) as u8
    }

    /// Remaining seconds until `t_safe` (negative inside rescue / expired zones).
    /// Rounds positive sub-second remainders up to 1s so `warn` never flickers to `"—"` at `t_safe - 0.4s`.
    pub fn remaining_sec(&self, elapsed_sec: f64) -> i64 {
        let diff = (self.t_safe as f64) - elapsed_sec.max(0.0);
        if diff > 0.0 {
            (diff.ceil() as i64).max(1)
        } else {
            diff.floor() as i64
        }
    }

    /// `safe` | `warn` | `rescue` | `expired`, consistent with `compute_freshness_zone`.
    pub fn zone(&self, elapsed_sec: f64) -> &'static str {
        let e = elapsed_sec.max(0.0);
        if e < (self.t_safe - 60) as f64 {
            "safe"
        } else if e < self.t_safe as f64 {
            "warn"
        } else if e < self.t_exp as f64 {
            "rescue"
        } else {
            "expired"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreakVerdict {
    /// True when the current miss may be labelled `idle_rewarm`; false forces `abnormal_miss`
    /// (callers flip the whole streak and backtrack `consec_miss_start_step`).
    pub idle_ok: bool,
    /// `""` | `"A"` (single-step gap gate) | `"B1"` (joint likelihood) | `"B2"` (high-survival
    /// streak) | `"C"` (frequency in recent 10 steps).
    pub gate: &'static str,
    pub p_abn: f64,
}

/// Decide whether the latest miss of a streak may be treated as natural idle expiry.
///
/// - `streak_gaps`: gaps of the consecutive misses in this conversation with no hit in between,
///   oldest first, the current miss last.
/// - `prior_high_surv_idle_in_recent10`: earlier `idle_rewarm` steps in the recent 10 whose gap had
///   survival `>= 0.80`.
pub fn eval_idle_rewarm_streak(
    curve: &FreshnessCurve,
    streak_gaps: &[f64],
    prior_high_surv_idle_in_recent10: usize,
) -> StreakVerdict {
    let Some(&g_cur) = streak_gaps.last() else {
        return StreakVerdict {
            idle_ok: false,
            gate: "A",
            p_abn: 1.0,
        };
    };
    let eps = curve.eps.clamp(EPS_FLOOR, 0.5);
    let mut prod = 1.0_f64;
    let mut all_high = true;
    for &g in streak_gaps {
        let s = curve.hit_prob_at(g);
        prod *= (1.0 - s).clamp(1e-9, 1.0);
        if s < STREAK_HIGH_SURVIVAL {
            all_high = false;
        }
    }
    let p_abn = eps / (eps + (1.0 - eps) * prod);
    let s_cur = curve.hit_prob_at(g_cur);
    let p_nat_cur = (1.0 - s_cur) / ((1.0 - s_cur) + eps * s_cur).max(1e-12);
    // Gate A: reject if gap < g_idle OR if even at g_cur (e.g. cap 1800s without crossing)
    // natural expiry posterior stays below IDLE_ATTRIB (85%).
    if g_cur < curve.g_idle as f64 || p_nat_cur < IDLE_ATTRIB {
        return StreakVerdict {
            idle_ok: false,
            gate: "A",
            p_abn,
        };
    }
    if p_abn >= 0.5 {
        return StreakVerdict {
            idle_ok: false,
            gate: "B1",
            p_abn,
        };
    }
    if streak_gaps.len() >= 2 && all_high {
        return StreakVerdict {
            idle_ok: false,
            gate: "B2",
            p_abn,
        };
    }
    let cur_high = usize::from(curve.hit_prob_at(g_cur) >= FREQ_SURVIVAL);
    if prior_high_surv_idle_in_recent10 + cur_high >= FREQ_MAX_IDLE {
        return StreakVerdict {
            idle_ok: false,
            gate: "C",
            p_abn,
        };
    }
    StreakVerdict {
        idle_ok: true,
        gate: "",
        p_abn,
    }
}

#[derive(Debug, Clone)]
pub struct FreshnessStatsStore {
    pub fams: [FamilyHist; N_FAMILIES],
    pub watermark_ts: f64,
    lru: Vec<(u64, f64)>,
    curves: [FreshnessCurve; N_FAMILIES],
    pending: [u32; N_FAMILIES],
    dirty: bool,
}

impl Default for FreshnessStatsStore {
    fn default() -> Self {
        Self::new()
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

impl FreshnessStatsStore {
    pub fn new() -> Self {
        let mut curves = [FreshnessCurve::default(); N_FAMILIES];
        for (f, c) in curves.iter_mut().enumerate() {
            *c = FreshnessCurve::prior(f);
        }
        Self {
            fams: [FamilyHist::default(); N_FAMILIES],
            watermark_ts: 0.0,
            lru: Vec::with_capacity(LRU_CAP),
            curves,
            pending: [0; N_FAMILIES],
            dirty: false,
        }
    }

    pub fn curve(&self, fam: usize) -> &FreshnessCurve {
        &self.curves[fam.min(N_FAMILIES - 1)]
    }

    pub fn curve_for_model(&self, model: &str) -> &FreshnessCurve {
        self.curve(fresh_family_index(model))
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn refresh_all(&mut self) {
        for f in 0..N_FAMILIES {
            self.curves[f] = derive_curve(f, &self.fams[f]);
            self.pending[f] = 0;
        }
    }

    /// Lazily decay quiet model families up to `now_ts` (wall-clock 72h half-life) without
    /// double-discounting, and re-derive their curves so long-silent families fall back to prior.
    pub fn decay_quiet_families(&mut self, now_ts: f64) {
        if !now_ts.is_finite() || now_ts <= 0.0 {
            return;
        }
        // Only apply when at least 1 hour of silence elapsed to keep hot-path cost ~0
        for f in 0..N_FAMILIES {
            let fh = &mut self.fams[f];
            if fh.last_ts > 0.0 && now_ts - fh.last_ts >= 3600.0 {
                let dt = now_ts - fh.last_ts;
                let factor = 0.5_f64.powf(dt / DECAY_HALF_LIFE_SEC) as f32;
                for b in 0..N_BUCKETS {
                    fh.hit[b] *= factor;
                    fh.miss[b] *= factor;
                }
                fh.last_ts = now_ts;
                self.curves[f] = derive_curve(f, &self.fams[f]);
                self.pending[f] = 0;
            }
        }
    }

    /// Ingest one observation. Returns false when rejected as duplicate or invalid.
    /// Dedupe: a cid tracked in the LRU must advance its own last timestamp; an untracked cid must
    /// be newer than the watermark (evicted cids raise the watermark to their last timestamp).
    pub fn observe(&mut self, fam: usize, cid_hash: u64, ts: f64, gap_sec: f64, hit: bool) -> bool {
        if !ts.is_finite() || ts <= 0.0 || !gap_sec.is_finite() || gap_sec < 0.0 {
            return false;
        }
        let fam = fam.min(N_FAMILIES - 1);
        if let Some(pos) = self.lru.iter().position(|e| e.0 == cid_hash) {
            if ts <= self.lru[pos].1 + 1e-6 {
                return false;
            }
            self.lru[pos].1 = ts;
        } else {
            if ts <= self.watermark_ts + 1e-6 {
                return false;
            }
            if self.lru.len() >= LRU_CAP {
                let (oldest_pos, _) = self
                    .lru
                    .iter()
                    .enumerate()
                    .min_by(|a, b| a.1 .1.partial_cmp(&b.1 .1).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(i, e)| (i, *e))
                    .unwrap_or((0, (0, 0.0)));
                let evicted = self.lru.swap_remove(oldest_pos);
                if evicted.1 > self.watermark_ts {
                    self.watermark_ts = evicted.1;
                }
            }
            self.lru.push((cid_hash, ts));
        }

        let fh = &mut self.fams[fam];
        let weight = if fh.last_ts <= 0.0 || ts >= fh.last_ts {
            if fh.last_ts > 0.0 && ts > fh.last_ts {
                let f = 0.5_f64.powf((ts - fh.last_ts) / DECAY_HALF_LIFE_SEC) as f32;
                for b in 0..N_BUCKETS {
                    fh.hit[b] *= f;
                    fh.miss[b] *= f;
                }
            }
            fh.last_ts = ts;
            1.0_f32
        } else {
            0.5_f64.powf((fh.last_ts - ts) / DECAY_HALF_LIFE_SEC) as f32
        };
        let b = bucket_index(gap_sec);
        if hit {
            fh.hit[b] += weight;
        } else {
            fh.miss[b] += weight;
        }
        self.dirty = true;
        self.pending[fam] += 1;
        if self.pending[fam] >= REDERIVE_EVERY {
            self.curves[fam] = derive_curve(fam, &self.fams[fam]);
            self.pending[fam] = 0;
        }
        true
    }

    pub fn to_json_value(&self) -> Value {
        let mut fams = Map::new();
        for (f, name) in FRESH_FAMILIES.iter().enumerate() {
            let fh = &self.fams[f];
            let h: Vec<f64> = fh.hit.iter().map(|&v| round3(f64::from(v))).collect();
            let m: Vec<f64> = fh.miss.iter().map(|&v| round3(f64::from(v))).collect();
            fams.insert((*name).to_string(), json!({ "t": round3(fh.last_ts), "h": h, "m": m }));
        }
        let lru: Vec<Value> = self
            .lru
            .iter()
            .map(|(hsh, ts)| json!([format!("{hsh:016x}"), (*ts * 1_000_000.0).round() / 1_000_000.0]))
            .collect();
        let wm_us = (self.watermark_ts * 1_000_000.0).round() / 1_000_000.0;
        json!({ "v": 1, "wm": wm_us, "fams": Value::Object(fams), "lru": lru })
    }

    pub fn from_json_value(v: &Value) -> Option<Self> {
        if v.get("v").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        let mut store = Self::new();
        store.watermark_ts = v.get("wm").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
        if let Some(fams) = v.get("fams").and_then(Value::as_object) {
            for (f, name) in FRESH_FAMILIES.iter().enumerate() {
                let Some(obj) = fams.get(*name) else {
                    continue;
                };
                let fh = &mut store.fams[f];
                fh.last_ts = obj.get("t").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
                for (key, dst) in [("h", &mut fh.hit), ("m", &mut fh.miss)] {
                    if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                        for (b, item) in arr.iter().take(N_BUCKETS).enumerate() {
                            let val = item.as_f64().unwrap_or(0.0);
                            dst[b] = if val.is_finite() { val.max(0.0) as f32 } else { 0.0 };
                        }
                    }
                }
            }
        }
        if let Some(arr) = v.get("lru").and_then(Value::as_array) {
            for item in arr.iter().take(LRU_CAP) {
                let hsh = item
                    .get(0)
                    .and_then(Value::as_str)
                    .and_then(|s| u64::from_str_radix(s, 16).ok());
                let ts = item.get(1).and_then(Value::as_f64);
                if let (Some(hsh), Some(ts)) = (hsh, ts) {
                    store.lru.push((hsh, ts));
                }
            }
        }
        store.refresh_all();
        store.dirty = false;
        Some(store)
    }

    pub fn load_from_path(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        Self::from_json_value(&v)
    }

    /// Atomic write (`.tmp` + rename). Callers must skip this in read-only mode.
    pub fn save_to_path(&mut self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_string(&self.to_json_value())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let pid = std::process::id();
        let tmp_name = format!(
            "{}.{}.tmp",
            path.file_name().and_then(|n| n.to_str()).unwrap_or(FRESH_STATS_FILE_NAME),
            pid
        );
        let tmp = path.with_file_name(tmp_name);
        std::fs::write(&tmp, text.as_bytes())?;
        let mut last_err = None;
        for attempt in 0..5 {
            match std::fs::rename(&tmp, path) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
                }
            }
        }
        if let Some(e) = last_err {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hist_from(rows: &[(f64, f64)]) -> FamilyHist {
        let mut fh = FamilyHist::default();
        for (b, &(n, r)) in rows.iter().enumerate().take(N_BUCKETS) {
            fh.hit[b] = (n * r) as f32;
            fh.miss[b] = (n * (1.0 - r)) as f32;
        }
        fh
    }

    /// Synthetic neon distribution modelled on the 7-day field measurements.
    fn neon_curve() -> FreshnessCurve {
        let rows = [
            (30000.0, 0.995),
            (20000.0, 0.993),
            (6000.0, 0.968),
            (4000.0, 0.960),
            (2500.0, 0.945),
            (2000.0, 0.935),
            (1500.0, 0.925),
            (1200.0, 0.918),
            (1500.0, 0.905),
            (1000.0, 0.895),
            (800.0, 0.920),
            (600.0, 0.915),
            (800.0, 0.910),
            (1500.0, 0.850),
            (1200.0, 0.820),
            (600.0, 0.780),
        ];
        derive_curve(0, &hist_from(&rows))
    }

    fn hydrogen_curve() -> FreshnessCurve {
        let rows = [
            (1500.0, 0.985),
            (1000.0, 0.980),
            (500.0, 0.900),
            (400.0, 0.880),
            (200.0, 0.750),
            (150.0, 0.700),
            (100.0, 0.550),
            (80.0, 0.450),
            (60.0, 0.250),
            (50.0, 0.020),
            (40.0, 0.150),
            (30.0, 0.120),
            (30.0, 0.130),
            (20.0, 0.100),
            (20.0, 0.050),
            (10.0, 0.020),
        ];
        derive_curve(2, &hist_from(&rows))
    }

    #[test]
    fn prior_curve_matches_static_windows() {
        let c = FreshnessCurve::prior(0);
        assert!(c.is_prior);
        assert!(c.t_safe >= 225 && c.t_safe <= 255, "t_safe={}", c.t_safe);
        assert!(c.t_exp >= 420 && c.t_exp <= 480, "t_exp={}", c.t_exp);
        assert_eq!(c.t_rescue, c.t_exp - c.t_safe);
    }

    #[test]
    fn pava_output_is_monotone_non_increasing() {
        let c = neon_curve();
        for b in 1..N_BUCKETS {
            assert!(c.bucket_probs[b] <= c.bucket_probs[b - 1] + 1e-6, "b={b}");
        }
        let h = hydrogen_curve();
        for b in 1..N_BUCKETS {
            assert!(h.bucket_probs[b] <= h.bucket_probs[b - 1] + 1e-6, "b={b}");
        }
    }

    #[test]
    fn neon_measured_curve_keeps_long_safe_window() {
        let c = neon_curve();
        assert!(!c.is_prior);
        assert!(c.t_safe >= 600, "t_safe={}", c.t_safe);
        assert_eq!(c.t_exp, T_CAP_SEC);
        assert_eq!(c.g_idle, 120);
        assert!(c.hit_prob_pct(200.0) >= 90);
    }

    #[test]
    fn neon_idle_rewarm_gates_match_final_spec() {
        let c = neon_curve();
        // 95s single miss: gate A
        let v = eval_idle_rewarm_streak(&c, &[95.0], 0);
        assert!(!v.idle_ok);
        assert_eq!(v.gate, "A");
        // 130s x2: abnormal (joint likelihood / high survival streak)
        let v = eval_idle_rewarm_streak(&c, &[130.0, 130.0], 0);
        assert!(!v.idle_ok);
        // 200s x1: idle
        let v = eval_idle_rewarm_streak(&c, &[200.0], 0);
        assert!(v.idle_ok, "gate={} p={}", v.gate, v.p_abn);
        // 200s x2: abnormal (joint likelihood ~0.50 and survival >= 0.90 on every step)
        let v = eval_idle_rewarm_streak(&c, &[200.0, 200.0], 0);
        assert!(!v.idle_ok);
        assert!(matches!(v.gate, "B1" | "B2"), "gate={}", v.gate);
        // Pure high-survival streak gate on its own
        let mut c_b2 = c;
        c_b2.eps = EPS_FLOOR;
        let v = eval_idle_rewarm_streak(&c_b2, &[200.0, 200.0], 0);
        assert!(!v.idle_ok);
        assert_eq!(v.gate, "B2");
        // 10min x2: natural expiry
        let v = eval_idle_rewarm_streak(&c, &[600.0, 600.0], 1);
        assert!(v.idle_ok, "gate={} p={}", v.gate, v.p_abn);
        // 10min x3: abnormal
        let v = eval_idle_rewarm_streak(&c, &[600.0, 600.0, 600.0], 2);
        assert!(!v.idle_ok);
    }

    #[test]
    fn hydrogen_curve_expires_before_five_minutes() {
        let c = hydrogen_curve();
        assert!(c.t_safe >= 90 && c.t_safe <= 160, "t_safe={}", c.t_safe);
        assert!(c.t_exp < 300, "t_exp={}", c.t_exp);
        assert_eq!(c.zone(300.0), "expired");
        assert_eq!(c.zone(10.0), "safe");
    }

    #[test]
    fn lru_and_watermark_prevent_double_counting() {
        let mut st = FreshnessStatsStore::new();
        let a = hash_cid("conv-a");
        assert!(st.observe(0, a, 100.0, 50.0, true));
        assert!(!st.observe(0, a, 100.0, 50.0, true));
        assert!(st.observe(0, a, 101.0, 50.0, true));
        for k in 0..LRU_CAP {
            assert!(st.observe(0, hash_cid(&format!("other-{k}")), 1000.0 + k as f64, 40.0, true));
        }
        assert!(st.watermark_ts >= 101.0);
        assert!(!st.observe(0, a, 101.0, 50.0, true));
        assert!(!st.observe(0, hash_cid("late"), 50.0, 50.0, true));
        assert!(st.observe(0, hash_cid("late"), 5000.0, 50.0, false));
    }

    #[test]
    fn json_roundtrip_keeps_counts_and_no_plain_ids() {
        let mut st = FreshnessStatsStore::new();
        for k in 0..30 {
            st.observe(2, hash_cid("secret-conversation-id"), 1000.0 + k as f64, 100.0, k % 3 != 0);
        }
        let v = st.to_json_value();
        let text = serde_json::to_string(&v).unwrap();
        assert!(!text.contains("secret-conversation-id"));
        assert!(text.len() < 12 * 1024);
        let back = FreshnessStatsStore::from_json_value(&v).unwrap();
        assert_eq!(back.watermark_ts, st.watermark_ts);
        let mut st2 = st.clone();
        st2.refresh_all();
        assert_eq!(back.curve(2).t_safe, st2.curve(2).t_safe);
        assert_eq!(back.curve(2).t_exp, st2.curve(2).t_exp);
    }

    #[test]
    fn family_mapping_and_outcome_helpers() {
        assert_eq!(fresh_family_index("MODEL_PLACEHOLDER_M559"), 3);
        assert_eq!(fresh_family_index("gemini-4-neon-xhigh"), 0);
        assert_eq!(fresh_family_index("Gemini Carbon (High)"), 1);
        assert_eq!(fresh_family_index("gemini-4-hydrogen-tiered-medium"), 2);
        assert_eq!(fresh_family_index("claude-sonnet"), 4);
        assert_eq!(survival_outcome(10_000, 0, 32_000), None);
        assert_eq!(survival_outcome(50_000, 30_000, 32_000), Some(true));
        assert_eq!(survival_outcome(50_000, 10_000, 32_000), Some(false));
        let g = observation_gap_sec(1300.0, 1000.0, None, 1500).unwrap();
        assert!((g - 290.0).abs() < 1e-9);
        assert_eq!(bucket_index(29.9), 0);
        assert_eq!(bucket_index(1800.0), 15);
    }
}
