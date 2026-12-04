"""Formatting utilities, model/threshold resolution, PBtxt title parsing, and Win32 PID/localhost probes."""

from __future__ import annotations

import ctypes
from ctypes import wintypes
import datetime
import math
import os
import re
import unicodedata
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

try:
    from core.account_ledger import normalize_account_tier as _ledger_normalize_account_tier
except ImportError:
    _ledger_normalize_account_tier = None  # type: ignore[assignment]
from core.monitor._compat import facade_attr
from core.monitor.constants import (
    APP_ROOT,
    EMAIL_RE,
    FRESHNESS_RESCUE_WINDOW_SEC,
    MODEL_ENUM_FALLBACK_MAP,
    MODEL_SHORT_MAP,
    T1_CONSEC_MISS_THRESHOLD,
    _CONSEC_INVALID_RE,
    _DURATION_TOKEN_RE,
    _NORM_MODEL_RE,
    _PBTXT_TITLE_RE,
)
from core.monitor.models import ModelSpeedThresholds
from core.sqlite_reader import _compute_clean_step_tps, _max_plausible_tps_for_model

def _clean_model_hint(raw: Any) -> str:
    txt = str(raw or "").strip()
    if not txt or txt == "未知模型":
        return ""
    return txt


def compute_weighted_avg_tps(samples: List[Tuple[Optional[float], Optional[float], int]]) -> Optional[float]:
    """Compute stream-duration weighted average TPS over clean finite samples (single source of truth)."""
    w_out = 0
    w_strm = 0.0
    valid_tpss: List[float] = []
    for tps_val, strm_val, out_val in samples:
        if tps_val is None or isinstance(tps_val, bool):
            continue
        try:
            tf = float(tps_val)
        except (TypeError, ValueError):
            continue
        if not math.isfinite(tf) or tf <= 0.0:
            continue
        valid_tpss.append(tf)
        if strm_val is not None and not isinstance(strm_val, bool) and not isinstance(out_val, bool):
            try:
                sf = float(strm_val)
                oi = int(out_val or 0)
            except (TypeError, ValueError):
                continue
            if math.isfinite(sf) and sf >= 0.5 and oi > 0:
                w_out += oi
                w_strm += sf
    if w_strm >= 0.5 and w_out > 0:
        res = float(w_out) / w_strm
        if math.isfinite(res) and res > 0.0:
            return res
    return (sum(valid_tpss) / len(valid_tpss)) if valid_tpss else None


def resolve_gen_clean_tps(
    gen: Any,
    resolved_model: str = "",
    enum_map: Optional[Dict[str, str]] = None,
) -> Optional[float]:
    """Resolve effective clean single-step TPS using the aligned model & dynamic enum map.

    - Rejects non-finite / non-positive TPS values.
    - Drops burst outliers when an empty/unrecognized DB model_label resolves to a stricter family (e.g. Carbon <= 320).
    - Recovers genuine high-speed streams when an empty/unrecognized DB model_label resolves to a faster family
      (e.g. Hydrogen/Flash <= 650) that was previously filtered solely by the 420 default ceiling.
    """
    if gen is None:
        return None
    raw_tps_obj = getattr(gen, "tps", None)
    raw_tps: Optional[float] = None
    if raw_tps_obj is not None and not isinstance(raw_tps_obj, bool):
        try:
            tf = float(raw_tps_obj)
            if math.isfinite(tf) and tf > 0.0:
                raw_tps = tf
        except (TypeError, ValueError):
            raw_tps = None

    resolved_hint = _clean_model_hint(resolved_model)
    if not resolved_hint:
        return raw_tps
    resolved_norm = resolve_model_label(resolved_hint, enum_map=enum_map) or resolved_hint
    resolved_ceil = _max_plausible_tps_for_model(resolved_norm)
    gen_label = _clean_model_hint(getattr(gen, "model_label", ""))
    gen_ceil = _max_plausible_tps_for_model(gen_label)

    if raw_tps is not None:
        if raw_tps > resolved_ceil:
            return None
        return raw_tps

    if resolved_ceil > gen_ceil:
        out_t = getattr(gen, "output_tokens", 0)
        strm_s = getattr(gen, "streaming_sec", None)
        retry_err = getattr(gen, "retry_error", "")
        recomputed = _compute_clean_step_tps(out_t, strm_s, retry_err, resolved_norm)
        if recomputed is not None and recomputed > gen_ceil:
            return recomputed
    return None


