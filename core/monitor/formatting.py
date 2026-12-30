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
from typing import Any, Dict, List, NamedTuple, Optional, Sequence, Tuple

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


# ---------------------------------------------------------------------------
# Robust recent-window average speed (single source of truth for "平均速度").
# 1:1 with rust/crates/monitor-core/src/formatting.rs::compute_robust_avg_tps;
# golden vectors in tests/fixtures/tps_robust_golden.json.
# ---------------------------------------------------------------------------

ROBUST_TPS_WINDOW_STEPS = 10
ROBUST_TPS_LOOKBACK_STEPS = 20
_ROBUST_TPS_MIN_STRONG = 3
_RT_CAP = 32
_RT_STRONG_MIN_OUT = 64
_RT_STRONG_MIN_STRM = 1.0
_RT_WEAK_MIN_OUT = 30
_RT_WEAK_MIN_STRM = 0.5
_RT_BURST_RATIO = 1.6
_RT_BURST_MAX_STRM = 2.5
_RT_STALL_RATIO = 0.4
_RT_STALL_MAX_OUT = 200
_RT_SHIFT_LOW = 0.75
_RT_SHIFT_HIGH = 1.33
_RT_WEIGHT_CAP_RATIO = 3.0


class RobustTpsStats(NamedTuple):
    """Result of the robust speed estimators (mirrors Rust `RobustTpsStats`)."""

    value: Optional[float] = None
    samples: int = 0
    spread_pct: Optional[float] = None
    regime_shift: bool = False
    weak: bool = False


def _rt_max_tps(family_max_tps: Optional[float]) -> float:
    try:
        fm = float(family_max_tps or 0.0)
    except (TypeError, ValueError):
        fm = 0.0
    return fm if (math.isfinite(fm) and fm > 0.0) else math.inf


def _rt_eligible(sample: Any, max_tps: float, min_out: int, min_strm: float) -> Optional[Tuple[float, float, int]]:
    """Accept `(tps, streaming_sec, output_tokens)` tuples or objects exposing those attributes."""
    if isinstance(sample, (tuple, list)):
        if len(sample) < 3:
            return None
        tps, strm, out = sample[0], sample[1], sample[2]
    else:
        tps = getattr(sample, "tps", None)
        strm = getattr(sample, "streaming_sec", None)
        out = getattr(sample, "output_tokens", 0)
    if tps is None or strm is None or isinstance(tps, bool) or isinstance(strm, bool) or isinstance(out, bool):
        return None
    try:
        tf = float(tps)
        sf = float(strm)
        oi = int(out or 0)
    except (TypeError, ValueError):
        return None
    if (
        not math.isfinite(tf)
        or tf <= 0.0
        or tf > max_tps
        or not math.isfinite(sf)
        or sf < min_strm
        or oi < min_out
    ):
        return None
    return (tf, sf, oi)


