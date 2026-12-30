"""Step cache classification, model-switch reconciliation, 24h rolling settlement, and quota velocity."""

from __future__ import annotations

import bisect
import datetime
import math
import time
from dataclasses import replace
from typing import Any, Callable, Dict, List, Optional, Tuple

try:
    from core.adaptive_steps import (
        AdaptiveStepsResult,
        compute_adaptive_steps_v2 as _imported_compute_adaptive_steps_v2,
    )
except ImportError:
    AdaptiveStepsResult = None  # type: ignore[assignment,misc]
    _imported_compute_adaptive_steps_v2 = None  # type: ignore[assignment]

from core.monitor.constants import (
    FRESHNESS_RESCUE_WINDOW_SEC,
    T1_CONSEC_MISS_THRESHOLD,
    _DEG_KIND_RANK,
    _FIVE_HOUR_MAX_RESET_WINDOW_SEC,
)
from core.monitor.formatting import (
    _normalize_tier_norm,
    normalize_model_compare_key,
    parse_iso_timestamp,
    resolve_model_freshness_window_sec,
    resolve_model_label,
)
from core.monitor.models import (
    ConversationSummary,
    MonitorSnapshot,
    QuotaPoolInfo,
    StepRecord,
    _RawStepSlot,
)
from core.monitor.freshness_stats import (
    EPS_FLOOR as _FRESH_EPS_FLOOR,
    FREQ_MAX_IDLE as _FRESH_FREQ_MAX_IDLE,
    FREQ_SURVIVAL as _FRESH_FREQ_SURVIVAL,
    IDLE_ATTRIB as _FRESH_IDLE_ATTRIB,
    STREAK_HIGH_SURVIVAL as _FRESH_STREAK_HIGH_SURVIVAL,
    fresh_family_index as _fresh_family_index,
    observation_gap_sec as _observation_gap_sec,
)

def _get_compute_adaptive_steps_v2() -> Optional[Callable[..., Any]]:
    global _imported_compute_adaptive_steps_v2, AdaptiveStepsResult
    if _imported_compute_adaptive_steps_v2 is not None:
        return _imported_compute_adaptive_steps_v2
    try:
        from core.adaptive_steps import (
            AdaptiveStepsResult as _asr,
            compute_adaptive_steps_v2 as _fn,
        )
        AdaptiveStepsResult = _asr
        _imported_compute_adaptive_steps_v2 = _fn
        return _fn
    except ImportError:
        return None


def _pick_more_severe_deg_kind(a: str, b: str) -> str:
    ka = a if a in _DEG_KIND_RANK else ""
    kb = b if b in _DEG_KIND_RANK else ""
    return ka if _DEG_KIND_RANK[ka] >= _DEG_KIND_RANK[kb] else kb


def _tier_deg_min(tier_norm: str) -> int:
    if tier_norm == "pro":
        return 50
    if tier_norm == "free":
        return 30
    return 400


def _pick_preferred_deg_at(a: Optional[int], b: Optional[int], deg_min: int = 400) -> Optional[int]:
    """Pick the most informative degradation step load: prefer smallest high-load (>=deg_min), else smallest cold-start."""
    vals = [int(v) for v in (a, b) if v is not None and int(v) > 0]
    if not vals:
        return None
    dm = max(1, int(deg_min or 400))
    high = [v for v in vals if v >= dm]
    return min(high) if high else min(vals)