def resolve_latest_same_family_tps(
    points: List[Any],
    enum_map: Optional[Dict[str, str]] = None,
) -> Optional[float]:
    """Return latest finite clean TPS within the trailing model family (no cross-family leakage)."""
    if not points:
        return None
    target_fam = ""
    last_hint = _clean_model_hint(getattr(points[-1], "model", ""))
    if last_hint:
        target_fam = classify_speed_model_family(last_hint, enum_map=enum_map)
    for p in reversed(points):
        p_hint = _clean_model_hint(getattr(p, "model", ""))
        if p_hint:
            p_fam = classify_speed_model_family(p_hint, enum_map=enum_map)
            if not target_fam:
                target_fam = p_fam
            elif p_fam != target_fam:
                break
        tv = getattr(p, "tps", None)
        if tv is not None and not isinstance(tv, bool):
            try:
                tf = float(tv)
                if math.isfinite(tf) and tf > 0.0:
                    return tf
            except (TypeError, ValueError):
                continue
    return None


def _parse_duration_to_sec(raw: str) -> Optional[float]:
    if not raw:
        return None
    total = 0.0
    matched = False
    for num_s, unit in _DURATION_TOKEN_RE.findall(raw):
        matched = True
        val = float(num_s)
        u = unit.lower()
        if u == "h":
            total += val * 3600.0
        elif u == "m":
            total += val * 60.0
        elif u == "s":
            total += val
        elif u == "ms":
            total += val / 1000.0
    return total if matched else None


def _is_light_immune_model(model_name: str) -> bool:
    """Lightweight models (Hydrogen / Flash) are largely immune to flagship T1/T2 throttling and must not whitewash flagship T2."""
    low = (model_name or "").lower()
    return ("hydrogen" in low) or ("flash" in low)


def compute_large_ctx_ttft_allowance(context_tokens: int, max_context_tokens: int = 512000) -> float:
    """Return bounded natural TTFT allowance (0..30s) when approaching the 512K compaction window.

    Calibrated from 6,424 local main-conversation steps: pure-text cached P90 stays flat <=32s
    up to 360K, then climbs sharply to 50.6s (360-420K) and 59.1s (420K+) even at >=200 t/s.
    Hard floor at 300K guarantees zero impact on <300K conversations and 200K-window models.
    """
    ctx = int(context_tokens or 0)
    if ctx < 300_000:
        return 0.0
    cap = int(max_context_tokens or 0)
    eff_ratio = ctx / 512_000.0
    if cap >= 300_000:
        eff_ratio = max(eff_ratio, ctx / float(cap))
    r_start = 300_000.0 / 512_000.0  # 0.5859375
    r_knee = 360_000.0 / 512_000.0   # 0.703125
    r_cap = 480_000.0 / 512_000.0    # 0.9375
    if eff_ratio <= r_start:
        return 0.0
    if eff_ratio <= r_knee:
        val = 10.0 * (eff_ratio - r_start) / (r_knee - r_start)
    else:
        val = 10.0 + 20.0 * min(1.0, (eff_ratio - r_knee) / (r_cap - r_knee))
    return round(min(30.0, max(0.0, val)), 1)


def is_severe_freshness_invalid(reason: str, consec_miss: int = 0) -> bool:
    """Return True only when freshness invalidation reaches T1 severity (consec_miss >= 3)."""
    if int(consec_miss or 0) > 0:
        return int(consec_miss) >= T1_CONSEC_MISS_THRESHOLD
    m = _CONSEC_INVALID_RE.search(reason or "")
    if m:
        try:
            return int(m.group(1)) >= T1_CONSEC_MISS_THRESHOLD
        except ValueError:
            return False
    return False


def _normalize_tier_norm(raw_tier: str) -> str:
    if _ledger_normalize_account_tier is not None:
        return _ledger_normalize_account_tier(raw_tier)
    low = (raw_tier or "").strip().lower()
    if not low:
        return ""
    if "ultra" in low:
        return "ultra"
    if "pro" in low:
        return "pro"
    if "free" in low:
        return "free"
    return ""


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


def _format_freshness_invalid_reason(consec_miss: int, latest_reason: str = "") -> str:
    """Format freshness invalidation banner, distinguishing partial_miss from pure cr=0."""
    if consec_miss >= 2:
        return f"无热缓存 (连掉 {consec_miss} 步)"
    if latest_reason == "partial_miss":
        return "本步部分掉缓存"
    return "本步 cr=0 无热缓存"