def _rt_median(vals: List[float]) -> float:
    v = sorted(vals)
    n = len(v)
    if n == 0:
        return 0.0
    if n % 2 == 1:
        return v[n // 2]
    return (v[n // 2 - 1] + v[n // 2]) * 0.5


def _rt_is_outlier(slot: Tuple[float, float, int], median_tps: float) -> bool:
    tps, strm, out = slot
    burst = tps > _RT_BURST_RATIO * median_tps and strm < _RT_BURST_MAX_STRM
    stall = tps < _RT_STALL_RATIO * median_tps and out < _RT_STALL_MAX_OUT
    return burst or stall


def _rt_collect_tail(
    samples: Sequence[Any],
    span: int,
    limit: int,
    max_tps: float,
    min_out: int,
    min_strm: float,
) -> List[Tuple[float, float, int]]:
    start = max(0, len(samples) - span)
    limit = min(limit, _RT_CAP)
    picked: List[Tuple[float, float, int]] = []
    for s in reversed(samples[start:]):
        if len(picked) >= limit:
            break
        slot = _rt_eligible(s, max_tps, min_out, min_strm)
        if slot is not None:
            picked.append(slot)
    picked.reverse()
    return picked


def _rt_estimate(slots: List[Tuple[float, float, int]], allow_regime: bool, weak: bool) -> RobustTpsStats:
    if not slots:
        return RobustTpsStats()
    cur = list(slots)

    # 1. Regime shift (checked BEFORE outlier pruning so a genuine 3-step fast/slow regime is not
    # misclassified as 3 independent bursts): latest 3 samples sit on one side of the older median
    # AND are internally consistent (max/min <= 2.0).
    regime_shift = False
    n = len(cur)
    if allow_regime and n >= 6:
        m_old = _rt_median([s[0] for s in cur[: n - 3]])
        lo = _RT_SHIFT_LOW * m_old
        hi = _RT_SHIFT_HIGH * m_old
        tail = cur[n - 3 :]
        all_low = all(s[0] < lo for s in tail)
        all_high = all(s[0] > hi for s in tail)
        t_min = min(s[0] for s in tail)
        t_max = max(s[0] for s in tail)
        tail_consistent = t_min > 0.0 and (t_max / t_min) <= 2.0
        if (all_low or all_high) and tail_consistent:
            start = n - 3
            while start > 0:
                t = cur[start - 1][0]
                if (all_low and t < lo) or (all_high and t > hi):
                    start -= 1
                else:
                    break
            cur = cur[start:]
            regime_shift = True

    # 2. Relative burst / stall guard.
    if len(cur) >= 4:
        m = _rt_median([s[0] for s in cur])
        kept = [s for s in cur if not _rt_is_outlier(s, m)]
        if len(kept) >= 2:
            cur = kept

    # 3. Trim one fastest (latest on ties) and one slowest (earliest on ties).
    n = len(cur)
    if n >= 6:
        imin = 0
        imax = 0
        for i in range(1, n):
            if cur[i][0] < cur[imin][0]:
                imin = i
            if cur[i][0] >= cur[imax][0]:
                imax = i
        cur = [s for i, s in enumerate(cur) if i != imin and i != imax]

    # 4. Duration-weighted mean with weight capped at 3x the median duration.
    n = len(cur)
    med_strm = _rt_median([s[1] for s in cur])
    cap = _RT_WEIGHT_CAP_RATIO * med_strm
    sw = 0.0
    swt = 0.0
    for tps, strm, _out in cur:
        w = min(strm, cap)
        sw += w
        swt += w * tps
    value: Optional[float] = None
    if sw > 0.0:
        v = swt / sw
        if math.isfinite(v) and v > 0.0:
            value = v

    spread_pct: Optional[float] = None
    if n >= 3:
        med_t = _rt_median([s[0] for s in cur])
        mad = _rt_median([abs(s[0] - med_t) for s in cur])
        if med_t > 0.0:
            spread_pct = mad / med_t * 100.0

    return RobustTpsStats(value=value, samples=n, spread_pct=spread_pct, regime_shift=regime_shift, weak=weak)


def compute_robust_avg_tps(samples: Sequence[Any], family_max_tps: Optional[float] = 0.0) -> RobustTpsStats:
    """Low-variance recent average speed over the trailing 10 steps (chronological, one entry per step).

    Strong samples need >= 64 output tokens and >= 1.0s streaming; the window extends to 20 steps only
    when fewer than 3 strong samples exist; weak 30 tok / 0.5s samples are a last resort (weak=True).
    """
    max_tps = _rt_max_tps(family_max_tps)
    win = ROBUST_TPS_WINDOW_STEPS
    seq = list(samples or [])
    slots = _rt_collect_tail(seq, win, win, max_tps, _RT_STRONG_MIN_OUT, _RT_STRONG_MIN_STRM)
    if len(slots) < _ROBUST_TPS_MIN_STRONG:
        ext = _rt_collect_tail(seq, ROBUST_TPS_LOOKBACK_STEPS, win, max_tps, _RT_STRONG_MIN_OUT, _RT_STRONG_MIN_STRM)
        if len(ext) > len(slots):
            slots = ext
    weak = False
    if not slots:
        slots = _rt_collect_tail(seq, ROBUST_TPS_LOOKBACK_STEPS, win, max_tps, _RT_WEAK_MIN_OUT, _RT_WEAK_MIN_STRM)
        weak = bool(slots)
    return _rt_estimate(slots, True, weak)


def compute_scope_avg_tps(samples: Sequence[Any], family_max_tps: Optional[float] = 0.0) -> RobustTpsStats:
    """Scope-wide average speed (detail ranges, pooled per-model rows) without regime truncation."""
    max_tps = _rt_max_tps(family_max_tps)
    seq = list(samples or [])
    slots = [x for x in (_rt_eligible(s, max_tps, _RT_STRONG_MIN_OUT, _RT_STRONG_MIN_STRM) for s in seq) if x is not None]
    weak = False
    if not slots:
        slots = [x for x in (_rt_eligible(s, max_tps, _RT_WEAK_MIN_OUT, _RT_WEAK_MIN_STRM) for s in seq) if x is not None]
        weak = bool(slots)
    return _rt_estimate(slots, False, weak)


def compute_cacheable_hit_avg(steps: Sequence[Any]) -> Tuple[Optional[float], int]:
    """Token-weighted hit % over cacheable steps only (hit + abnormal_miss); expected-cold steps excluded.

    Returns (pct, cacheable_step_count); pct is None when no cacheable step exists.
    """
    cr_sum = 0
    tot_sum = 0
    n = 0
    for s in steps or []:
        cls = getattr(s, "classification", "")
        if cls not in ("hit", "abnormal_miss"):
            continue
        n += 1
        cr = max(0, int(getattr(s, "cache_read_tokens", 0) or 0))
        tot = int(getattr(s, "total_tokens", 0) or 0)
        if tot <= 0:
            tot = cr + max(0, int(getattr(s, "input_tokens", 0) or 0))
        cr_sum += cr
        tot_sum += max(0, tot)
    if n == 0 or tot_sum <= 0:
        return (None, n)
    pct = max(0.0, min(100.0, float(cr_sum) / float(tot_sum) * 100.0))
    return (pct, n)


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
    """Lightweight models (Hydrogen / Flash / Helium) are largely immune to flagship T1/T2 throttling and must not whitewash flagship T2."""
    low = (model_name or "").lower()
    return ("hydrogen" in low) or ("flash" in low) or ("helium" in low)


def is_step_discount_light_model(model_name: str) -> bool:
    """Models counted at the discounted 0.75x weight in the adaptive step limit (Helium stays 1.0x)."""
    low = (model_name or "").lower()
    return ("hydrogen" in low) or ("flash" in low)


_is_step_discount_light_model = is_step_discount_light_model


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


MEDIA_CAT_IMAGE = 0
MEDIA_CAT_VIDEO = 1
MEDIA_CAT_AUDIO = 2
MEDIA_CAT_DOC = 3

_IMAGE_EXTS = frozenset({"png", "jpg", "jpeg", "webp", "gif", "bmp", "heic", "heif", "avif", "svg", "ico", "tif", "tiff"})
_VIDEO_EXTS = frozenset({"mp4", "webm", "mov", "mkv", "avi", "m4v", "flv", "wmv", "ts"})
_AUDIO_EXTS = frozenset({"mp3", "wav", "m4a", "aac", "ogg", "opus", "flac", "wma", "amr"})
_DOC_EXTS = frozenset({"pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "odp", "ods"})


def classify_media_category(mime_type: str, uri: str) -> int:
    """Classify a media attachment into Image/Video/Audio/Doc using MIME first, extension fallback."""
    m = str(mime_type or "").strip().lower()
    if m.startswith("image/"):
        return MEDIA_CAT_IMAGE
    if m.startswith("video/"):
        return MEDIA_CAT_VIDEO
    if m.startswith("audio/"):
        return MEDIA_CAT_AUDIO
    if m == "application/pdf" or any(k in m for k in ("document", "spreadsheet", "presentation", "msword")):
        return MEDIA_CAT_DOC
    clean_u = str(uri or "").split("?", 1)[0].split("#", 1)[0].strip()
    if "." in clean_u:
        ext = clean_u.rsplit(".", 1)[1].lower()
        if ext in _IMAGE_EXTS:
            return MEDIA_CAT_IMAGE
        if ext in _VIDEO_EXTS:
            return MEDIA_CAT_VIDEO
        if ext in _AUDIO_EXTS:
            return MEDIA_CAT_AUDIO
        if ext in _DOC_EXTS:
            return MEDIA_CAT_DOC
    return MEDIA_CAT_DOC


def format_media_size(num_bytes: int) -> str:
    b = max(0, int(num_bytes or 0))
    if b >= 1024 * 1024:
        return f"{b / (1024 * 1024):.1f}M"
    if b >= 1024:
        return f"{b / 1024:.0f}K"
    return f"{b}B"


def format_media_tag(
    count: int,
    images: int = 0,
    videos: int = 0,
    audios: int = 0,
    docs: int = 0,
    num_bytes: int = 0,
) -> str:
    """Format compact multimodal tag distinguishing image/video/audio/doc (1:1 with Rust)."""
    c = int(count or 0)
    if c <= 0:
        return ""
    parts: List[str] = []
    if int(images or 0) > 0:
        parts.append(f"图{int(images)}")
    if int(videos or 0) > 0:
        parts.append(f"视{int(videos)}")
    if int(audios or 0) > 0:
        parts.append(f"音{int(audios)}")
    if int(docs or 0) > 0:
        parts.append(f"文档{int(docs)}")
    label = "·".join(parts) if parts else f"附件{c}"
    return f"{label}({format_media_size(num_bytes)})"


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


_WIN_USERS_PATH_RE = re.compile(
    r"([A-Za-z]:[\\/](?:Users|Documents and Settings)[\\/])([^\\/\s'\"\)\],;]+)",
    re.IGNORECASE,
)


def sanitize_local_paths(text: str) -> str:
    """Mask emails, OS usernames, and absolute home/profile paths across any Windows drive letter."""
    if not text:
        return ""
    s = mask_email(str(text))
    for env_k, token in (
        ("LOCALAPPDATA", "%LOCALAPPDATA%"),
        ("APPDATA", "%APPDATA%"),
        ("USERPROFILE", "%USERPROFILE%"),
        ("TEMP", "%TEMP%"),
    ):
        val = (os.environ.get(env_k) or "").strip()
        if len(val) >= 4:
            for pat in (val, val.replace("\\", "/")):
                s = re.sub(re.escape(pat), lambda _m, tok=token: tok, s, flags=re.IGNORECASE)
    return _WIN_USERS_PATH_RE.sub(r"\1***", s)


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
    # Canonical form drops the `4-` generation tag (GetUserStatus labels omit it).
    for fam in ("neon", "carbon", "hydrogen", "helium", "argon"):
        src = f"gemini-4-{fam}"
        if src in norm:
            norm = norm.replace(src, f"gemini-{fam}")
    if "hydrogen-tiered-" in norm:
        norm = norm.replace("hydrogen-tiered-", "hydrogen-")
    if "gemini-pro-orchestrator" in norm:
        norm = norm.replace("gemini-pro-orchestrator", "orchestrator")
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
    if "helium" in low or any(k in low for k in ("m556", "m557", "m558", "m559")):
        return "helium"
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
    elif fam == "helium":
        s_tps = max(45.0, round(c_tps * 1.25, 2))
        s_ttft = min(c_ttft, max(30.0, round(c_ttft * (40.0 / 45.0), 2)))
        fs_tps = max(100.0, round(s_tps * 2.0, 2))
        base_deg, base_ok, base_spk, base_ext = 40.0, 28.0, 55.0, 135.0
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
    elif fam == "helium":
        val = int(round(base * (150.0 / 210.0)))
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
    norm = normalize_model_compare_key(resolved)
    # Longest matching prefix wins, so "...-xhigh" never collapses into the bare family entry.
    best_prefix = ""
    best_short = ""
    for prefix, short in MODEL_SHORT_MAP:
        if (prefix in low or prefix in norm) and len(prefix) > len(best_prefix):
            best_prefix, best_short = prefix, short
    if best_prefix:
        return best_short
    generic = format_model_short(norm)
    if generic:
        return generic
    if len(resolved) > 18:
        return resolved[:17] + "…"
    return resolved


_EFFORT_SHORT = {"xhigh": "XHigh", "high": "High", "medium": "Med", "med": "Med", "low": "Low"}


def _title_ascii_word(word: str) -> str:
    return (word[:1].upper() + word[1:].lower()) if word else ""


def format_model_short(norm_key: str) -> Optional[str]:
    """Regex-free generic short name: gemini-<name>-<effort> -> 'Name Effort', orchestrator-<name> -> 'Orch Name'."""
    key = (norm_key or "").strip().strip("-")
    if key.startswith("orchestrator"):
        rest = key[len("orchestrator"):].lstrip("-")
        if not rest:
            return "Orchestrator"
        name = rest.split("-")[0]
        if not name or not (name.isascii() and name.isalpha()):
            return None
        return f"Orch {_title_ascii_word(name)}"
    if not key.startswith("gemini-"):
        return None
    rest = key[len("gemini-"):]
    if rest.startswith("4-"):
        rest = rest[2:]
    parts = [p for p in rest.split("-") if p]
    if not parts:
        return None
    name = parts[0]
    if not (name.isascii() and name.isalpha()):
        return None
    effort: Optional[str] = None
    unknown = False
    for p in parts[1:]:
        if p == "tiered":
            continue
        e = _EFFORT_SHORT.get(p)
        if e is None:
            unknown = True
        elif effort is None:
            effort = e
    if effort is not None:
        return f"{_title_ascii_word(name)} {effort}"
    if not unknown:
        return _title_ascii_word(name)
    return None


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


FRESHNESS_BAR_PREFIX = "保鲜 "


def format_freshness_bar_value(
    zone: str,
    remaining_sec: Optional[int] = None,
    hit_prob_pct: Optional[int] = None,
    consec_miss: int = 0,
    invalid_reason: str = "",
) -> Tuple[str, str]:
    """Capsule freshness value (without the grey '保鲜 ' prefix) and semantic color key."""
    if zone == "invalid":
        cm = int(consec_miss or 0)
        if cm > 0 or invalid_reason:
            col = "red" if is_severe_freshness_invalid(invalid_reason, cm) else "orange"
        else:
            col = "red"
        return ("失效", col)
    if zone in ("safe", "warn"):
        if remaining_sec is not None and int(remaining_sec) > 0:
            rem = int(remaining_sec)
            return (format_countdown(rem), "green" if (zone == "safe" and rem > 60) else "orange")
        return ("—", "muted")
    if zone == "rescue":
        return ((f"抢救{int(hit_prob_pct)}%" if hit_prob_pct is not None else "抢救"), "orange")
    if zone == "expired":
        return ("已冷", "red")
    return ("—", "muted")


def format_freshness_card_main(
    zone: str,
    remaining_sec: Optional[int] = None,
    expire_remaining_sec: Optional[int] = None,
    hit_prob_pct: Optional[int] = None,
    consec_miss: int = 0,
    invalid_reason: str = "",
) -> Tuple[str, str]:
    """Freshness card main value and color key (expire_remaining_sec = T_expired - elapsed)."""
    prob = f" · 命中 {int(hit_prob_pct)}%" if hit_prob_pct is not None else ""
    if zone == "invalid":
        cm = int(consec_miss or 0)
        txt = f"缓存失效（连掉 {cm} 步）" if cm >= 2 else "缓存失效"
        is_sev = is_severe_freshness_invalid(invalid_reason, cm) if (cm > 0 or invalid_reason) else False
        return (txt, "red" if is_sev else "orange")
    if zone in ("safe", "warn"):
        if remaining_sec is not None:
            rem = int(remaining_sec)
            if rem > 60 and zone == "safe":
                return (f"剩 {format_countdown(rem)}{prob}", "green")
            if rem > 0:
                return (f"即将转抢救 {format_countdown(rem)}{prob}", "orange")
        return ("闲置", "muted")
    if zone == "rescue":
        txt = f"抢救中{prob}"
        if expire_remaining_sec is not None and int(expire_remaining_sec) > 0:
            txt += f" · 再 {format_countdown(int(expire_remaining_sec))} 转冷"
        return (txt, "orange")
    if zone == "expired":
        if hit_prob_pct is not None and int(hit_prob_pct) >= 40:
            return (f"超观测窗 · 估命中 {int(hit_prob_pct)}%", "orange")
        return ("已冷 · 命中 <40%", "red")
    return ("闲置", "muted")


def format_window_short(sec: int) -> str:
    """Compact window length: 45s / 3m / 2m45s."""
    s = max(0, int(sec or 0))
    if s < 60:
        return f"{s}s"
    if s % 60 == 0:
        return f"{s // 60}m"
    return f"{s // 60}m{s % 60:02d}s"


def format_freshness_card_header(t_safe_sec: int, t_expire_sec: Optional[int] = None, basis: str = "") -> str:
    """Card header '大上下文缓存保鲜 · 安全 10m / 过期 30m' (or '长效 ≥30m'), plus '(先验)' until measured."""
    ts = int(t_safe_sec or 0)
    if ts >= 1800:
        s = "大上下文缓存保鲜 · 长效 ≥30m"
    else:
        s = f"大上下文缓存保鲜 · 安全 {format_window_short(ts)}"
        if t_expire_sec is not None and int(t_expire_sec) > ts:
            s += f" / 过期 {format_window_short(int(t_expire_sec))}"
    b = (basis or "").strip()
    if b and b != "measured":
        s += " (先验)"
    return s


def format_thousands(n: int) -> str:
    return f"{max(0, int(n or 0)):,}"


def format_freshness_survival_line(family_label: str, points: Sequence[Tuple[int, float]], n_eff: int) -> str:
    """Tooltip line 'Neon 实测：3m 92%｜5m 89%｜10m 82% · 近3天加权 n=68,969'."""
    body = "｜".join(
        f"{format_window_short(int(gap))} {max(0.0, min(100.0, float(p) * 100.0)):.0f}%" for gap, p in points
    )
    return f"{family_label} 实测：{body} · 近3天加权 n={format_thousands(n_eff)}"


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