def compute_settled_rolling_24h_records(
    hourly_buckets: Dict[int, Dict[str, Any]],
    now_ts: float,
) -> List[Dict[str, Any]]:
    """Aggregate strictly settled rolling-24h windows into daily-keyed records for adaptive limit calculation.

    Guarantees:
    - Zero overlap with the live 24h window ``(now_ts - 86400, now_ts]``: every inspected window
      ends at ``end_h <= floor((now_ts - 86400) / 3600) - 1`` (so ``(end_h + 1) * 3600 <= now_ts - 86400``),
      eliminating midnight step-cliff jumps and half-hour timezone leakage.
    - Bounded O(360) horizon (``max_settled_h - 360``) so sparse ancient buckets never cause CPU spikes.
    - Same-day post-degradation contamination guard (including unsettled later-same-day degradation
      lookahead so a day that already degraded later never briefly triggers ``adaptive_up``).
    - Non-empty day guard: a calendar day with 0 own steps never produces a phantom recovery record.
    """
    if not hourly_buckets:
        return []
    max_settled_h = int(math.floor((float(now_ts) - 86400.0) / 3600.0)) - 1
    min_horizon_h = max_settled_h - 360

    def _day_of_hour(h_epoch: int) -> str:
        # Use the closing second of the UTC hour bucket so half-hour timezones never bleed into the next day
        return datetime.datetime.fromtimestamp((h_epoch + 1) * 3600 - 1).strftime("%Y-%m-%d")

    settled_map: Dict[int, Dict[str, Any]] = {}
    unsettled_degraded_days: set[str] = set()
    unsettled_deg_hours: List[int] = []
    for raw_h, rec in hourly_buckets.items():
        try:
            hk = int(raw_h)
        except (TypeError, ValueError):
            continue
        if hk < min_horizon_h or not isinstance(rec, dict):
            continue
        deg_v = bool(rec.get("degraded", False))
        if hk > max_settled_h:
            if deg_v:
                unsettled_degraded_days.add(_day_of_hour(hk))
                unsettled_deg_hours.append(hk)
            continue
        steps_v = max(0, int(rec.get("steps", 0) or 0))
        deg_at_raw = rec.get("degraded_24h_at")
        deg_at_v = int(deg_at_raw) if (deg_at_raw is not None and not isinstance(deg_at_raw, bool) and int(deg_at_raw) > 0) else None
        if steps_v == 0 and not deg_v:
            continue
        settled_map[hk] = {"steps": steps_v, "degraded": deg_v, "degraded_24h_at": deg_at_v}

    if not settled_map:
        return []

    def _touches_unsettled_deg(h_val: int) -> bool:
        return any(u_hk - 23 <= h_val <= u_hk for u_hk in unsettled_deg_hours)

    day_own_steps: Dict[str, int] = {}
    day_first_deg_h: Dict[str, int] = {}
    day_last_deg_h: Dict[str, int] = {}
    for hk, rec in settled_map.items():
        d_str = _day_of_hour(hk)
        day_own_steps[d_str] = day_own_steps.get(d_str, 0) + rec["steps"]
        if rec["degraded"]:
            prev_h = day_first_deg_h.get(d_str)
            if prev_h is None or hk < prev_h:
                day_first_deg_h[d_str] = hk
            last_h = day_last_deg_h.get(d_str)
            if last_h is None or hk > last_h:
                day_last_deg_h[d_str] = hk

    day_post_deg_hours: Dict[str, int] = {}
    day_post_deg_steps: Dict[str, int] = {}
    day_post_deg_touched_unsettled: set[str] = set()
    for hk, rec in settled_map.items():
        d_str = _day_of_hour(hk)
        last_deg = day_last_deg_h.get(d_str)
        if last_deg is None or d_str in unsettled_degraded_days:
            continue
        if hk > last_deg and (not rec["degraded"]) and rec["steps"] > 0:
            if _touches_unsettled_deg(hk):
                day_post_deg_touched_unsettled.add(d_str)
            day_post_deg_hours[d_str] = day_post_deg_hours.get(d_str, 0) + 1
            day_post_deg_steps[d_str] = day_post_deg_steps.get(d_str, 0) + rec["steps"]

    min_h = min(settled_map.keys())
    max_h = max(settled_map.keys())
    scan_end = min(max_h + 23, max_settled_h)

    contaminated_hours: set[int] = set()
    for h in range(min_h, scan_end + 1):
        d_str = _day_of_hour(h)
        first_deg = day_first_deg_h.get(d_str)
        if first_deg is not None and h >= first_deg:
            contaminated_hours.add(h)

    by_day: Dict[str, Dict[str, Any]] = {}
    win_steps = 0
    bad_in_win = 0
    for end_h in range(min_h, scan_end + 1):
        enter_rec = settled_map.get(end_h)
        if enter_rec is not None:
            win_steps += enter_rec["steps"]
        if end_h in contaminated_hours or (enter_rec is not None and enter_rec["degraded"]):
            bad_in_win += 1

        leave_h = end_h - 24
        if leave_h >= min_h:
            leave_rec = settled_map.get(leave_h)
            if leave_rec is not None:
                win_steps -= leave_rec["steps"]
            if leave_h in contaminated_hours or (leave_rec is not None and leave_rec["degraded"]):
                bad_in_win -= 1

        d_str = _day_of_hour(end_h)
        # Check degradation BEFORE win_steps <= 0 guard so 0-step degraded buckets with explicit degraded_24h_at are never dropped!
        if enter_rec is not None and enter_rec["degraded"]:
            deg_load = enter_rec["degraded_24h_at"] if enter_rec["degraded_24h_at"] is not None else win_steps
            if deg_load is not None and deg_load > 0:
                slot = by_day.setdefault(d_str, {"date": d_str, "safe_steps": 0, "degraded_at": None})
                slot["degraded_at"] = _pick_preferred_deg_at(slot["degraded_at"], deg_load)
            continue

        if win_steps <= 0:
            continue

        if (
            bad_in_win == 0
            and day_own_steps.get(d_str, 0) > 0
            and d_str not in unsettled_degraded_days
            and not _touches_unsettled_deg(end_h)
        ):
            slot = by_day.setdefault(d_str, {"date": d_str, "safe_steps": 0, "degraded_at": None})
            if win_steps > slot["safe_steps"]:
                slot["safe_steps"] = win_steps

    out: List[Dict[str, Any]] = []
    for d_str in sorted(by_day.keys()):
        rec = by_day[d_str]
        deg_at = rec["degraded_at"]
        safe_s = int(rec["safe_steps"])
        if deg_at is not None:
            safe_s = min(safe_s, max(0, deg_at - 1))
        entry: Dict[str, Any] = {"date": d_str, "safe_steps": safe_s, "degraded_at": deg_at}
        if (
            deg_at is not None
            and d_str not in unsettled_degraded_days
            and d_str not in day_post_deg_touched_unsettled
        ):
            post_h_cnt = day_post_deg_hours.get(d_str, 0)
            post_steps = day_post_deg_steps.get(d_str, 0)
            if post_h_cnt >= 3 and post_steps >= max(1200, int((deg_at or 0) * 1.5)):
                entry["post_deg_safe_steps"] = post_steps
        out.append(entry)
    return out


