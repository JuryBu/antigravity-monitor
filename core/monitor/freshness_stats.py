"""Dynamic cache freshness statistics, 1:1 aligned with ``monitor-core/src/freshness_stats.rs``.

Per model family, gap buckets keep exponentially decayed ``(hit, miss)`` counts of physical cache
outcomes between consecutive cacheable steps. The survival curve is the Beta-Binomial posterior
mean per bucket (logistic cold-start prior, ``kappa0 = 6``) made non-increasing by weighted PAVA.

Derived boundaries:
- ``t_safe``: first gap where the lower confidence band drops below 0.80.
- ``t_exp``: first gap where the upper confidence band drops below 0.40.
- ``g_idle``: earliest gap where a single miss is attributable to natural expiry with
  ``P_nat >= 0.85``, floored at 120s.

Persistence is a small sidecar (``fresh_stats_v1.json``) holding only counts, a watermark and
FNV-1a hashes of conversation ids (no plain ids, titles or account data).
"""

from __future__ import annotations

import json
import math
import os
import re
from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional, Sequence, Tuple

FRESH_FAMILIES: Tuple[str, ...] = ("neon", "carbon", "hydrogen", "helium", "claude", "default")
N_FAMILIES = 6
N_BUCKETS = 16
GAP_EDGES_SEC: Tuple[float, ...] = (
    30.0, 60.0, 90.0, 120.0, 150.0, 180.0, 210.0, 240.0, 300.0, 360.0, 420.0, 480.0, 600.0, 900.0, 1800.0,
)
BUCKET_MID_SEC: Tuple[float, ...] = (
    15.0, 45.0, 75.0, 105.0, 135.0, 165.0, 195.0, 225.0, 270.0, 330.0, 390.0, 450.0, 540.0, 750.0, 1350.0,
    2400.0,
)
DECAY_HALF_LIFE_SEC = 72.0 * 3600.0
PRIOR_KAPPA = 6.0
SAFE_SURVIVAL = 0.80
EXPIRE_SURVIVAL = 0.40
CONF_Z = 1.0
T_CAP_SEC = 1800
T_SAFE_MIN_SEC = 60
MIN_MEASURED_N = 50.0
REDERIVE_EVERY = 20
LRU_CAP = 64
EPS_FLOOR = 0.003
IDLE_ATTRIB = 0.85
IDLE_MIN_GAP_SEC = 120.0
STREAK_HIGH_SURVIVAL = 0.90
FREQ_SURVIVAL = 0.80
FREQ_MAX_IDLE = 3
FRESH_STATS_FILE_NAME = "fresh_stats_v1.json"

_PLACEHOLDER_RE = re.compile(r"placeholder_m([0-9]+)")


def fresh_family_index(model: str) -> int:
    """Family index for a raw model id, display label or ``MODEL_PLACEHOLDER_Mxxx`` enum."""
    low = str(model or "").strip().lower()
    m = _PLACEHOLDER_RE.search(low)
    if m:
        num = int(m.group(1))
        if 556 <= num <= 559:
            return 3
        if 532 <= num <= 535 or num == 537:
            return 0
        if 525 <= num <= 528 or num == 530 or 318 <= num <= 320:
            return 2
        if num in (427, 437, 438, 667):
            return 1
        if num in (26, 35) or 400 <= num <= 405:
            return 4
    if "helium" in low:
        return 3
    if "hydrogen" in low or "flash" in low:
        return 2
    if "carbon" in low:
        return 1
    if "neon" in low or "argon" in low:
        return 0
    if any(tok in low for tok in ("claude", "sonnet", "opus", "fable", "gpt", "oss")):
        return 4
    return 5


def prior_window_sec(fam: int) -> float:
    return {0: 240.0, 1: 180.0, 2: 210.0, 3: 150.0, 4: 240.0}.get(int(fam), 210.0)


def prior_survival(fam: int, gap_sec: float) -> float:
    """Logistic prior ``S0(g)`` calibrated so that ``S0(window) = 0.91``."""
    w_sec = prior_window_sec(fam)
    scale = w_sec / 4.0
    g50 = w_sec + scale * math.log(0.91 / 0.09)
    z = max(-40.0, min(40.0, (gap_sec - g50) / scale))
    return 1.0 / (1.0 + math.exp(z))


