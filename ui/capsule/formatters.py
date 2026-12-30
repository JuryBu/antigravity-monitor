"""Formatting helpers, theme color gradients, and fallback core adapters for the capsule HUD."""

from __future__ import annotations

import datetime
from dataclasses import dataclass
from typing import Any, Dict, List, Optional, Tuple

from core.log_monitor import format_countdown, parse_iso_timestamp
from core.monitor.formatting import (
    _compute_freshness_zone,
    format_freshness_bar_value,
    format_freshness_card_header,
    format_freshness_card_main,
)

try:
    from core.log_monitor import resolve_cache_visual_tier
except ImportError:
    def resolve_cache_visual_tier(
        classification: str,
        reason: str = "",
        *,
        is_compact: bool = False,
        is_revert: bool = False,
    ) -> str:
        """Return canonical visual color tier: 'red' | 'purple' | 'orange' | 'green'."""
        if classification == "abnormal_miss":
            return "red"
        if (is_compact or reason == "compact_reset") and not is_revert:
            return "purple"
        if is_revert or classification == "expected_cold":
            return "orange"
        return "green"

try:
    from core.log_monitor import FRESHNESS_RESCUE_WINDOW_SEC, format_freshness_status
except ImportError:
    FRESHNESS_RESCUE_WINDOW_SEC = 90

    def format_freshness_status(
        remaining_sec: Optional[int],
        invalid_reason: str = "",
        rescue_window_sec: int = FRESHNESS_RESCUE_WINDOW_SEC,
        compact: bool = False,
    ) -> Tuple[str, str]:
        """Return (plain-Chinese label, semantic color key 'green'|'orange'|'red'|'muted')."""
        if invalid_reason:
            return ("已失效" if compact else invalid_reason, "red")
        if remaining_sec is None:
            return ("闲置", "muted")
        if remaining_sec > 60:
            return (f"剩 {format_countdown(remaining_sec)}", "green")
        if remaining_sec > 0:
            return (
                f"快冷 {format_countdown(remaining_sec)}" if compact else f"即将冷却 剩 {format_countdown(remaining_sec)}",
                "orange",
            )
        if remaining_sec >= -int(rescue_window_sec):
            rescue_left = max(0, int(rescue_window_sec) + int(remaining_sec))
            cd_s = format_countdown(rescue_left) if rescue_left > 0 else "0:00"
            return (
                f"抢救 {cd_s}" if compact else f"临界抢救 剩 {cd_s}",
                "red",
            )
        return ("已冷却", "orange")

try:
    from core.log_monitor import resolve_tier_display
except ImportError:
    def resolve_tier_display(tier_id: str) -> Tuple[str, str]:
        """Strictly parse Hub userTier.id -> (tier_label, tier_short)."""
        low = (tier_id or "").strip().lower()
        if "ultra" in low:
            return ("Ultra", "[U]")
        if "pro" in low:
            return ("Pro", "[P]")
        if "free" in low:
            return ("Free", "[F]")
        return ("", "")

_BJ_TZ = datetime.timezone(datetime.timedelta(hours=8))

_CACHE_REASON_CN_FALLBACK: Dict[str, str] = {
    "partial_miss": "部分失效",
    "cached_diluted": "命中·新输入稀释",
}
_COLD_SHORT_BADGE_FALLBACK: Dict[str, str] = {
    "partial_miss": "部分失",
}
_LOG_CELL_TITLES: Dict[str, str] = {
    "503": "503 繁忙",
    "timeout": "请求超时",
    "403": "403 权限",
    "retry": "网络重试",
}

UI_FONT = "Microsoft YaHei UI"
MONO_FONT = "Consolas"