def compute_adaptive_daily_steps_limits(
    base_warn: int,
    base_alert: int,
    history_days: List[Dict[str, Any]],
    *,
    recent_recovery_steps: int = 0,
) -> Tuple[int, int, str, str, int]:
    """Adapt per-account daily step protection thresholds from strictly completed historical days.

    Uses ``base_alert`` (default 1200) / ``base_warn`` (default 960) as the initial baseline:
    - Never chases today's live step count (only completed days strictly earlier than today qualify).
    - Scales up smoothly (+15% rounded up to nearest 100, capped at max(3x base, 5000)) when an
      account has proven healthy full-day capacity above ``base_alert`` (including settled same-day
      post-degradation sustained healthy recovery ``post_deg_safe_steps``).
    - Tightens conservatively (85% of first high-volume degradation step >=400, floor 600) if an
      account degraded after running high volume and has not subsequently surpassed it healthily;
      when ``recent_recovery_steps`` proves sustained recent healthy throughput >= max(base_alert,
      2 * latest_high_deg_steps), lifts stale tightening back to ``default`` (never chasing ``adaptive_up`` early).
    Returns ``(eff_warn, eff_alert, mode, note, hist_safe_peak)``.
    """
    b_alert = max(50, int(base_alert))
    b_warn = max(1, min(b_alert - 1, int(base_warn)))
    warn_ratio = min(0.95, max(0.50, float(b_warn) / float(b_alert)))

    hist_safe_peak = 0
    latest_high_deg_date = ""
    latest_high_deg_steps: Optional[int] = None
    ordered = sorted(
        (d for d in (history_days or []) if isinstance(d, dict) and d.get("date")),
        key=lambda d: str(d.get("date", "")),
    )
    for rec in ordered:
        d_str = str(rec.get("date", ""))
        safe_s = max(0, int(rec.get("safe_steps", 0) or 0))
        post_safe = max(0, int(rec.get("post_deg_safe_steps", 0) or 0))
        deg_raw = rec.get("degraded_at")
        deg_at = max(1, int(deg_raw)) if deg_raw is not None else None
        if deg_at is None:
            if safe_s > hist_safe_peak:
                hist_safe_peak = safe_s
            if latest_high_deg_steps is not None and d_str > latest_high_deg_date and safe_s >= latest_high_deg_steps:
                latest_high_deg_steps = None
                latest_high_deg_date = ""
        else:
            if deg_at >= 400:
                latest_high_deg_date = d_str
                latest_high_deg_steps = deg_at
            if post_safe >= max(b_alert, deg_at):
                if post_safe > hist_safe_peak:
                    hist_safe_peak = post_safe
                if (
                    latest_high_deg_steps is not None
                    and d_str >= latest_high_deg_date
                    and post_safe >= latest_high_deg_steps
                ):
                    latest_high_deg_steps = None
                    latest_high_deg_date = ""

    if hist_safe_peak > b_alert and latest_high_deg_steps is None:
        raw_target = int(math.ceil((hist_safe_peak * 1.15) / 100.0) * 100)
        eff_alert = min(max(b_alert * 3, 5000), max(b_alert, raw_target))
        eff_warn = max(1, min(eff_alert - 1, int(round((eff_alert * warn_ratio) / 10.0) * 10)))
        return eff_warn, eff_alert, "adaptive_up", f"按历史安全峰值 {hist_safe_peak} 步自适应上调", hist_safe_peak

    if latest_high_deg_steps is not None and latest_high_deg_steps < b_alert:
        eff_alert = max(600, min(b_alert, int(math.floor((latest_high_deg_steps * 0.85) / 50.0) * 50)))
        if eff_alert < b_alert:
            recov_s = max(0, int(recent_recovery_steps or 0))
            if recov_s >= max(b_alert, latest_high_deg_steps * 2):
                return (
                    b_warn,
                    b_alert,
                    "default",
                    f"近期已连续健康跑过 {recov_s} 步，已解除历史 {latest_high_deg_steps} 步旧收紧（待退出24h窗后自动校准）",
                    hist_safe_peak,
                )
            eff_warn = max(1, min(eff_alert - 1, int(round((eff_alert * warn_ratio) / 10.0) * 10)))
            return eff_warn, eff_alert, "adaptive_down", f"按历史 {latest_high_deg_steps} 步曾降档保守收紧", hist_safe_peak

    return b_warn, b_alert, "default", "初始建议值", hist_safe_peak


def _freshness_sort_key(c: ConversationSummary) -> Tuple[int, float, int, float]:
    if c.freshness_invalid_reason:
        return (0, -float(c.consec_miss), -c.context_tokens, -c.latest_timestamp)
    if str(getattr(c, "freshness_zone", "") or "") == "expired":
        return (3, 0.0, -c.context_tokens, -c.latest_timestamp)
    rem = c.freshness_remaining_sec
    exp_sec = int(getattr(c, "freshness_expire_sec", 0) or 0)
    raw_rescue = getattr(c, "freshness_rescue_sec", None)
    if exp_sec > 0 and raw_rescue is not None:
        rescue_w = max(0, int(raw_rescue))
    else:
        rescue_w = int(raw_rescue or 0) or FRESHNESS_RESCUE_WINDOW_SEC
    if rem is None or rem <= -rescue_w:
        return (3, 0.0, -c.context_tokens, -c.latest_timestamp)
    size_bonus = 35.0 if c.context_tokens >= 300_000 else (15.0 if c.context_tokens >= 200_000 else 0.0)
    if rem <= 60:  # rescue (-90..0) 与 warn (1..60) 同属高优先抢救桶
        return (1, float(rem) - size_bonus, -c.context_tokens, -c.latest_timestamp)
    return (2, float(rem) - size_bonus * 0.8, -c.context_tokens, -c.latest_timestamp)


def _is_reset_beyond_five_hour_window(reset_iso: Optional[str], now_ts: float) -> bool:
    """Return True when resetTime lies >6h in the future (cannot belong to a 5-hour quota window)."""
    if not reset_iso:
        return False
    r_ts = parse_iso_timestamp(reset_iso)
    if r_ts is None:
        return False
    return (r_ts - now_ts) > _FIVE_HOUR_MAX_RESET_WINDOW_SEC


def _is_five_hour_clamped_by_weekly(
    pool: QuotaPoolInfo,
    now_ts: float,
    *,
    summary_5h_pct: Optional[float] = None,
    summary_5h_reset: Optional[str] = None,
) -> bool:
    """Detect when GetUserStatus's model-level quotaInfo was clamped to the tighter weekly limit.

    Antigravity's GetUserStatus returns effective model quota = min(5h, weekly) plus the binding
    window's resetTime. Whenever weekly remaining falls below 5h remaining, GetUserStatus reports
    the weekly fraction & weekly resetTime (e.g. 16% / 3d13h) on every model, whereas native
    RetrieveUserQuotaSummary exposes the independent 5h bucket (e.g. 98% / 4h36m).
    """
    if _is_reset_beyond_five_hour_window(pool.five_hour_reset_at, now_ts):
        return True
    if pool.five_hour_reset_at and pool.weekly_reset_at:
        fh_ts = parse_iso_timestamp(pool.five_hour_reset_at)
        wk_ts = parse_iso_timestamp(pool.weekly_reset_at)
        if fh_ts is not None and wk_ts is not None and abs(fh_ts - wk_ts) <= 120.0:
            if summary_5h_reset:
                s5_ts = parse_iso_timestamp(summary_5h_reset)
                if s5_ts is not None and abs(s5_ts - fh_ts) > 300.0:
                    return True
            elif (
                summary_5h_pct is not None
                and pool.weekly_pct is not None
                and summary_5h_pct > pool.weekly_pct + 1.0
            ):
                return True
    if (
        summary_5h_pct is not None
        and pool.weekly_pct is not None
        and pool.five_hour_pct is not None
        and summary_5h_pct > pool.weekly_pct + 1.0
        and abs(pool.five_hour_pct - pool.weekly_pct) <= 2.0
        and pool.five_hour_pct < summary_5h_pct - 1.0
    ):
        # Guard against falsely reverting a freshly unclamped 5h value back to stale cache:
        # if pool.five_hour_reset_at is clearly an independent in-window 5h reset (>5m away from weekly_reset_at),
        # GetUserStatus is already reporting the real 5h bucket (NOT clamped by weekly).
        if pool.five_hour_reset_at and pool.weekly_reset_at:
            fh_ts = parse_iso_timestamp(pool.five_hour_reset_at)
            wk_ts = parse_iso_timestamp(pool.weekly_reset_at)
            if fh_ts is not None and wk_ts is not None and abs(fh_ts - wk_ts) > 300.0:
                return False
        return True
    return False