def format_media_size(num_bytes: int) -> str:
    b = max(0, int(num_bytes or 0))
    if b >= 1024 * 1024:
        return f"{b / (1024 * 1024):.1f}M"
    if b >= 1024:
        return f"{b / 1024:.0f}K"
    return f"{b}B"


def mask_email(text: str) -> str:
    """Mask every email address in a string (e.g. alice123@example.com -> al***3@example.com)."""
    if not text:
        return ""

    def _repl(match: re.Match[str]) -> str:
        user, domain = match.group(1), match.group(2)
        if "***" in user:
            return match.group(0)
        return f"{_mask_identifier(user)}@{domain}"

    return EMAIL_RE.sub(_repl, text)


def _mask_identifier(ident: str) -> str:
    clean = ident.strip()
    if not clean:
        return ""
    if len(clean) == 1:
        return "*"
    if len(clean) == 2:
        return f"{clean[0]}***"
    if len(clean) == 3:
        return f"{clean[:2]}***"
    return f"{clean[:2]}***{clean[-1]}"


def short_email_label(email: str) -> str:
    """Short masked label for compact HUD display (masks both email & plain usernames)."""
    if not email or not email.strip():
        return "离线"
    masked = mask_email(email.strip())
    if "@" in masked:
        return masked.split("@", 1)[0]
    return _mask_identifier(masked) or "离线"


def resolve_model_label(raw: str, enum_map: Optional[Dict[str, str]] = None) -> str:
    """Resolve protobuf model_enum (e.g. MODEL_PLACEHOLDER_M535) to a readable label if known."""
    clean = (raw or "").strip()
    if not clean:
        return ""
    up = clean.upper()
    if enum_map and up in enum_map:
        return enum_map[up]
    if up in MODEL_ENUM_FALLBACK_MAP:
        return MODEL_ENUM_FALLBACK_MAP[up]
    return clean


def normalize_model_compare_key(
    raw: str,
    enum_map: Optional[Dict[str, str]] = None,
) -> str:
    """将枚举/显示名/slug 归一为统一小写比较键（空串返 ""），防同模型不同写法误判切模。"""
    resolved = resolve_model_label(raw, enum_map=enum_map)
    if not resolved:
        return ""
    norm = _NORM_MODEL_RE.sub("-", resolved.strip().lower()).strip("-")
    if "hydrogen-tiered-" in norm:
        norm = norm.replace("hydrogen-tiered-", "hydrogen-")
    return norm


def classify_speed_model_family(
    model_name: str,
    enum_map: Optional[Dict[str, str]] = None,
) -> str:
    low = resolve_model_label(model_name, enum_map=enum_map).lower() if model_name else ""
    if not low:
        return "default"
    if "carbon" in low:
        return "carbon"
    if "neon" in low or "argon" in low:
        return "neon"
    if "hydrogen" in low or "flash" in low:
        return "light"
    if any(k in low for k in ("claude", "opus", "sonnet", "fable", "gpt")):
        return "3p"
    return "default"