def _format_duration_short(seconds: Optional[int]) -> str:
    """Format duration seconds into compact human string like 45m / 2h10m / 3d05h."""
    if seconds is None:
        return ""
    sec = int(seconds)
    if sec <= 0:
        return ""
    if sec < 3600:
        return f"{max(1, sec // 60)}m"
    if sec < 86400:
        h = sec // 3600
        m = (sec % 3600) // 60
        return f"{h}h{m:02d}m" if m > 0 else f"{h}h"
    d = sec // 86400
    h = (sec % 86400) // 3600
    return f"{d}d{h}h" if h > 0 else f"{d}d"


def _resolve_reset_remaining_sec(
    reset_in_sec: Optional[int],
    reset_at_iso: Optional[str],
    now_ts: float,
) -> Optional[int]:
    if reset_in_sec is not None:
        return max(0, int(reset_in_sec))
    if reset_at_iso:
        ts = parse_iso_timestamp(reset_at_iso)
        if ts is not None:
            return max(0, int(round(ts - now_ts)))
    return None


def _format_beijing_reset_clock(
    reset_at_iso: Optional[str],
    reset_in_sec: Optional[int],
    now_ts: float,
) -> str:
    ts: Optional[float] = None
    if reset_at_iso:
        ts = parse_iso_timestamp(reset_at_iso)
    if ts is None and reset_in_sec is not None and int(reset_in_sec) > 0:
        ts = now_ts + float(reset_in_sec)
    if ts is None:
        return ""
    now_bj = datetime.datetime.fromtimestamp(now_ts, tz=_BJ_TZ)
    dt_bj = datetime.datetime.fromtimestamp(ts, tz=_BJ_TZ)
    if dt_bj.date() == now_bj.date():
        return dt_bj.strftime("%H:%M")
    return dt_bj.strftime("%m-%d %H:%M")


def _lerp_hex(c1: str, c2: str, t: float) -> str:
    """Linearly interpolate between two #RRGGBB colors for smooth visual warning gradients."""
    ratio = max(0.0, min(1.0, float(t)))
    r1, g1, b1 = int(c1[1:3], 16), int(c1[3:5], 16), int(c1[5:7], 16)
    r2, g2, b2 = int(c2[1:3], 16), int(c2[3:5], 16), int(c2[5:7], 16)
    r = int(round(r1 + (r2 - r1) * ratio))
    g = int(round(g1 + (g2 - g1) * ratio))
    b = int(round(b1 + (b2 - b1) * ratio))
    return f"#{r:02X}{g:02X}{b:02X}"


def compute_steps_color(
    steps: int,
    warn_threshold: int,
    alert_threshold: int,
    green_hex: str,
    red_hex: str,
    *,
    light_theme: bool = False,
) -> str:
    """Green below warn (80%), smooth yellow -> orange -> red from 80% to 100%, locked red >= 100%."""
    alert = max(2, int(alert_threshold))
    warn = max(1, min(int(warn_threshold), alert - 1))
    if steps < warn:
        return green_hex
    if steps >= alert:
        return red_hex
    yellow = "#A16207" if light_theme else "#FACC15"
    orange = "#C2410C" if light_theme else "#F59E0B"
    progress = (steps - warn) / float(alert - warn)
    if progress <= 0.5:
        return _lerp_hex(yellow, orange, progress / 0.5)
    return _lerp_hex(orange, red_hex, (progress - 0.5) / 0.5)


# ---------------------------------------------------------------------------
# Single focus resolver (1:1 with rust/crates/monitor-ui/src/focus.rs).
# Capsule bar, speed card and speed / cache / freshness tooltips all read one FocusView.
# Order: pinned > snap.primary_conversation_id > first main conversation > snapshot scalars.
# ---------------------------------------------------------------------------