def _is_reset_matching_weekly(reset_iso: Optional[str], weekly_reset_iso: Optional[str]) -> bool:
    if not reset_iso or not weekly_reset_iso:
        return False
    r_ts = parse_iso_timestamp(reset_iso)
    w_ts = parse_iso_timestamp(weekly_reset_iso)
    return r_ts is not None and w_ts is not None and abs(r_ts - w_ts) <= 120.0


def compute_quota_pool_velocity(
    pool: QuotaPoolInfo,
    samples: List[Tuple[float, Optional[float], Optional[float], str, str]],
    now_ts: float,
) -> None:
    """原地填充 pool 的 *_reset_in_sec / burn_pct_per_hour / eta_exhaust_sec / will_exhaust_before_reset / weekly_pace_ratio。"""
    fh_reset_in: Optional[int] = None
    if pool.five_hour_reset_at:
        r_ts = parse_iso_timestamp(pool.five_hour_reset_at)
        if r_ts is not None:
            fh_reset_in = max(0, int(round(r_ts - now_ts)))
    wk_reset_in: Optional[int] = None
    if pool.weekly_reset_at:
        w_ts = parse_iso_timestamp(pool.weekly_reset_at)
        if w_ts is not None:
            wk_reset_in = max(0, int(round(w_ts - now_ts)))
    pool.five_hour_reset_in_sec = fh_reset_in
    pool.weekly_reset_in_sec = wk_reset_in

    def _calc_window_burn(
        idx_val: int,
        idx_rst: int,
        cur_pct: Optional[float],
        *,
        max_reset_horizon_sec: Optional[float] = None,
    ) -> Tuple[Optional[float], Optional[int]]:
        pts: List[Tuple[float, float, str]] = []
        for s in samples:
            if len(s) < 5 or s[idx_val] is None or not math.isfinite(float(s[idx_val])):
                continue
            s_ts = float(s[0])
            s_rst = str(s[idx_rst] or "")
            if max_reset_horizon_sec is not None and s_rst:
                r_chk = parse_iso_timestamp(s_rst)
                if r_chk is not None and (r_chk - s_ts) > max_reset_horizon_sec:
                    continue
            pts.append((s_ts, float(s[idx_val]), s_rst))
        if len(pts) < 2:
            return None, None
        pts.sort(key=lambda x: x[0])
        seg_rev = [pts[-1]]
        anchor_r = pts[-1][2]
        for i in range(len(pts) - 2, -1, -1):
            _nt, newer_v, _newer_r = seg_rev[-1]
            _ot, older_v, older_r = pts[i]
            if newer_v > older_v + 0.20:
                break
            if older_r:
                if anchor_r and anchor_r != older_r:
                    # Tolerate upstream ±1~2s resetTime jitter; only treat >120s shift as a new reset cycle
                    t_new_r = parse_iso_timestamp(anchor_r)
                    t_old_r = parse_iso_timestamp(older_r)
                    if t_new_r is None or t_old_r is None or abs(t_new_r - t_old_r) > 120.0:
                        break
                elif not anchor_r:
                    anchor_r = older_r
            seg_rev.append(pts[i])
        seg = list(reversed(seg_rev))
        if len(seg) < 2:
            return None, None
        end_ts, end_v, _ = seg[-1]
        win60 = [p for p in seg if p[0] >= end_ts - 3600.0]
        chosen = win60
        span60 = (win60[-1][0] - win60[0][0]) if len(win60) >= 2 else 0.0
        if len(win60) < 2 or span60 < 300.0:
            win120 = [p for p in seg if p[0] >= end_ts - 7200.0]
            span120 = (win120[-1][0] - win120[0][0]) if len(win120) >= 2 else 0.0
            if len(win120) >= 2 and span120 > span60:
                chosen = win120
        if len(chosen) < 2:
            return None, None
        start_ts, start_v, _ = chosen[0]
        dt = end_ts - start_ts
        if dt < 60.0:
            return None, None
        delta = max(0.0, start_v - end_v)
        if delta < 0.01:
            return 0.0, None
        burn = round(delta / (dt / 3600.0), 2)
        if burn <= 0.0:
            return 0.0, None
        eff_cur = cur_pct if cur_pct is not None else end_v
        eta = min(7 * 86400, max(0, int(round((max(0.0, eff_cur) / burn) * 3600.0))))
        return burn, eta

    cur_fh_hi = (
        pool.five_hour_fraction * 100.0
        if pool.five_hour_fraction is not None
        else pool.five_hour_pct
    )
    cur_wk_hi = (
        pool.weekly_fraction * 100.0
        if pool.weekly_fraction is not None
        else pool.weekly_pct
    )
    fh_is_clamped_fallback = fh_reset_in is not None and fh_reset_in > _FIVE_HOUR_MAX_RESET_WINDOW_SEC
    if fh_is_clamped_fallback:
        pool.burn_pct_per_hour = None
        pool.eta_exhaust_sec = None
        pool.will_exhaust_before_reset = False
    else:
        burn_5h, eta_5h = _calc_window_burn(1, 3, cur_fh_hi, max_reset_horizon_sec=_FIVE_HOUR_MAX_RESET_WINDOW_SEC)
        pool.burn_pct_per_hour = burn_5h
        pool.eta_exhaust_sec = eta_5h
        pool.will_exhaust_before_reset = bool(
            eta_5h is not None
            and fh_reset_in is not None
            and 0 < fh_reset_in <= _FIVE_HOUR_MAX_RESET_WINDOW_SEC
            and eta_5h < fh_reset_in
        )

    burn_wk, eta_wk = _calc_window_burn(2, 4, cur_wk_hi)
    pool.weekly_burn_pct_per_hour = burn_wk
    pool.weekly_eta_exhaust_sec = eta_wk

    wk_pace: Optional[float] = None
    if cur_wk_hi is not None and wk_reset_in is not None:
        wk_rem = max(0.0, min(7.0 * 86400.0, float(wk_reset_in)))
        elapsed = max(0.0, 7.0 * 86400.0 - wk_rem)
        if elapsed >= 1800.0 and cur_wk_hi < 99.5:
            used_frac = max(0.0, (100.0 - cur_wk_hi) / 100.0)
            time_frac = elapsed / (7.0 * 86400.0)
            if time_frac > 0.0:
                wk_pace = round(used_frac / time_frac, 2)
        elif burn_wk is not None and burn_wk > 0.0:
            wk_pace = round((burn_wk * (wk_rem / 3600.0)) / max(0.1, cur_wk_hi), 2)
    pool.weekly_pace_ratio = wk_pace