def resolve_model_speed_thresholds(
    model_name: str,
    cfg_slow_tps: float = 40.0,
    cfg_slow_ttft: float = 45.0,
    enum_map: Optional[Dict[str, str]] = None,
) -> ModelSpeedThresholds:
    fam = classify_speed_model_family(model_name, enum_map=enum_map)
    c_tps = max(5.0, float(cfg_slow_tps or 40.0))
    c_ttft = max(10.0, float(cfg_slow_ttft or 45.0))
    if fam == "carbon":
        s_tps = max(25.0, round(c_tps * 0.875, 2))
        s_ttft = max(55.0, round(c_ttft * (60.0 / 45.0), 2))
        fs_tps = max(70.0, round(s_tps * 2.0, 2))
        base_deg, base_ok, base_spk, base_ext = 60.0, 40.0, 75.0, 180.0
    elif fam == "light":
        s_tps = max(60.0, round(c_tps * 1.75, 2))
        s_ttft = min(c_ttft, max(25.0, round(c_ttft * (35.0 / 45.0), 2)))
        fs_tps = max(120.0, round(s_tps * 1.8, 2))
        base_deg, base_ok, base_spk, base_ext = 35.0, 25.0, 50.0, 120.0
    elif fam == "3p":
        s_tps = max(20.0, round(c_tps * 0.625, 2))
        s_ttft = c_ttft
        fs_tps = max(55.0, round(s_tps * 2.0, 2))
        base_deg, base_ok, base_spk, base_ext = 45.0, 30.0, 60.0, 150.0
    else:  # "neon" | "default"
        s_tps = c_tps
        s_ttft = c_ttft
        fs_tps = max(80.0, round(s_tps * 2.0, 2))
        base_deg, base_ok, base_spk, base_ext = 45.0, 30.0, 60.0, 150.0

    scale = c_ttft / 45.0

    def _clamp_t2(val: float) -> float:
        return round(max(20.0, min(300.0, val)), 2)

    extreme = _clamp_t2(base_ext * scale)
    spike = _clamp_t2(base_spk * scale)
    deg_med = _clamp_t2(base_deg * scale)
    ok_med = _clamp_t2(base_ok * scale)
    # 强制严格保序 ok_med < deg_med < spike < extreme（同时保持在 [20, 300] 区间内）
    if spike >= extreme:
        spike = round(extreme - 15.0, 2)
    if deg_med >= spike:
        deg_med = round(spike - 10.0, 2)
    if ok_med >= deg_med:
        ok_med = round(deg_med - 5.0, 2)
    if ok_med < 20.0:
        ok_med = 20.0
    if deg_med <= ok_med:
        deg_med = round(ok_med + 5.0, 2)
    if spike <= deg_med:
        spike = round(deg_med + 10.0, 2)
    if extreme <= spike:
        extreme = round(spike + 15.0, 2)

    return ModelSpeedThresholds(
        family=fam,
        slow_tps=s_tps,
        slow_ttft=s_ttft,
        full_speed_tps=fs_tps,
        t2_deg_median=deg_med,
        t2_healthy_median=ok_med,
        t2_latest_spike=spike,
        t2_extreme_spike=extreme,
    )


def resolve_model_freshness_window_sec(
    model_name: str,
    base_window_sec: int = 210,
) -> int:
    """按真机实测缓存衰减率返回分模型安全保鲜窗（Carbon 180s / Neon&3P 240s / Hydrogen&默认 210s）。"""
    base = max(60, min(900, int(base_window_sec or 210)))
    fam = classify_speed_model_family(model_name)
    if fam == "carbon":
        val = int(round(base * (180.0 / 210.0)))
    elif fam in ("neon", "3p"):
        val = int(round(base * (240.0 / 210.0)))
    else:
        val = base
    return max(60, min(900, val))


def _compute_freshness_zone(
    remaining_sec: Optional[int],
    invalid_reason: str = "",
    rescue_window_sec: int = FRESHNESS_RESCUE_WINDOW_SEC,
) -> str:
    if invalid_reason:
        return "invalid"
    if remaining_sec is None:
        return ""
    rem = int(remaining_sec)
    rescue_w = max(1, int(rescue_window_sec or FRESHNESS_RESCUE_WINDOW_SEC))
    if rem > 60:
        return "safe"
    if rem > 0:
        return "warn"
    if rem >= -rescue_w:
        return "rescue"
    return "expired"


def resolve_tier_display(tier_id: str) -> Tuple[str, str]:
    """严格解析 userTier.id -> (tier_label, tier_short)。"""
    low = (tier_id or "").strip().lower()
    if not low:
        return ("", "")
    if "ultra" in low:
        return ("Ultra", "[U]")
    if "pro" in low:
        return ("Pro", "[P]")
    if "free" in low:
        return ("Free", "[F]")
    return ("", "")


def format_model_name(raw: str, enum_map: Optional[Dict[str, str]] = None) -> str:
    resolved = resolve_model_label(raw, enum_map=enum_map)
    if not resolved:
        return "未知模型"
    low = resolved.strip().lower()
    norm = _NORM_MODEL_RE.sub("-", low).strip("-")
    for prefix, short in MODEL_SHORT_MAP:
        if prefix in low or prefix in norm:
            return short
    if len(resolved) > 18:
        return resolved[:17] + "…"
    return resolved


def format_tokens(count: int) -> str:
    if count >= 1_000_000:
        return f"{count / 1_000_000:.2f}M"
    if count >= 1_000:
        return f"{count / 1_000:.1f}K"
    return str(count)