def bucket_index(gap_sec: float) -> int:
    for i, edge in enumerate(GAP_EDGES_SEC):
        if gap_sec < edge:
            return i
    return N_BUCKETS - 1


def hash_cid(cid: str) -> int:
    """Deterministic FNV-1a 64-bit hash of a conversation id (same value in Rust)."""
    h = 0xCBF29CE484222325
    for b in str(cid).encode("utf-8"):
        h ^= b
        h = (h * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def survival_outcome(prev_total_input: int, cache_read: int, min_cacheable: int) -> Optional[bool]:
    """Physical cache outcome: True hit, False miss, None when previous context is not cacheable."""
    pt = int(prev_total_input or 0)
    if pt <= 0 or pt < max(1, int(min_cacheable or 0)):
        return None
    return max(0, int(cache_read or 0)) * 2 >= pt


def observation_gap_sec(
    ts_cur: float,
    ts_prev: float,
    prev_streaming_sec: Optional[float],
    prev_output_tokens: int,
) -> Optional[float]:
    """Gap since previous cache write (exact streaming time if known, else ``min(30, out/150)``)."""
    try:
        tc = float(ts_cur)
        tp = float(ts_prev)
    except (TypeError, ValueError):
        return None
    if not (math.isfinite(tc) and math.isfinite(tp)) or tc <= 0.0 or tp <= 0.0:
        return None
    if prev_streaming_sec is not None and math.isfinite(float(prev_streaming_sec)) and float(prev_streaming_sec) > 0.0:
        stream = float(prev_streaming_sec)
    else:
        stream = min(30.0, max(0, int(prev_output_tokens or 0)) / 150.0)
    gap = tc - tp - stream
    if not math.isfinite(gap):
        return None
    return max(0.0, gap)


@dataclass
class FamilyHist:
    last_ts: float = 0.0
    hit: List[float] = field(default_factory=lambda: [0.0] * N_BUCKETS)
    miss: List[float] = field(default_factory=lambda: [0.0] * N_BUCKETS)


@dataclass(frozen=True)
class FreshnessCurve:
    t_safe: int
    t_exp: int
    t_rescue: int
    g_idle: int
    eps: float
    sample_count: float
    is_prior: bool
    bucket_probs: Tuple[float, ...]
    bucket_lo: Tuple[float, ...]
    bucket_hi: Tuple[float, ...]

    @staticmethod
    def prior(fam: int) -> "FreshnessCurve":
        return derive_curve(fam, FamilyHist())

    def hit_prob_at(self, gap_sec: float) -> float:
        return max(0.0, min(1.0, _interp_curve(self.bucket_probs, gap_sec)))

    def hit_prob_pct(self, gap_sec: float) -> int:
        return int(max(0.0, min(100.0, round(self.hit_prob_at(gap_sec) * 100.0))))

    def remaining_sec(self, elapsed_sec: float) -> int:
        return int(float(self.t_safe) - max(0.0, float(elapsed_sec)))

    def zone(self, elapsed_sec: float) -> str:
        """``safe`` | ``warn`` | ``rescue`` | ``expired``, consistent with ``compute_freshness_zone``."""
        e = max(0.0, float(elapsed_sec))
        if e < float(self.t_safe - 60):
            return "safe"
        if e < float(self.t_safe):
            return "warn"
        if e < float(self.t_exp):
            return "rescue"
        return "expired"


def _interp_curve(vals: Sequence[float], gap_sec: float) -> float:
    g = max(0.0, float(gap_sec))
    prev_g = 0.0
    prev_v = 1.0
    for b in range(N_BUCKETS):
        mg = BUCKET_MID_SEC[b]
        v = float(vals[b])
        if g <= mg:
            span = mg - prev_g
            if span <= 0.0:
                return v
            return prev_v + (v - prev_v) * ((g - prev_g) / span)
        prev_g = mg
        prev_v = v
    return prev_v


def _first_crossing_below(vals: Sequence[float], th: float) -> float:
    prev_g = 0.0
    prev_v = 1.0
    for b in range(N_BUCKETS):
        g = BUCKET_MID_SEC[b]
        v = float(vals[b])
        if v < th:
            denom = prev_v - v
            frac = max(0.0, min(1.0, (prev_v - th) / denom)) if denom > 1e-12 else 0.0
            return min(float(T_CAP_SEC), prev_g + frac * (g - prev_g))
        prev_g = g
        prev_v = v
    return float(T_CAP_SEC)


def _pava_decreasing(p: Sequence[float], w: Sequence[float]) -> Tuple[List[float], List[float]]:
    """Weighted PAVA for a non-increasing sequence -> ``(values, block_weights)``."""
    blocks: List[List[float]] = []  # [value, weight, start, end_exclusive]
    for i in range(N_BUCKETS):
        blocks.append([float(p[i]), max(1e-12, float(w[i])), float(i), float(i + 1)])
        while len(blocks) >= 2 and blocks[-2][0] < blocks[-1][0]:
            v2, w2, _s2, e2 = blocks.pop()
            v1, w1, s1, _e1 = blocks.pop()
            wt = w1 + w2
            blocks.append([(v1 * w1 + v2 * w2) / wt, wt, s1, e2])
    vals = [0.0] * N_BUCKETS
    wts = [0.0] * N_BUCKETS
    for v, wt, s, e in blocks:
        for i in range(int(s), int(e)):
            vals[i] = v
            wts[i] = wt
    return vals, wts


def derive_curve(fam: int, hist: FamilyHist) -> FreshnessCurve:
    fam = max(0, min(N_FAMILIES - 1, int(fam)))
    p = [0.0] * N_BUCKETS
    w = [0.0] * N_BUCKETS
    n_total = 0.0
    for b in range(N_BUCKETS):
        h = max(0.0, float(hist.hit[b]))
        m = max(0.0, float(hist.miss[b]))
        n = h + m
        n_total += n
        s0 = prior_survival(fam, BUCKET_MID_SEC[b])
        p[b] = (h + PRIOR_KAPPA * s0) / (n + PRIOR_KAPPA)
        w[b] = n + PRIOR_KAPPA
    s, wb = _pava_decreasing(p, w)
    lo = [0.0] * N_BUCKETS
    hi = [0.0] * N_BUCKETS
    for b in range(N_BUCKETS):
        se = math.sqrt(max(0.0, s[b] * (1.0 - s[b]) / (wb[b] + 1.0)))
        lo[b] = max(0.0, min(1.0, s[b] - CONF_Z * se))
        hi[b] = max(0.0, min(1.0, s[b] + CONF_Z * se))
    t_safe = max(T_SAFE_MIN_SEC, min(T_CAP_SEC, int(round(_first_crossing_below(lo, SAFE_SURVIVAL)))))
    t_exp = max(t_safe, min(T_CAP_SEC, int(round(_first_crossing_below(hi, EXPIRE_SURVIVAL)))))

    w01 = w[0] + w[1]
    s01 = (s[0] * w[0] + s[1] * w[1]) / w01 if w01 > 0.0 else s[1]
    eps = max(EPS_FLOOR, min(0.5, 1.0 - s01))
    # Exact inverse of Gate A posterior P_nat = (1 - S) / ((1 - S) + eps * S) >= IDLE_ATTRIB
    th_idle = (1.0 - IDLE_ATTRIB) / ((1.0 - IDLE_ATTRIB) + IDLE_ATTRIB * eps)
    g_cross = _first_crossing_below(s, th_idle)
    g_idle = min(T_CAP_SEC, int(round(max(IDLE_MIN_GAP_SEC, g_cross))))

    return FreshnessCurve(
        t_safe=t_safe,
        t_exp=t_exp,
        t_rescue=t_exp - t_safe,
        g_idle=g_idle,
        eps=eps,
        sample_count=n_total,
        is_prior=n_total < MIN_MEASURED_N,
        bucket_probs=tuple(s),
        bucket_lo=tuple(lo),
        bucket_hi=tuple(hi),
    )


@dataclass(frozen=True)
class StreakVerdict:
    idle_ok: bool   # False forces abnormal_miss (callers flip the whole streak)
    gate: str       # "" | "A" | "B1" | "B2" | "C"
    p_abn: float


def eval_idle_rewarm_streak(
    curve: FreshnessCurve,
    streak_gaps: Sequence[float],
    prior_high_surv_idle_in_recent10: int,
) -> StreakVerdict:
    """Decide whether the latest miss of a no-hit streak may be treated as natural idle expiry."""
    if not streak_gaps:
        return StreakVerdict(False, "A", 1.0)
    g_cur = float(streak_gaps[-1])
    eps = max(EPS_FLOOR, min(0.5, float(curve.eps)))
    prod = 1.0
    all_high = True
    for g in streak_gaps:
        s = curve.hit_prob_at(float(g))
        prod *= max(1e-9, min(1.0, 1.0 - s))
        if s < STREAK_HIGH_SURVIVAL:
            all_high = False
    p_abn = eps / (eps + (1.0 - eps) * prod)
    s_cur = curve.hit_prob_at(g_cur)
    p_nat_cur = (1.0 - s_cur) / max(1e-12, (1.0 - s_cur) + eps * s_cur)
    # Gate A: reject if gap < g_idle OR if even at g_cur (e.g. cap 1800s without crossing)
    # natural expiry posterior stays below IDLE_ATTRIB (85%).
    if g_cur < float(curve.g_idle) or p_nat_cur < IDLE_ATTRIB:
        return StreakVerdict(False, "A", p_abn)
    if p_abn >= 0.5:
        return StreakVerdict(False, "B1", p_abn)
    if len(streak_gaps) >= 2 and all_high:
        return StreakVerdict(False, "B2", p_abn)
    cur_high = 1 if curve.hit_prob_at(g_cur) >= FREQ_SURVIVAL else 0
    if int(prior_high_surv_idle_in_recent10) + cur_high >= FREQ_MAX_IDLE:
        return StreakVerdict(False, "C", p_abn)
    return StreakVerdict(True, "", p_abn)


def _round3(v: float) -> float:
    return round(float(v) * 1000.0) / 1000.0


class FreshnessStatsStore:
    """Six-family decayed gap histogram with LRU + watermark dedupe and atomic sidecar persistence."""

    def __init__(self) -> None:
        self.fams: List[FamilyHist] = [FamilyHist() for _ in range(N_FAMILIES)]
        self.watermark_ts: float = 0.0
        self._lru: List[Tuple[int, float]] = []
        self._curves: List[FreshnessCurve] = [FreshnessCurve.prior(f) for f in range(N_FAMILIES)]
        self._pending: List[int] = [0] * N_FAMILIES
        self._dirty = False
        self.curve_version = 0

    def curve(self, fam: int) -> FreshnessCurve:
        return self._curves[max(0, min(N_FAMILIES - 1, int(fam)))]

    def curve_for_model(self, model: str) -> FreshnessCurve:
        return self.curve(fresh_family_index(model))

    def is_dirty(self) -> bool:
        return self._dirty

    def refresh_all(self) -> None:
        for f in range(N_FAMILIES):
            self._curves[f] = derive_curve(f, self.fams[f])
            self._pending[f] = 0
        self.curve_version += 1

    def decay_quiet_families(self, now_ts: float) -> None:
        """Lazily decay quiet model families up to ``now_ts`` (72h half-life) without double-discounting."""
        if not math.isfinite(now_ts) or now_ts <= 0.0:
            return
        changed = False
        for f in range(N_FAMILIES):
            fh = self.fams[f]
            if fh.last_ts > 0.0 and now_ts - fh.last_ts >= 3600.0:
                factor = 0.5 ** ((now_ts - fh.last_ts) / DECAY_HALF_LIFE_SEC)
                fh.hit = [v * factor for v in fh.hit]
                fh.miss = [v * factor for v in fh.miss]
                fh.last_ts = now_ts
                self._curves[f] = derive_curve(f, fh)
                self._pending[f] = 0
                changed = True
        if changed:
            self.curve_version += 1

    def has_measured_data(self) -> bool:
        return any((sum(fh.hit) + sum(fh.miss)) > 0.0 for fh in self.fams)

    def _add_weighted(self, fam: int, ts_f: float, gap_f: float, hit: bool) -> None:
        fh = self.fams[fam]
        if fh.last_ts <= 0.0 or ts_f >= fh.last_ts:
            if fh.last_ts > 0.0 and ts_f > fh.last_ts:
                f = 0.5 ** ((ts_f - fh.last_ts) / DECAY_HALF_LIFE_SEC)
                fh.hit = [v * f for v in fh.hit]
                fh.miss = [v * f for v in fh.miss]
            fh.last_ts = ts_f
            weight = 1.0
        else:
            weight = 0.5 ** ((fh.last_ts - ts_f) / DECAY_HALF_LIFE_SEC)
        b = bucket_index(gap_f)
        if hit:
            fh.hit[b] += weight
        else:
            fh.miss[b] += weight
        self._dirty = True

    def observe_bulk(self, fam: int, ts: float, gap_sec: float, hit: bool) -> bool:
        """One-shot backfill ingest without per-cid dedupe (call ``finish_backfill`` afterwards)."""
        try:
            ts_f = float(ts)
            gap_f = float(gap_sec)
        except (TypeError, ValueError):
            return False
        if not math.isfinite(ts_f) or ts_f <= 0.0 or not math.isfinite(gap_f) or gap_f < 0.0:
            return False
        self._add_weighted(max(0, min(N_FAMILIES - 1, int(fam))), ts_f, gap_f, bool(hit))
        return True

    def finish_backfill(self, max_ts: float) -> None:
        """Seal a backfill: everything at or before ``max_ts`` counts as ingested; curves are re-derived."""
        try:
            mt = float(max_ts)
        except (TypeError, ValueError):
            mt = 0.0
        if math.isfinite(mt) and mt > self.watermark_ts:
            self.watermark_ts = mt
        self._lru = []
        self.refresh_all()

    def observe(self, fam: int, cid_hash: int, ts: float, gap_sec: float, hit: bool) -> bool:
        try:
            ts_f = float(ts)
            gap_f = float(gap_sec)
        except (TypeError, ValueError):
            return False
        if not math.isfinite(ts_f) or ts_f <= 0.0 or not math.isfinite(gap_f) or gap_f < 0.0:
            return False
        fam = max(0, min(N_FAMILIES - 1, int(fam)))
        pos = next((i for i, e in enumerate(self._lru) if e[0] == cid_hash), None)
        if pos is not None:
            if ts_f <= self._lru[pos][1] + 1e-6:
                return False
            self._lru[pos] = (cid_hash, ts_f)
        else:
            if ts_f <= self.watermark_ts + 1e-6:
                return False
            if len(self._lru) >= LRU_CAP:
                oldest_pos = min(range(len(self._lru)), key=lambda i: self._lru[i][1])
                evicted = self._lru[oldest_pos]
                # Mirror Rust swap_remove ordering
                self._lru[oldest_pos] = self._lru[-1]
                self._lru.pop()
                if evicted[1] > self.watermark_ts:
                    self.watermark_ts = evicted[1]
            self._lru.append((cid_hash, ts_f))

        fh = self.fams[fam]
        if fh.last_ts <= 0.0 or ts_f >= fh.last_ts:
            if fh.last_ts > 0.0 and ts_f > fh.last_ts:
                f = 0.5 ** ((ts_f - fh.last_ts) / DECAY_HALF_LIFE_SEC)
                fh.hit = [v * f for v in fh.hit]
                fh.miss = [v * f for v in fh.miss]
            fh.last_ts = ts_f
            weight = 1.0
        else:
            weight = 0.5 ** ((fh.last_ts - ts_f) / DECAY_HALF_LIFE_SEC)
        b = bucket_index(gap_f)
        if hit:
            fh.hit[b] += weight
        else:
            fh.miss[b] += weight
        self._dirty = True
        self._pending[fam] += 1
        if self._pending[fam] >= REDERIVE_EVERY:
            self._curves[fam] = derive_curve(fam, fh)
            self._pending[fam] = 0
            self.curve_version += 1
        return True

    def to_json_value(self) -> Dict[str, Any]:
        fams: Dict[str, Any] = {}
        for f, name in enumerate(FRESH_FAMILIES):
            fh = self.fams[f]
            fams[name] = {
                "t": _round3(fh.last_ts),
                "h": [_round3(v) for v in fh.hit],
                "m": [_round3(v) for v in fh.miss],
            }
        return {
            "v": 1,
            "wm": round(float(self.watermark_ts) * 1_000_000.0) / 1_000_000.0,
            "fams": fams,
            "lru": [[f"{h:016x}", round(float(ts) * 1_000_000.0) / 1_000_000.0] for h, ts in self._lru],
        }

    @classmethod
    def from_json_value(cls, v: Any) -> Optional["FreshnessStatsStore"]:
        if not isinstance(v, dict) or v.get("v") != 1:
            return None
        store = cls()
        try:
            store.watermark_ts = max(0.0, float(v.get("wm", 0.0) or 0.0))
        except (TypeError, ValueError):
            store.watermark_ts = 0.0
        fams = v.get("fams")
        if isinstance(fams, dict):
            for f, name in enumerate(FRESH_FAMILIES):
                obj = fams.get(name)
                if not isinstance(obj, dict):
                    continue
                fh = store.fams[f]
                try:
                    fh.last_ts = max(0.0, float(obj.get("t", 0.0) or 0.0))
                except (TypeError, ValueError):
                    fh.last_ts = 0.0
                for key in ("h", "m"):
                    arr = obj.get(key)
                    if not isinstance(arr, list):
                        continue
                    dst = fh.hit if key == "h" else fh.miss
                    for b, item in enumerate(arr[:N_BUCKETS]):
                        try:
                            val = float(item)
                        except (TypeError, ValueError):
                            val = 0.0
                        dst[b] = max(0.0, val) if math.isfinite(val) else 0.0
        lru = v.get("lru")
        if isinstance(lru, list):
            for item in lru[:LRU_CAP]:
                if not isinstance(item, list) or len(item) < 2:
                    continue
                try:
                    store._lru.append((int(str(item[0]), 16), float(item[1])))
                except (TypeError, ValueError):
                    continue
        store.refresh_all()
        store._dirty = False
        return store

    @classmethod
    def load_from_path(cls, path: str) -> Optional["FreshnessStatsStore"]:
        try:
            with open(path, "r", encoding="utf-8") as fh:
                data = json.load(fh)
        except (OSError, ValueError):
            return None
        return cls.from_json_value(data)

    def save_to_path(self, path: str) -> None:
        """Atomic write (``.tmp`` + ``os.replace``). Callers must skip this in read-only mode."""
        tmp = os.path.splitext(path)[0] + ".json.tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(self.to_json_value(), fh, ensure_ascii=True, separators=(",", ":"))
        os.replace(tmp, path)
        self._dirty = False


_FEED_EXCLUDED_REASONS = frozenset(
    {
        "first_turn",
        "account_switch",
        "revert_reset",
        "compact_reset",
        "model_switch",
        "small_ctx",
        "first_cacheable",
        "rule_change",
    }
)


def iter_step_observations(
    steps: Sequence[Any],
    min_cacheable_tokens: int = 32000,
    since_ts: float = 0.0,
) -> List[Tuple[int, float, float, bool]]:
    """Extract ``(fam, ts, gap_sec, hit)`` survival observations from chronological classified steps.

    Outcomes are physical (``survival_outcome``), independent of the idle_rewarm label; compaction,
    revert, account/model switch, rule change, small-context and first-cacheable steps are excluded,
    as are delayed out-of-order steps and model-family changes. No SQLite IO is involved.
    """
    out: List[Tuple[int, float, float, bool]] = []
    prev: Any = None
    for st in steps or []:
        try:
            ts = float(getattr(st, "timestamp", 0.0) or 0.0)
        except (TypeError, ValueError):
            continue
        if ts <= 0.0:
            continue
        if prev is not None:
            p_ts = float(getattr(prev, "timestamp", 0.0) or 0.0)
            if ts < p_ts:
                continue  # delayed out-of-order step: never pollutes the forward cursor
            cur_model = str(getattr(st, "model", "") or "")
            prev_model = str(getattr(prev, "model", "") or "")
            fam_cur = fresh_family_index(cur_model or prev_model)
            fam_prev = fresh_family_index(prev_model or cur_model)
            if (
                ts >= since_ts
                and fam_cur == fam_prev
                and not bool(getattr(st, "is_compact", False))
                and not bool(getattr(st, "is_revert", False))
                and not bool(getattr(st, "is_account_switch", False))
                and str(getattr(st, "reason", "") or "") not in _FEED_EXCLUDED_REASONS
            ):
                outcome = survival_outcome(
                    int(getattr(prev, "total_tokens", 0) or 0),
                    int(getattr(st, "cache_read_tokens", 0) or 0),
                    min_cacheable_tokens,
                )
                gap = observation_gap_sec(ts, p_ts, None, int(getattr(prev, "output_tokens", 0) or 0))
                if outcome is not None and gap is not None:
                    out.append((fam_cur, ts, gap, outcome))
        prev = st
    return out