def reconcile_model_switches_from_gens(
    steps: List[StepRecord],
    aligned_gens: List[Optional[Any]],
    enum_map: Optional[Dict[str, str]] = None,
) -> Tuple[List[StepRecord], bool]:
    """仅依据 SQLite 真实 gen_metadata.model_label（绝不采信展示兜底 fallback）修订跨空模型边界的 model_switch。"""
    if not steps or not aligned_gens:
        return list(steps), False
    # 尾对齐：适配快路径 aligned_gens 仅末尾 <=10 步
    s_off = len(steps) - len(aligned_gens)
    out: List[StepRecord] = []
    changed = False
    last_real_key = ""
    prev_ts: Optional[float] = None
    for idx, st in enumerate(steps):
        is_delayed_ooo = (
            prev_ts is not None
            and st.timestamp > 0.0
            and prev_ts > 0.0
            and st.timestamp < prev_ts - 5.0
        )
        real_m = st.model
        if not real_m:
            gi = idx - s_off
            g = aligned_gens[gi] if 0 <= gi < len(aligned_gens) else None
            g_lbl = getattr(g, "model_label", "") if g is not None else ""
            if g_lbl:
                real_m = resolve_model_label(g_lbl, enum_map=enum_map)
        cur_real_key = normalize_model_compare_key(real_m, enum_map=enum_map) if real_m else ""

        if (
            (not is_delayed_ooo)
            and st.classification == "abnormal_miss"
            and st.reason in ("abnormal_zero", "partial_miss")
            and cur_real_key
            and last_real_key
            and cur_real_key != last_real_key
        ):
            out.append(
                replace(
                    st,
                    model=real_m,
                    classification="expected_cold",
                    reason="model_switch",
                    wasted_cold_tokens=0,
                )
            )
            changed = True
        else:
            out.append(st)

        if not is_delayed_ooo:
            if cur_real_key:
                last_real_key = cur_real_key
            if st.timestamp > 0.0:
                prev_ts = st.timestamp if prev_ts is None else max(prev_ts, st.timestamp)
    return (out if changed else list(steps)), changed


def compute_pressure(
    grade: str,
    today_steps: int,
    daily_steps_warn: int,
    daily_steps_alert: int,
    rolling_24h_steps: Optional[int] = None,
) -> str:
    """Map raw monitor state into a clean 5-tier pressure code for RULES automation."""
    if grade == "IDLE":
        return "offline_unknown"
    if grade in ("T1", "T2", "T3"):
        return "degraded"
    eff_steps = int(rolling_24h_steps) if rolling_24h_steps is not None else int(today_steps)
    if eff_steps >= daily_steps_alert:
        return "red"
    if grade == "WARN" or eff_steps >= daily_steps_warn:
        return "warn"
    return "normal"


def compute_cli_exit_code(snap: MonitorSnapshot) -> int:
    """Semantic exit code: 0=normal healthy, 1=warn/red/degraded throttle needed, 2=offline/unknown."""
    if snap.pressure == "offline_unknown":
        return 2
    if snap.pressure in ("warn", "red", "degraded"):
        return 1
    if snap.pressure == "normal":
        return 0
    return 2