def format_delta_tokens(delta: int) -> str:
    if delta == 0:
        return "+0"
    sign = "+" if delta > 0 else "-"
    mag = abs(delta)
    if mag >= 1_000_000:
        return f"{sign}{mag / 1_000_000:.2f}M"
    if mag >= 1_000:
        return f"{sign}{mag / 1_000:.1f}K"
    return f"{sign}{mag}"


def _epoch_to_iso_utc(ts: float) -> str:
    return datetime.datetime.fromtimestamp(ts, tz=datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _epoch_to_iso_local(ts: float) -> str:
    return datetime.datetime.fromtimestamp(ts).astimezone().isoformat(timespec="seconds")


def _normalize_reset_time(raw: Any) -> Optional[str]:
    if raw is None:
        return None
    if isinstance(raw, (int, float)):
        val = float(raw)
        if val <= 0:
            return None
        sec = val / 1000.0 if val > 1e11 else val
        try:
            return _epoch_to_iso_utc(sec)
        except (OSError, OverflowError, ValueError):
            return None
    text = str(raw).strip()
    if not text:
        return None
    if text.isdigit():
        return _normalize_reset_time(float(text))
    return text


def format_countdown(seconds: Optional[int]) -> str:
    if seconds is None:
        return "闲置"
    if seconds <= 0:
        return "已过期"
    mins, secs = divmod(int(seconds), 60)
    return f"{mins}:{secs:02d}"


def format_freshness_status(
    remaining_sec: Optional[int],
    invalid_reason: str = "",
    rescue_window_sec: int = FRESHNESS_RESCUE_WINDOW_SEC,
    compact: bool = False,
) -> Tuple[str, str]:
    """返回 (大白话短文案, 语义色键 'green'|'orange'|'red'|'muted')。"""
    if invalid_reason:
        color = "red" if is_severe_freshness_invalid(invalid_reason) else "orange"
        return ("已失效" if compact else invalid_reason, color)
    if remaining_sec is None:
        return ("闲置", "muted")
    rem = int(remaining_sec)
    rescue_w = max(1, int(rescue_window_sec or FRESHNESS_RESCUE_WINDOW_SEC))
    if rem > 60:
        return (f"剩 {format_countdown(rem)}", "green")
    if rem > 0:
        return (
            f"快冷 {format_countdown(rem)}" if compact else f"即将冷却 剩 {format_countdown(rem)}",
            "orange",
        )
    if rem >= -rescue_w:
        rescue_left = max(0, rescue_w + rem)
        left_str = format_countdown(rescue_left) if rescue_left > 0 else "0:00"
        return (
            f"抢救 {left_str}" if compact else f"临界抢救 剩 {left_str}",
            "red",
        )
    return ("已冷却", "orange")


def truncate_display_width(text: str, max_cols: int = 18) -> str:
    """Truncate text by terminal/UI visual columns (CJK wide chars count as 2, ASCII as 1)."""
    clean = " ".join((text or "").split())
    if not clean or max_cols <= 2:
        return clean
    cols = 0
    out: List[str] = []
    for ch in clean:
        w = 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1
        if cols + w > max_cols:
            while out and cols + 1 > max_cols:
                rem = out.pop()
                cols -= 2 if unicodedata.east_asian_width(rem) in ("W", "F") else 1
            return "".join(out).rstrip() + "…"
        out.append(ch)
        cols += w
    return clean


def parse_iso_timestamp(raw: str) -> Optional[float]:
    if not raw:
        return None
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        dt = datetime.datetime.fromisoformat(text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=datetime.datetime.now().astimezone().tzinfo)
    return dt.timestamp()


def format_relative_age(seconds: float) -> str:
    sec = max(0, int(round(seconds)))
    if sec < 60:
        return f"{sec}秒前"
    if sec < 3600:
        return f"{sec // 60}分钟前"
    if sec < 86400:
        hrs = sec // 3600
        mins = (sec % 3600) // 60
        return f"{hrs}小时{mins}分前" if mins > 0 else f"{hrs}小时前"
    days = sec // 86400
    hrs = (sec % 86400) // 3600
    return f"{days}天{hrs}小时前" if hrs > 0 else f"{days}天前"


def default_antigravity_paths() -> Dict[str, Path]:
    home = Path.home()
    appdata = Path(os.environ.get("APPDATA", str(home / "AppData" / "Roaming")))
    return {
        "brain_dir": home / ".gemini" / "antigravity" / "brain",
        "conversations_dir": home / ".gemini" / "antigravity" / "conversations",
        "annotations_dir": home / ".gemini" / "antigravity" / "annotations",
        "summaries_db_path": home / ".gemini" / "antigravity" / "conversation_summaries.db",
        "daemon_dir": home / ".gemini" / "antigravity" / "daemon",
        "ls_log_path": appdata / "Antigravity" / "logs" / "language_server.log",
        "cockpit_quota_db": home / ".antigravity_cockpit" / "platform-quota-history-v1.sqlite",
        "cockpit_logs_dir": home / ".antigravity_cockpit" / "logs",
        "ledger_path": APP_ROOT / "account_ledger.json",
        "diag_log_path": APP_ROOT / "logs" / "monitor_diag.log",
        "vscdb_path": appdata / "Antigravity" / "User" / "globalStorage" / "state.vscdb",
        "global_rules_path": home / ".gemini" / "GEMINI.md",
    }


def parse_pbtxt_title(raw: bytes) -> str:
    """Decode `title:"..."` from Antigravity annotations/*.pbtxt (UTF-8 & protobuf text escapes)."""
    m = _PBTXT_TITLE_RE.search(raw)
    if not m:
        return ""
    body = m.group(1)
    out = bytearray()
    i = 0
    n = len(body)
    while i < n:
        ch = body[i]
        if ch == 0x5C and i + 1 < n:  # backslash escape
            nxt = body[i + 1]
            if 0x30 <= nxt <= 0x37:  # octal \ooo (1-3 digits)
                j = i + 1
                while j < n and j < i + 4 and 0x30 <= body[j] <= 0x37:
                    j += 1
                out.append(int(body[i + 1 : j], 8) & 0xFF)
                i = j
                continue
            if nxt in (0x78, 0x58) and i + 3 < n:  # hex \xHH
                try:
                    out.append(int(body[i + 2 : i + 4], 16) & 0xFF)
                    i += 4
                    continue
                except ValueError:
                    pass
            esc_map = {
                ord('"'): ord('"'),
                ord("'"): ord("'"),
                ord("\\"): ord("\\"),
                ord("n"): ord(" "),
                ord("r"): ord(" "),
                ord("t"): ord(" "),
            }
            out.append(esc_map.get(nxt, nxt))
            i += 2
        else:
            out.append(ch)
            i += 1
    return " ".join(out.decode("utf-8", errors="ignore").split()).strip()


def _build_localhost_opener() -> urllib.request.OpenerDirector:
    """Build a minimal OpenerDirector pinned to direct localhost HTTP (zero proxy, no redirects/file/ftp)."""
    opener = urllib.request.OpenerDirector()
    opener.add_handler(urllib.request.ProxyHandler({}))
    opener.add_handler(urllib.request.HTTPHandler())
    opener.add_handler(urllib.request.HTTPErrorProcessor())
    opener.add_handler(urllib.request.HTTPDefaultErrorHandler())
    return opener


_LOCALHOST_OPENER: urllib.request.OpenerDirector = _build_localhost_opener()


def _open_localhost_url(req: urllib.request.Request, timeout: float):
    """Open an HTTP request strictly targeting localhost/127.0.0.1, bypassing all proxies & redirects."""
    url = req.full_url if isinstance(req, urllib.request.Request) else str(req)
    parsed = urllib.parse.urlsplit(url)
    scheme = (parsed.scheme or "").lower()
    host = (parsed.hostname or "").lower()
    if scheme != "http" or host not in ("127.0.0.1", "localhost") or parsed.username or parsed.password:
        raise ValueError(f"Refused non-localhost HTTP request: scheme={scheme!r}, host={host!r}")
    resp = _LOCALHOST_OPENER.open(req, timeout=timeout)
    if resp is None:
        raise urllib.error.URLError("Localhost opener returned no response")
    return resp


_KERNEL32_LIVENESS: Optional[ctypes.WinDLL] = None


def _get_kernel32() -> ctypes.WinDLL:
    global _KERNEL32_LIVENESS
    if _KERNEL32_LIVENESS is None:
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        k32.OpenProcess.restype = wintypes.HANDLE
        k32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
        k32.GetExitCodeProcess.restype = wintypes.BOOL
        k32.CloseHandle.argtypes = [wintypes.HANDLE]
        k32.CloseHandle.restype = wintypes.BOOL
        k32.QueryFullProcessImageNameW.argtypes = [
            wintypes.HANDLE,
            wintypes.DWORD,
            wintypes.LPWSTR,
            ctypes.POINTER(wintypes.DWORD),
        ]
        k32.QueryFullProcessImageNameW.restype = wintypes.BOOL
        k32.GetProcessTimes.argtypes = [
            wintypes.HANDLE,
            ctypes.POINTER(wintypes.FILETIME),
            ctypes.POINTER(wintypes.FILETIME),
            ctypes.POINTER(wintypes.FILETIME),
            ctypes.POINTER(wintypes.FILETIME),
        ]
        k32.GetProcessTimes.restype = wintypes.BOOL
        _KERNEL32_LIVENESS = k32
    return _KERNEL32_LIVENESS


def _is_windows_pid_alive(pid: int) -> bool:
    """Zero-subprocess PID liveness check with proper 64-bit Win32 HANDLE signatures."""
    if pid <= 0:
        return False
    if os.name != "nt":
        try:
            os.kill(pid, 0)
            return True
        except OSError:
            return False
    try:
        kernel32 = _get_kernel32()
        PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
        STILL_ACTIVE = 259
        handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, int(pid))
        if not handle:
            return False
        try:
            code = wintypes.DWORD()
            if kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                return code.value == STILL_ACTIVE
            return True
        finally:
            kernel32.CloseHandle(handle)
    except Exception:
        return False


