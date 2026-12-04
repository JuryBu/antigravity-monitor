"""Formatting helpers, theme color gradients, and fallback core adapters for the capsule HUD."""

from __future__ import annotations

import datetime
from typing import Dict, Optional, Tuple

from core.log_monitor import format_countdown, parse_iso_timestamp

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