def classify_steps(
    raw_steps: List[Any],
    idle_rewarm_sec: int = 180,
    min_cacheable_tokens: int = 32000,
    account_switches: Optional[List[float]] = None,
    rule_change_timestamps: Optional[List[float]] = None,
    enum_map: Optional[Dict[str, str]] = None,
    use_model_adaptive_idle: bool = False,
    freshness_store: Optional[Any] = None,
) -> List[StepRecord]:
    """Classify consecutive PLANNER_RESPONSE steps, filtering normal zero/partial-cache causes.

    With ``freshness_store`` (a ``FreshnessStatsStore``), idle re-warm is decided from the measured
    per-family survival curve: single-step gap gate ``g_idle`` plus the joint-likelihood /
    high-survival streak / recent-10 frequency gates; a rejected streak is flipped to ``abnormal_miss``.
    """
    classified: List[StepRecord] = []
    prev_out: int = 0
    # Current no-hit miss streak: (classified_idx, gap_sec, was_idle_rewarm, prev_total_at_step)
    miss_streak: List[Tuple[int, float, bool, int]] = []
    streak_prod: float = 1.0
    streak_all_high: bool = True
    streak_fam: Optional[int] = None
    # Earlier idle_rewarm steps with survival >= 0.80: (classified_idx, prev_total_at_step)
    high_surv_idles: List[Tuple[int, int]] = []
    prev_ts: Optional[float] = None
    prev_model: Optional[str] = None
    prev_model_key: str = ""
    prev_total: Optional[int] = None
    prev_step_idx: Optional[int] = None
    prev_cls: str = ""
    prev_reason: str = ""
    has_prior_cache: bool = False
    has_prior_compact: bool = False
    first_non_ooo_ts: Optional[float] = None
    consumed_rule_watermark: float = 0.0
    consumed_switch_watermark: float = 0.0
    non_ooo_hit_ts: List[float] = []
    switches = sorted(account_switches) if account_switches else []
    rule_ts = (
        sorted(
            float(t)
            for t in rule_change_timestamps
            if isinstance(t, (int, float)) and not isinstance(t, bool) and math.isfinite(float(t)) and float(t) > 0.0
        )
        if rule_change_timestamps
        else []
    )

    for idx, item in enumerate(raw_steps):
        if isinstance(item, _RawStepSlot):
            inp = max(0, int(item.input_tokens or 0))
            cr = max(0, int(item.cache_read_tokens or 0))
            out = max(0, int(item.output_tokens or 0))
            ts = float(item.timestamp or 0.0)
            model = str(item.model or "").strip()
            raw_si = item.step_index
            after_revert = bool(item.after_revert)
            after_checkpoint = bool(item.after_checkpoint)
            media_cnt = int(item.active_media_count or 0)
            media_bytes = int(item.active_media_bytes or 0)
            media_img = int(getattr(item, "active_media_images", 0) or 0)
            media_vid = int(getattr(item, "active_media_videos", 0) or 0)
            media_aud = int(getattr(item, "active_media_audios", 0) or 0)
            media_doc = int(getattr(item, "active_media_docs", 0) or 0)
            is_error_retry = bool(item.is_error_retry)
        else:
            inp = max(0, int(item.get("input_tokens", 0) or 0))
            cr = max(0, int(item.get("cache_read_tokens", 0) or 0))
            out = max(0, int(item.get("output_tokens", 0) or 0))
            ts = float(item.get("timestamp", 0.0) or 0.0)
            model = str(item.get("model", "") or "").strip()
            raw_si = item.get("step_index")
            after_revert = bool(item.get("after_revert", False))
            after_checkpoint = bool(item.get("after_checkpoint", False))
            media_cnt = int(item.get("active_media_count", 0) or 0)
            media_bytes = int(item.get("active_media_bytes", 0) or 0)
            media_img = int(item.get("active_media_images", 0) or 0)
            media_vid = int(item.get("active_media_videos", 0) or 0)
            media_aud = int(item.get("active_media_audios", 0) or 0)
            media_doc = int(item.get("active_media_docs", 0) or 0)
            is_error_retry = bool(item.get("is_error_retry", False))

        total = inp + cr
        if total <= 0:
            continue
        step_idx = int(raw_si) if raw_si is not None else idx
        hit_rate = (cr / total) * 100.0
        cur_model_key = normalize_model_compare_key(model, enum_map=enum_map) if model else ""

        # Identify delayed out-of-order steps BEFORE classification so they never trigger rule_change or pollute state
        is_delayed_ooo = prev_ts is not None and ts > 0.0 and prev_ts > 0.0 and ts < prev_ts - 5.0

        crossed_switch = False
        matched_switch_ts = 0.0
        if prev_ts is not None and ts > prev_ts and switches:
            for sw_ts in switches:
                if sw_ts > consumed_switch_watermark and prev_ts < sw_ts <= ts + 2.0:
                    crossed_switch = True
                    if sw_ts > matched_switch_ts:
                        matched_switch_ts = sw_ts

        latest_t_rule: Optional[float] = None
        if rule_ts and ts > 0.0:
            r_idx = bisect.bisect_right(rule_ts, ts + 2.0)
            if r_idx > 0:
                latest_t_rule = rule_ts[r_idx - 1]

        is_ckpt_shrink = (
            (not after_revert)
            and after_checkpoint
            and prev_total is not None
            and prev_total >= min_cacheable_tokens
            and total < prev_total * 0.85
        )
        if (
            not after_revert
            and not is_ckpt_shrink
            and prev_step_idx is not None
            and raw_si is not None
            and step_idx <= prev_step_idx
            and (prev_ts is None or ts <= 0.0 or prev_ts <= 0.0 or ts >= prev_ts - 5.0)
        ):
            # Stream-error auto-retry on the exact same step_index (explicit ERROR_MESSAGE retry or tight <=2% cr>0 match)
            is_same_step_retry = is_error_retry or (
                step_idx == prev_step_idx
                and cr > 0
                and prev_total is not None
                and prev_total > 0
                and abs(total - prev_total) <= max(2048, int(prev_total * 0.02))
            )
            if not is_same_step_retry:
                after_revert = True

        is_real_compact = (
            not after_revert
            and prev_total is not None
            and prev_total >= min_cacheable_tokens
            and ((after_checkpoint and total < prev_total * 0.85) or (total < prev_total * 0.75))
        )
        is_partial_drop = (
            cr > 0
            and prev_total is not None
            and prev_total >= min_cacheable_tokens
            and (prev_total - cr) >= 8192
            and (
                (cr < prev_total * 0.50 and hit_rate < 50.0)
                or (cr < prev_total * 0.75 and hit_rate < 75.0 and (prev_total - cr) >= 16384)
            )
        )
        is_expected_partial = is_partial_drop
        is_expected_cold_candidate = (cr == 0) or is_expected_partial
        eff_idle_sec = (
            resolve_model_freshness_window_sec(prev_model or model, int(idle_rewarm_sec))
            if use_model_adaptive_idle
            else int(idle_rewarm_sec)
        )
        is_idle_rewarm = prev_ts is not None and ts > 0 and prev_ts > 0 and (ts - prev_ts) >= eff_idle_sec
        step_gap: Optional[float] = None
        fresh_curve: Optional[Any] = None
        dynamic_flip_streak = False
        dynamic_flip_freq = False
        dynamic_high_surv_cur = False
        cur_s_val = 0.0
        if freshness_store is not None:
            dyn_fam = _fresh_family_index(prev_model or model)
            fresh_curve = freshness_store.curve(dyn_fam)
            if prev_ts is not None and ts > 0 and prev_ts > 0:
                step_gap = _observation_gap_sec(ts, prev_ts, None, prev_out)
            is_idle_rewarm = False
            if is_expected_cold_candidate and step_gap is not None and not is_delayed_ooo:
                cur_idx_eval = len(classified)
                min_r10_eval = max(0, cur_idx_eval - 9)
                if high_surv_idles:
                    high_surv_idles = [(ih, pth) for ih, pth in high_surv_idles if ih >= min_r10_eval]
                prior_high_r10 = sum(
                    1
                    for idx_i, _pt_i in high_surv_idles
                    if idx_i < len(classified) and classified[idx_i].reason == "idle_rewarm"
                )
                if streak_fam != dyn_fam:
                    streak_prod = 1.0
                    streak_all_high = True
                    for _ci, sg, _wi, _pt in miss_streak:
                        ps = fresh_curve.hit_prob_at(float(sg))
                        streak_prod *= max(1e-9, min(1.0, 1.0 - ps))
                        if ps < _FRESH_STREAK_HIGH_SURVIVAL:
                            streak_all_high = False
                    streak_fam = dyn_fam
                s_cur = fresh_curve.hit_prob_at(float(step_gap))
                cur_s_val = s_cur
                eps = max(_FRESH_EPS_FLOOR, min(0.5, float(fresh_curve.eps)))
                cand_prod = streak_prod * max(1e-9, min(1.0, 1.0 - s_cur))
                cand_all_high = streak_all_high and (s_cur >= _FRESH_STREAK_HIGH_SURVIVAL)
                cand_len = len(miss_streak) + 1
                p_abn = eps / (eps + (1.0 - eps) * cand_prod)
                p_nat_cur = (1.0 - s_cur) / max(1e-12, (1.0 - s_cur) + eps * s_cur)

                if float(step_gap) < float(fresh_curve.g_idle) or p_nat_cur < _FRESH_IDLE_ATTRIB:
                    gate = "A"
                elif p_abn >= 0.5:
                    gate = "B1"
                elif cand_len >= 2 and cand_all_high:
                    gate = "B2"
                elif prior_high_r10 + (1 if s_cur >= _FRESH_FREQ_SURVIVAL else 0) >= _FRESH_FREQ_MAX_IDLE:
                    gate = "C"
                else:
                    gate = ""

                is_idle_rewarm = (gate == "")
                if is_idle_rewarm:
                    dynamic_high_surv_cur = bool(s_cur >= _FRESH_FREQ_SURVIVAL)
                elif gate in ("B1", "B2"):
                    dynamic_flip_streak = True
                elif gate == "C":
                    dynamic_flip_freq = True
                elif gate == "A" and miss_streak:
                    if p_abn >= 0.5 or (cand_len >= 2 and cand_all_high):
                        dynamic_flip_streak = True
            elif step_gap is not None:
                is_idle_rewarm = bool(step_gap >= float(fresh_curve.g_idle))
        is_model_switch = bool(prev_model_key and cur_model_key and cur_model_key != prev_model_key)
        is_rule_change_eligible = (
            not is_delayed_ooo
            and latest_t_rule is not None
            and latest_t_rule > consumed_rule_watermark
            and ts <= latest_t_rule + 600.0
            and first_non_ooo_ts is not None
            and first_non_ooo_ts < latest_t_rule
            and prev_cls != "abnormal_miss"
            and prev_reason != "rule_change"
            and prev_ts is not None
            and prev_ts <= latest_t_rule + 90.0
            and (len(non_ooo_hit_ts) - bisect.bisect_left(non_ooo_hit_ts, latest_t_rule)) <= 1
        )

        if prev_ts is None:
            if cr > 0:
                cls, reason = "hit", "cached"
            else:
                cls, reason = "expected_cold", "first_turn"
        elif crossed_switch and is_expected_cold_candidate:
            cls, reason = "expected_cold", "account_switch"
        elif after_revert and is_expected_cold_candidate:
            cls, reason = "expected_cold", "revert_reset"
        elif is_real_compact:
            if cr == 0 or hit_rate < 75.0:
                cls, reason = "expected_cold", "compact_reset"
            else:
                cls, reason = "hit", "cached"
        elif is_expected_cold_candidate and is_model_switch:
            cls, reason = "expected_cold", "model_switch"
        elif cr == 0 and total < min_cacheable_tokens:
            cls, reason = "expected_cold", "small_ctx"
        elif (
            cr == 0
            and prev_total is not None
            and prev_total < min_cacheable_tokens
            and (not has_prior_cache)
            and (not has_prior_compact)
        ):
            # First turn crossing >=32K implicit cache threshold (only before any prior cache or compaction)
            cls, reason = "expected_cold", "first_cacheable"
        elif is_expected_cold_candidate and is_idle_rewarm:
            cls, reason = "expected_cold", "idle_rewarm"
        elif is_expected_cold_candidate and is_rule_change_eligible:
            # Global GEMINI.md rule edit invalidates prompt prefix once per conversation; monotonic watermark blocks multi-step whitewashing
            cls, reason = "expected_cold", "rule_change"
        elif cr == 0:
            cls, reason = "abnormal_miss", "abnormal_zero"
        elif is_partial_drop:
            cls, reason = "abnormal_miss", "partial_miss"
        elif prev_total is not None and prev_total > 0 and cr >= prev_total * 0.85 and hit_rate < 70.0:
            cls, reason = "hit", "cached_diluted"
        else:
            cls, reason = "hit", "cached"

        ctx_delta = (total - prev_total) if prev_total is not None else 0
        step_wasted = (
            max(0, min(prev_total, total) - cr)
            if (cls == "abnormal_miss" and prev_total is not None)
            else 0
        )
        classified.append(
            StepRecord(
                step_index=step_idx,
                timestamp=ts,
                model=model,
                input_tokens=inp,
                cache_read_tokens=cr,
                output_tokens=out,
                total_tokens=total,
                hit_rate=hit_rate,
                classification=cls,
                reason=reason,
                context_delta=ctx_delta,
                is_revert=after_revert,
                is_compact=is_real_compact,
                is_account_switch=crossed_switch,
                active_media_count=media_cnt,
                active_media_bytes=media_bytes,
                active_media_images=media_img,
                active_media_videos=media_vid,
                active_media_audios=media_aud,
                active_media_docs=media_doc,
                wasted_cold_tokens=step_wasted,
            )
        )
        if freshness_store is not None and not is_delayed_ooo:
            cur_ci = len(classified) - 1

            def _flip_to_abn(idx_f: int, pt_before: int) -> None:
                old = classified[idx_f]
                if old.reason != "idle_rewarm":
                    return
                classified[idx_f] = replace(
                    old,
                    classification="abnormal_miss",
                    reason="abnormal_zero" if old.cache_read_tokens == 0 else "partial_miss",
                    wasted_cold_tokens=max(0, min(pt_before, old.total_tokens) - old.cache_read_tokens),
                )

            if reason == "idle_rewarm":
                g_val = float(step_gap or 0.0)
                pt_b = int(prev_total or 0)
                miss_streak.append((cur_ci, g_val, True, pt_b))
                streak_prod *= max(1e-9, min(1.0, 1.0 - cur_s_val))
                if cur_s_val < _FRESH_STREAK_HIGH_SURVIVAL:
                    streak_all_high = False
                if dynamic_high_surv_cur:
                    high_surv_idles.append((cur_ci, pt_b))
            elif cls == "abnormal_miss":
                g_val = float(step_gap or 0.0)
                pt_b = int(prev_total or 0)
                if dynamic_flip_streak:
                    for idx_m, _gm, was_idle, pt_m in miss_streak:
                        if was_idle:
                            _flip_to_abn(idx_m, pt_m)
                    miss_streak = [(im, gm, False, ptm) for im, gm, _wi, ptm in miss_streak]
                if dynamic_flip_freq:
                    min_r10_idx = max(0, cur_ci - 9)
                    for idx_h, pt_h in high_surv_idles:
                        if idx_h >= min_r10_idx:
                            _flip_to_abn(idx_h, pt_h)
                    high_surv_idles = [(ih, pth) for ih, pth in high_surv_idles if ih < min_r10_idx]
                miss_streak.append((cur_ci, g_val, False, pt_b))
                streak_prod *= max(1e-9, min(1.0, 1.0 - cur_s_val))
                if cur_s_val < _FRESH_STREAK_HIGH_SURVIVAL:
                    streak_all_high = False
            else:
                miss_streak = []
                streak_prod = 1.0
                streak_all_high = True
                streak_fam = None
        # Do not let an out-of-order delayed historical step clobber the forward cursor or rule watermark
        if not is_delayed_ooo:
            if reason == "account_switch" and matched_switch_ts > consumed_switch_watermark:
                consumed_switch_watermark = matched_switch_ts
            if latest_t_rule is not None and latest_t_rule > consumed_rule_watermark:
                # Advance monotonic watermark on ANY expected_cold after t_rule (including <32K)
                # OR when an abnormal_miss was explicitly blocked from reusing t_rule by an ongoing miss/rule_change chain
                if cls == "expected_cold" or (
                    cls == "abnormal_miss" and (prev_cls == "abnormal_miss" or prev_reason == "rule_change")
                ):
                    consumed_rule_watermark = latest_t_rule
            if cls == "hit" and ts > 0.0:
                bisect.insort(non_ooo_hit_ts, ts)
            if cr > 0:
                has_prior_cache = True
            if is_real_compact or reason == "compact_reset":
                has_prior_compact = True
            if first_non_ooo_ts is None and ts > 0.0:
                first_non_ooo_ts = ts
            prev_ts = ts if (prev_ts is None or ts <= 0.0) else max(prev_ts, ts)
            if cur_model_key:
                prev_model = model
                prev_model_key = cur_model_key
            prev_total = total
            prev_out = out
            prev_step_idx = step_idx
            prev_cls = cls
            prev_reason = reason

    return classified