def _inspect_windows_pid(pid: int) -> Tuple[bool, str, int]:
    """Single-handle zero-subprocess Win32 inspection: returns (alive, exe_basename_lower, creation_ft)."""
    if pid <= 0:
        return False, "", 0
    if os.name != "nt":
        return _is_windows_pid_alive(pid), "", 0
    try:
        kernel32 = _get_kernel32()
        PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
        STILL_ACTIVE = 259
        handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, int(pid))
        if not handle:
            return False, "", 0
        try:
            code = wintypes.DWORD()
            if kernel32.GetExitCodeProcess(handle, ctypes.byref(code)) and code.value != STILL_ACTIVE:
                return False, "", 0
            ct = wintypes.FILETIME()
            et = wintypes.FILETIME()
            kt = wintypes.FILETIME()
            ut = wintypes.FILETIME()
            creation_ft = 0
            if kernel32.GetProcessTimes(
                handle,
                ctypes.byref(ct),
                ctypes.byref(et),
                ctypes.byref(kt),
                ctypes.byref(ut),
            ):
                creation_ft = (int(ct.dwHighDateTime) << 32) | int(ct.dwLowDateTime)
            exe_name = ""
            buf_len = wintypes.DWORD(1024)
            buf = ctypes.create_unicode_buffer(1024)
            if kernel32.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(buf_len)):
                exe_name = os.path.basename(buf.value).lower()
            return True, exe_name, creation_ft
        finally:
            kernel32.CloseHandle(handle)
    except Exception:
        return False, "", 0