@dataclass
class FocusView:
    conv: Any = None
    is_pinned: bool = False
    is_pooled: bool = False
    hit_conv_count: int = 0
    speed_conv_count: int = 0
    pooled_uniform_model: Optional[str] = None
    max_consec_miss: int = 0
    model: str = ""
    hit_avg10: Optional[float] = None
    hit_avg10_n: int = 0
    latest_hit_rate: Optional[float] = None
    hit_classification: str = ""
    hit_reason: str = ""
    hit_is_compact: bool = False
    hit_is_revert: bool = False
    tps_avg10: Optional[float] = None
    tps_avg10_n: int = 0
    tps_spread_pct: Optional[float] = None
    tps_regime_shift: bool = False
    latest_tps: Optional[float] = None
    speed_status: str = ""
    slow_tps_th: float = 0.0
    slow_ttft_th: float = 0.0
    ttft: Optional[float] = None
    ttft_avg: Optional[float] = None
    ttft_max: Optional[float] = None
    fresh_conv: Any = None
    freshness_zone: str = ""
    freshness_remaining_sec: Optional[int] = None
    freshness_window_sec: int = 0
    freshness_rescue_sec: int = 0
    freshness_expire_sec: int = 0
    freshness_hit_prob_pct: Optional[int] = None
    freshness_basis: str = ""
    freshness_invalid_reason: str = ""
    consec_miss: int = 0


def _find_conv(snap: Any, cid: str) -> Any:
    if not cid:
        return None
    for c in getattr(snap, "active_conversations", None) or []:
        if getattr(c, "conversation_id", "") == cid:
            return c
    return None


def _has_freshness(c: Any) -> bool:
    return bool(
        getattr(c, "freshness_remaining_sec", None) is not None
        or getattr(c, "freshness_invalid_reason", "")
        or getattr(c, "freshness_zone", "")
    )