def _align_steps_with_gen_history(
    steps: List[StepRecord],
    gens: List[Any],
    max_gap_scan: int = 16,
) -> List[Optional[Any]]:
    """Align transcript StepRecords with SQLite GenTelemetry rows, resilient to Undo/revert & account slices."""
    if not steps:
        return []
    if not gens:
        return [None] * len(steps)

    aligned: List[Optional[Any]] = [None] * len(steps)
    gi = len(gens) - 1
    gap_lim = max(16, int(max_gap_scan))
    for si in range(len(steps) - 1, -1, -1):
        if gi < 0:
            break
        st = steps[si]
        # Tight 0.2% tolerance prevents adjacent 200K vs 202K steps from colliding after Undo branch drops
        tol_in = max(16, int(st.total_tokens * 0.002))
        tol_cr = max(16, int(max(st.cache_read_tokens, st.total_tokens) * 0.005))
        matched_idx = -1
        scan_lo = max(-1, gi - gap_lim)
        # Pass 1: exact/tight match on total_in + cached_in + output_tokens
        for cand in range(gi, scan_lo, -1):
            g = gens[cand]
            out_ok = (st.output_tokens <= 0 or g.output_tokens <= 0) or abs(g.output_tokens - st.output_tokens) <= max(16, int(st.output_tokens * 0.08))
            if abs(g.total_in - st.total_tokens) <= tol_in and abs(g.cached_in - st.cache_read_tokens) <= tol_cr and out_ok:
                matched_idx = cand
                break
        # Pass 2: fallback for slight SQLite/transcript cached_in accounting drift (must still match total_in & output_tokens tightly)
        if matched_idx < 0:
            pass2_lo = max(-1, gi - min(gap_lim, 6))
            for cand in range(gi, pass2_lo, -1):
                g = gens[cand]
                out_ok = (st.output_tokens <= 0 or g.output_tokens <= 0) or abs(g.output_tokens - st.output_tokens) <= max(16, int(st.output_tokens * 0.05))
                if abs(g.total_in - st.total_tokens) <= tol_in and out_ok and abs(g.cached_in - st.cache_read_tokens) <= max(256, int(st.total_tokens * 0.05)):
                    matched_idx = cand
                    break
        if matched_idx >= 0:
            aligned[si] = gens[matched_idx]
            gi = matched_idx - 1
    return aligned