def _get_windows_pid_creation_ft(pid: int) -> int:
    """Return Win32 process creation FILETIME (64-bit int) or 0 if unavailable/non-Windows."""
    if os.name != "nt" or pid <= 0:
        return 0
    alive, _exe, cft = _inspect_windows_pid(pid)
    return cft if alive else 0


def _is_hub_language_server_pid(
    pid: int,
    expected_active_pid: int = 0,
    expected_creation_ft: int = 0,
) -> bool:
    """Verify an alive Hub PID is genuinely Antigravity's language_server (immune to Windows PID reuse).

    Uses OpenProcess(0x1000) + QueryFullProcessImageNameW + GetProcessTimes on a single handle.
    On non-Windows or when image name cannot be queried, conservatively allows only expected_active_pid
    (with matching creation_ft when known).
    """
    if pid <= 0:
        return False
    if os.name != "nt":
        if not _is_windows_pid_alive(pid):
            return False
        return bool(expected_active_pid > 0 and pid == expected_active_pid)
    alive, exe_name, creation_ft = _inspect_windows_pid(pid)
    if not alive:
        return False
    if exe_name and ("language_server" in exe_name or exe_name in ("antigravity.exe", "antigravity")):
        return True
    if expected_active_pid > 0 and pid == expected_active_pid:
        if expected_creation_ft > 0:
            return creation_ft > 0 and creation_ft == expected_creation_ft
        return not exe_name
    return False