def resolve_focus(snap: Any, pinned_cid: Optional[str] = None) -> FocusView:
    """Resolve focus view: unpinned aggregates cache & speed across all active conversations'
    recent 10 steps while freshness ALWAYS picks the most urgent active large-context conversation."""
    convs = list(getattr(snap, "active_conversations", None) or [])
    pinned = _find_conv(snap, pinned_cid or "")
    conv = pinned or _find_conv(snap, str(getattr(snap, "primary_conversation_id", "") or ""))
    if conv is None:
        conv = next((c for c in convs if not getattr(c, "is_subagent", False)), None)
    if conv is None and convs:
        conv = convs[0]
    f = FocusView(
        conv=conv,
        is_pinned=pinned is not None,
        max_consec_miss=int(getattr(snap, "max_consec_miss", 0) or 0),
    )
    if conv is not None:
        steps = getattr(conv, "recent_steps", None) or []
        last = steps[-1] if steps else None
        f.model = str(getattr(conv, "model", "") or "")
        f.hit_avg10 = getattr(conv, "hit_avg10", None)
        f.hit_avg10_n = int(getattr(conv, "hit_avg10_n", 0) or 0)
        f.latest_hit_rate = getattr(conv, "latest_hit_rate", None)
        f.hit_classification = str(getattr(last, "classification", "") or "") if last is not None else ""
        f.hit_reason = str(getattr(conv, "latest_cache_reason", "") or "") or (
            str(getattr(last, "reason", "") or "") if last is not None else ""
        )
        f.hit_is_compact = bool(getattr(last, "is_compact", False)) if last is not None else False
        f.hit_is_revert = bool(getattr(last, "is_revert", False)) if last is not None else False
        f.tps_avg10 = getattr(conv, "tps", None)
        f.tps_avg10_n = int(getattr(conv, "tps_avg10_n", 0) or 0)
        f.tps_spread_pct = getattr(conv, "tps_spread_pct", None)
        f.tps_regime_shift = bool(getattr(conv, "tps_regime_shift", False))
        tps_list = getattr(conv, "recent_tps_list", None) or []
        f.latest_tps = tps_list[-1] if tps_list else None
        f.speed_status = str(getattr(conv, "speed_status", "") or "")
        f.slow_tps_th = float(getattr(conv, "effective_slow_tps_th", 0.0) or 0.0)
        f.slow_ttft_th = float(getattr(conv, "effective_slow_ttft_th", 0.0) or 0.0)
        f.ttft = getattr(conv, "ttft_sec", None)
        f.ttft_avg = getattr(conv, "ttft_avg_sec", None)
        f.ttft_max = getattr(conv, "ttft_max_sec", None)
        if pinned is not None:
            f.hit_conv_count = 1 if f.hit_avg10 is not None else 0
            f.speed_conv_count = 1 if f.tps_avg10 is not None else 0
    else:
        f.model = str(getattr(snap, "active_model", "") or "")
        f.latest_hit_rate = getattr(snap, "primary_hit_rate", None)
        f.hit_avg10 = getattr(snap, "primary_hit_avg10", None)
        if f.hit_avg10 is None:
            f.hit_avg10 = f.latest_hit_rate
        f.hit_avg10_n = int(getattr(snap, "primary_hit_avg10_n", 0) or 0)
        f.hit_classification = str(getattr(snap, "primary_hit_classification", "") or "")
        f.hit_reason = str(getattr(snap, "primary_hit_reason", "") or "")
        f.hit_is_compact = bool(getattr(snap, "primary_hit_is_compact", False))
        f.hit_is_revert = bool(getattr(snap, "primary_hit_is_revert", False))
        f.tps_avg10 = getattr(snap, "primary_tps", None)
        f.tps_avg10_n = int(getattr(snap, "primary_tps_avg10_n", 0) or 0)
        f.speed_status = str(getattr(snap, "primary_speed_status", "") or "")
        f.slow_tps_th = float(getattr(snap, "primary_effective_slow_tps_th", 0.0) or 0.0)
        f.slow_ttft_th = float(getattr(snap, "primary_effective_slow_ttft_th", 0.0) or 0.0)
        f.ttft = getattr(snap, "primary_ttft", None)
        f.ttft_avg = getattr(snap, "primary_ttft_avg", None)
        f.ttft_max = getattr(snap, "primary_ttft_max", None)

    if pinned is None and convs:
        tot_cr = 0
        tot_tok = 0
        tot_hit_steps = 0
        hit_convs = 0
        for c in convs:
            c_cr = 0
            c_tok = 0
            c_n = 0
            for st in getattr(c, "recent_steps", None) or []:
                if getattr(st, "classification", "") == "expected_cold":
                    continue
                cr = max(0, int(getattr(st, "cache_read_tokens", 0) or 0))
                inp = max(0, int(getattr(st, "input_tokens", 0) or 0))
                if cr + inp <= 0:
                    continue
                c_cr += cr
                c_tok += cr + inp
                c_n += 1
            if c_n > 0 and c_tok > 0:
                tot_cr += c_cr
                tot_tok += c_tok
                tot_hit_steps += c_n
                hit_convs += 1
        if tot_tok > 0 and tot_hit_steps > 0:
            f.hit_avg10 = max(0.0, min(100.0, (tot_cr * 100.0) / float(tot_tok)))
            f.hit_avg10_n = tot_hit_steps
            f.hit_conv_count = hit_convs
        else:
            w_sum = 0.0
            w_tot = 0
            hc = 0
            for c in convs:
                hv = getattr(c, "hit_avg10", None)
                if hv is not None:
                    w = max(1, int(getattr(c, "hit_avg10_n", 0) or 0))
                    w_sum += float(hv) * w
                    w_tot += w
                    hc += 1
            if w_tot > 0:
                f.hit_avg10 = max(0.0, min(100.0, w_sum / float(w_tot)))
                f.hit_avg10_n = w_tot
                f.hit_conv_count = hc

        tps_w_sum = 0.0
        tps_w_tot = 0
        slow_w_tot = 0
        spd_convs = 0
        uniform_model: Optional[str] = None
        mixed_models = False
        tps_vals: List[float] = []
        ttft_sum = 0.0
        ttft_cnt = 0
        ttft_max_v: Optional[float] = None
        for c in convs:
            tp = getattr(c, "tps", None)
            if tp is not None and float(tp) > 0.0:
                w = max(1, int(getattr(c, "tps_avg10_n", 0) or 0))
                tps_w_sum += float(tp) * w
                tps_w_tot += w
                if str(getattr(c, "speed_status", "") or "") == "slow":
                    slow_w_tot += w
                spd_convs += 1
                tps_vals.append(float(tp))
                cm = str(getattr(c, "model", "") or "")
                if cm:
                    if uniform_model is None:
                        uniform_model = cm
                    elif uniform_model != cm:
                        mixed_models = True
            added_ttft = False
            for tv in getattr(c, "recent_ttfts", None) or []:
                if tv is not None and float(tv) > 0.0:
                    fv = float(tv)
                    ttft_sum += fv
                    ttft_cnt += 1
                    ttft_max_v = fv if ttft_max_v is None else max(ttft_max_v, fv)
                    added_ttft = True
            if not added_ttft:
                ta = getattr(c, "ttft_avg_sec", None)
                if ta is None:
                    ta = getattr(c, "ttft_sec", None)
                if ta is not None and float(ta) > 0.0:
                    fv = float(ta)
                    ttft_sum += fv
                    ttft_cnt += 1
                    ttft_max_v = fv if ttft_max_v is None else max(ttft_max_v, fv)
        if tps_w_tot > 0:
            f.tps_avg10 = tps_w_sum / float(tps_w_tot)
            f.tps_avg10_n = tps_w_tot
            f.speed_conv_count = spd_convs
            f.pooled_uniform_model = None if mixed_models else uniform_model
            if spd_convs > 1:
                f.speed_status = "slow" if (slow_w_tot * 2 >= tps_w_tot) else "ok"
                f.tps_regime_shift = False
                tps_vals.sort()
                med = tps_vals[len(tps_vals) // 2]
                if med > 0.0:
                    devs = sorted(abs(x - med) for x in tps_vals)
                    f.tps_spread_pct = round((devs[len(devs) // 2] / med) * 100.0, 1)
        if ttft_cnt > 0:
            f.ttft_avg = ttft_sum / float(ttft_cnt)
            f.ttft_max = ttft_max_v
        f.is_pooled = (f.hit_conv_count > 1) or (f.speed_conv_count > 1)

    # Freshness ALWAYS tracks the most urgent active large-context conversation unless explicitly pinned
    fresh = pinned if (pinned is not None and _has_freshness(pinned)) else None
    if fresh is None:
        lst = list(getattr(snap, "large_freshness_list", None) or [])
        key = str(getattr(snap, "min_freshness_conv", "") or "")
        if key:
            fresh = next(
                (c for c in lst if getattr(c, "short_id", "") == key or getattr(c, "conversation_id", "") == key),
                None,
            )
        if fresh is None and lst:
            fresh = lst[0]
    f.fresh_conv = fresh
    if fresh is not None:
        f.freshness_zone = str(getattr(fresh, "freshness_zone", "") or "")
        f.freshness_remaining_sec = getattr(fresh, "freshness_remaining_sec", None)
        f.freshness_window_sec = int(getattr(fresh, "freshness_window_sec", 0) or 0)
        f.freshness_rescue_sec = int(getattr(fresh, "freshness_rescue_sec", 0) or 0)
        f.freshness_expire_sec = int(getattr(fresh, "freshness_expire_sec", 0) or 0)
        f.freshness_hit_prob_pct = getattr(fresh, "freshness_hit_prob_pct", None)
        f.freshness_basis = str(getattr(fresh, "freshness_basis", "") or "")
        f.freshness_invalid_reason = str(getattr(fresh, "freshness_invalid_reason", "") or "")
        f.consec_miss = int(getattr(fresh, "consec_miss", 0) or 0)
    else:
        f.freshness_zone = str(getattr(snap, "min_freshness_zone", "") or "")
        f.freshness_remaining_sec = getattr(snap, "min_freshness_sec", None)
        f.freshness_window_sec = int(getattr(snap, "min_freshness_window_sec", 0) or 0)
        f.freshness_rescue_sec = int(getattr(snap, "min_freshness_rescue_sec", 0) or 0)
        f.freshness_expire_sec = int(getattr(snap, "min_freshness_expire_sec", 0) or 0)
        f.freshness_hit_prob_pct = getattr(snap, "min_freshness_hit_prob_pct", None)
        f.freshness_basis = str(getattr(snap, "min_freshness_basis", "") or "")
        f.freshness_invalid_reason = str(getattr(snap, "min_freshness_invalid_reason", "") or "")
        if f.freshness_invalid_reason:
            f.consec_miss = int(getattr(snap, "max_consec_miss", 0) or 0)
    if not f.freshness_zone and (f.freshness_remaining_sec is not None or f.freshness_invalid_reason):
        rw = int(f.freshness_rescue_sec or 0) or FRESHNESS_RESCUE_WINDOW_SEC
        f.freshness_zone = _compute_freshness_zone(
            f.freshness_remaining_sec,
            f.freshness_invalid_reason,
            rw,
        )
    return f


def focus_cache_tier(f: FocusView) -> str:
    eff_rev = bool(f.hit_is_revert or f.hit_reason == "revert_reset")
    eff_cmp = bool((f.hit_is_compact or f.hit_reason == "compact_reset") and not eff_rev)
    return resolve_cache_visual_tier(f.hit_classification, f.hit_reason, is_compact=eff_cmp, is_revert=eff_rev)


def focus_cache_display(f: FocusView, cold_badge_map: Optional[Dict[str, str]] = None) -> Tuple[str, str]:
    """Return (text, theme color key): active-scope pooled 10-step average unless pinned."""
    if f.hit_avg10 is not None:
        if (not f.is_pinned) and f.hit_conv_count > 1:
            if f.max_consec_miss >= 3:
                col_k = "red"
            elif float(f.hit_avg10) < 85.0 or f.max_consec_miss == 2:
                col_k = "orange"
            else:
                col_k = "green"
            return (f"{float(f.hit_avg10):.1f}%", col_k)
        return (f"{float(f.hit_avg10):.1f}%", focus_cache_tier(f))
    tier = focus_cache_tier(f)
    if f.conv is None and f.latest_hit_rate is None:
        return ("—", "text_secondary")
    eff_rev = bool(f.hit_is_revert or f.hit_reason == "revert_reset")
    fallback = "压缩冷" if tier == "purple" else ("回溯冷" if eff_rev else "冷启")
    badges = dict(_COLD_SHORT_BADGE_FALLBACK)
    if cold_badge_map:
        badges.update(cold_badge_map)
    return (badges.get(f.hit_reason, fallback), "orange" if tier == "green" else tier)


def focus_speed_display(f: FocusView) -> Tuple[str, str]:
    """Return (text, theme color key) for the active-scope pooled 10-step average speed."""
    v = f.tps_avg10
    if v is None:
        return ("— t/s", "text_muted")
    txt = f"{float(v) / 1000.0:.1f}k/s" if float(v) >= 1000 else f"{float(v):.0f} t/s"
    return (txt, "orange" if f.speed_status == "slow" else "cyan")


def focus_speed_card_title(f: FocusView) -> str:
    if f.is_pinned:
        return f"平均速度与首字 · {f.model} (已固定)" if f.model else "平均速度与首字 · 已固定"
    if f.speed_conv_count > 1:
        if f.pooled_uniform_model:
            return f"平均速度与首字 · {f.pooled_uniform_model} (活跃{f.speed_conv_count}对话)"
        return f"平均速度与首字 · 活跃{f.speed_conv_count}对话综合"
    return f"平均速度与首字 · {f.model}" if f.model else "平均速度与首字"


def focus_speed_tooltip_lines(f: FocusView) -> List[str]:
    out: List[str] = []
    if f.tps_avg10 is not None:
        if (not f.is_pinned) and f.speed_conv_count > 1:
            avg = f"活跃范围平均速度({f.speed_conv_count}对话·近10步): {float(f.tps_avg10):.0f} t/s"
        else:
            avg = f"平均速度(近10步): {float(f.tps_avg10):.0f} t/s"
        if f.tps_spread_pct is not None:
            avg += f" ±{float(f.tps_spread_pct):.0f}%"
        if f.tps_avg10_n > 0:
            avg += f"（{f.tps_avg10_n} 样本）"
    else:
        avg = "平均速度(近10步): 暂无有效样本"
    if (f.is_pinned or f.speed_conv_count <= 1) and f.latest_tps is not None:
        avg += f" · 最新一步 {float(f.latest_tps):.0f} t/s"
    out.append(avg)
    if f.tps_regime_shift:
        out.append("近 3 步速度整体换档，均值已只取新档位样本")
    if f.speed_status == "slow":
        out.append(f"最近步速偏慢（分模型慢速线 <{f.slow_tps_th:.0f} t/s）")
    if f.ttft is not None and f.ttft_avg is not None and f.ttft_max is not None:
        out.append(f"首字 TTFT {f.ttft:.1f}s · 近10步均 {f.ttft_avg:.1f}s / 峰 {f.ttft_max:.1f}s")
    elif f.ttft_avg is not None and f.ttft_max is not None:
        out.append(f"首字 TTFT 近10步均 {f.ttft_avg:.1f}s / 峰 {f.ttft_max:.1f}s")
    elif f.ttft is not None:
        out.append(f"首字 TTFT {f.ttft:.1f}s")
    else:
        out.append("首字 TTFT 等待采样")
    return out


def focus_cache_tooltip_line(f: FocusView) -> str:
    if (not f.is_pinned) and f.hit_conv_count > 1 and f.hit_avg10 is not None:
        return f"活跃范围平均命中({f.hit_conv_count}对话 · 近10步共 {f.hit_avg10_n} 步): {float(f.hit_avg10):.1f}%"
    if f.hit_avg10 is not None and f.latest_hit_rate is not None:
        return (
            f"平均命中(近10步可缓存 {f.hit_avg10_n} 步): {float(f.hit_avg10):.1f}% · 最新一步 {float(f.latest_hit_rate):.1f}%"
        )
    if f.hit_avg10 is not None:
        return f"平均命中(近10步): {float(f.hit_avg10):.1f}%"
    return "近10步均为预期冷启（首轮/压缩/闲置回温），暂无可评估命中"


def focus_freshness_bar(f: FocusView) -> Tuple[str, str]:
    """Capsule freshness value (the caller prefixes '保鲜 ') and semantic color key."""
    return format_freshness_bar_value(
        f.freshness_zone,
        f.freshness_remaining_sec,
        f.freshness_hit_prob_pct,
        consec_miss=f.consec_miss,
        invalid_reason=f.freshness_invalid_reason,
    )


def focus_freshness_expire_remaining(f: FocusView) -> Optional[int]:
    if f.freshness_remaining_sec is None:
        return None
    if int(f.freshness_expire_sec or 0) > 0:
        rw = max(0, int(f.freshness_rescue_sec or 0))
    else:
        rw = int(f.freshness_rescue_sec or 0) or FRESHNESS_RESCUE_WINDOW_SEC
    return int(f.freshness_remaining_sec) + max(0, rw)


def focus_freshness_card(f: FocusView) -> Tuple[str, str]:
    return format_freshness_card_main(
        f.freshness_zone,
        f.freshness_remaining_sec,
        focus_freshness_expire_remaining(f),
        f.freshness_hit_prob_pct,
        f.consec_miss,
        invalid_reason=f.freshness_invalid_reason,
    )


def focus_freshness_header(f: FocusView) -> str:
    if f.freshness_expire_sec > 0:
        t_exp: Optional[int] = f.freshness_expire_sec
    elif f.freshness_rescue_sec > 0:
        t_exp = f.freshness_window_sec + f.freshness_rescue_sec
    else:
        t_exp = None
    return format_freshness_card_header(f.freshness_window_sec, t_exp, f.freshness_basis)
