"""JSON 1.0 contract serializer and human-readable text summary formatters."""

from __future__ import annotations

import datetime
import json
import math
import time
from typing import Any, Dict, List, Optional, Tuple

from core.monitor.constants import (
    CACHE_REASON_CN_MAP,
    COLD_SHORT_BADGE_MAP,
    HISTORY_RANGE_SPECS,
    T1_CONSEC_MISS_THRESHOLD,
)
from core.monitor.formatting import (
    _epoch_to_iso_local,
    _epoch_to_iso_utc,
    compute_large_ctx_ttft_allowance,
    format_countdown,
    format_delta_tokens,
    format_freshness_status,
    format_media_size,
    format_media_tag,
    format_model_name,
    format_relative_age,
    format_tokens,
    mask_email,
    sanitize_local_paths,
    truncate_display_width,
)
from core.monitor.models import (
    ConversationDetailReport,
    ConversationSummary,
    LogEvent,
    MonitorSnapshot,
)
from core.monitor.step_classifier import compute_cli_exit_code, compute_pressure
from core.slot_manager import format_bytes_human

def _serialize_conversation_summary(c: ConversationSummary, include_steps: bool = False) -> Dict[str, Any]:
    data: Dict[str, Any] = {
        "conversation_id": c.conversation_id,
        "short_id": c.short_id,
        "title": c.title,
        "is_subagent": c.is_subagent,
        **(
            {
                "parent_conversation_id": c.parent_conversation_id,
                "parent_title": c.parent_title,
                "subagent_role": c.subagent_role,
            }
            if (c.is_subagent or c.parent_conversation_id or c.subagent_role)
            else {}
        ),
        "model": c.model,
        "model_raw": c.model_raw,
        "context_tokens": c.context_tokens,
        "latest_context_delta": c.latest_context_delta,
        "max_context_tokens": c.max_context_tokens,
        "total_step_count": c.total_step_count,
        "latest_hit_rate": round(c.latest_hit_rate, 2),
        "latest_cache_reason": c.latest_cache_reason,
        "latest_cached_in": c.latest_cached_in,
        "latest_uncached_in": c.latest_uncached_in,
        "latest_timestamp": round(c.latest_timestamp, 3),
        "latest_time_local": _epoch_to_iso_local(c.latest_timestamp) if c.latest_timestamp > 0 else None,
        "active_media_count": c.active_media_count,
        "active_media_bytes": c.active_media_bytes,
        "active_media_breakdown": {
            "image": int(getattr(c, "active_media_images", 0) or 0),
            "video": int(getattr(c, "active_media_videos", 0) or 0),
            "audio": int(getattr(c, "active_media_audios", 0) or 0),
            "doc": int(getattr(c, "active_media_docs", 0) or 0),
        },
        "media_ttft_exempted": c.media_ttft_exempted,
        "is_carryover_preview": c.is_carryover_preview,
        "large_ctx_ttft_allowance_sec": round(c.large_ctx_ttft_allowance_sec, 1),
        "ttft_sec": round(c.ttft_sec, 2) if c.ttft_sec is not None else None,
        "ttft_avg_sec": round(c.ttft_avg_sec, 2) if c.ttft_avg_sec is not None else None,
        "ttft_max_sec": round(c.ttft_max_sec, 2) if c.ttft_max_sec is not None else None,
        "tps": round(c.tps, 2) if c.tps is not None else None,
        "tps_avg10_n": int(getattr(c, "tps_avg10_n", 0) or 0),
        "tps_spread_pct": (
            round(float(getattr(c, "tps_spread_pct")), 1)
            if getattr(c, "tps_spread_pct", None) is not None
            else None
        ),
        "tps_regime_shift": bool(getattr(c, "tps_regime_shift", False)),
        "hit_avg10": (
            round(float(getattr(c, "hit_avg10")), 2)
            if getattr(c, "hit_avg10", None) is not None
            else None
        ),
        "hit_avg10_n": int(getattr(c, "hit_avg10_n", 0) or 0),
        "last_user_input_ts": round(float(getattr(c, "last_user_input_ts", 0.0) or 0.0), 3),
        "speed_status": c.speed_status,
        "sustained_slow": bool(getattr(c, "sustained_slow", False)),
        "effective_slow_tps_th": round(float(getattr(c, "effective_slow_tps_th", 40.0)), 2),
        "effective_slow_ttft_th": round(float(getattr(c, "effective_slow_ttft_th", 45.0)), 2),
        "consec_miss": c.consec_miss,
        "abnormal_in_recent10": c.abnormal_in_recent10,
        "cacheable_in_recent10": c.cacheable_in_recent10,
        "recent10_hit_ratio": round(c.recent10_hit_ratio, 4) if c.recent10_hit_ratio is not None else None,
        "scoped_wasted_cold_tokens": int(getattr(c, "scoped_wasted_cold_tokens", 0) or 0),
        "freshness_remaining_sec": c.freshness_remaining_sec,
        "freshness_window_sec": int(getattr(c, "freshness_window_sec", 210) or 210),
        "freshness_rescue_sec": int(getattr(c, "freshness_rescue_sec", 90) or 90),
        "freshness_expire_sec": int(getattr(c, "freshness_expire_sec", 0) or 0),
        "freshness_hit_prob_pct": getattr(c, "freshness_hit_prob_pct", None),
        "freshness_basis": str(getattr(c, "freshness_basis", "") or ""),
        "freshness_zone": str(getattr(c, "freshness_zone", "") or ""),
        "freshness_invalid_reason": c.freshness_invalid_reason,
    }
    if include_steps:
        data["recent_steps"] = [
            {
                "step_index": s.step_index,
                "timestamp": round(s.timestamp, 3),
                "model": format_model_name(s.model),
                "total_tokens": s.total_tokens,
                "context_delta": s.context_delta,
                "input_tokens": s.input_tokens,
                "cache_read_tokens": s.cache_read_tokens,
                "output_tokens": s.output_tokens,
                "hit_rate": round(s.hit_rate, 2),
                "classification": s.classification,
                "reason": s.reason,
                "is_revert": s.is_revert,
                "is_compact": s.is_compact,
                "is_account_switch": s.is_account_switch,
                "active_media_count": s.active_media_count,
                "active_media_bytes": s.active_media_bytes,
                "active_media_breakdown": {
                    "image": int(getattr(s, "active_media_images", 0) or 0),
                    "video": int(getattr(s, "active_media_videos", 0) or 0),
                    "audio": int(getattr(s, "active_media_audios", 0) or 0),
                    "doc": int(getattr(s, "active_media_docs", 0) or 0),
                },
            }
            for s in c.recent_steps
        ]
    return data


def format_json_snapshot(snap: MonitorSnapshot) -> str:
    """Serialize MonitorSnapshot into a stable, email-masked JSON contract for CLI & RULES callers."""
    exit_code = compute_cli_exit_code(snap)
    main_convs = [c for c in snap.active_conversations if not c.is_subagent]
    sub_convs = [c for c in snap.active_conversations if c.is_subagent]

    pools_out: Dict[str, Dict[str, Any]] = {}
    for pname in ("gemini", "3p"):
        pool = snap.account.pools.get(pname)
        if pool is not None:
            p5_r = round(pool.five_hour_pct, 2) if pool.five_hour_pct is not None else None
            pw_r = round(pool.weekly_pct, 2) if pool.weekly_pct is not None else None
            eff_p = (
                min(p5_r, pw_r)
                if (p5_r is not None and pw_r is not None)
                else (p5_r if p5_r is not None else pw_r)
            )
            clamped_wk = bool(p5_r is not None and pw_r is not None and pw_r + 1.0 < p5_r)
            pools_out[pname] = {
                "five_hour_pct": p5_r,
                "weekly_pct": pw_r,
                "effective_pct": eff_p,
                "clamped_by_weekly": clamped_wk,
                "five_hour_reset_at": pool.five_hour_reset_at,
                "weekly_reset_at": pool.weekly_reset_at,
                "model_count": pool.model_count,
                "five_hour_reset_in_sec": pool.five_hour_reset_in_sec,
                "weekly_reset_in_sec": pool.weekly_reset_in_sec,
                "burn_pct_per_hour": pool.burn_pct_per_hour,
                "eta_exhaust_sec": pool.eta_exhaust_sec,
                "will_exhaust_before_reset": bool(pool.will_exhaust_before_reset),
                "weekly_burn_pct_per_hour": pool.weekly_burn_pct_per_hour,
                "weekly_eta_exhaust_sec": pool.weekly_eta_exhaust_sec,
                "weekly_pace_ratio": pool.weekly_pace_ratio,
            }

    recent_ev_flat: List[LogEvent] = []
    seen_ev_keys: set[Tuple[float, str, str]] = set()
    by_cat = getattr(snap, "recent_events_by_cat", None) or {}
    if isinstance(by_cat, dict) and any(by_cat.values()):
        for cat_evs in by_cat.values():
            for ev in cat_evs or ():
                ek = (round(float(ev.timestamp), 3), ev.category, ev.event_key)
                if ek not in seen_ev_keys:
                    seen_ev_keys.add(ek)
                    recent_ev_flat.append(ev)
        recent_ev_flat.sort(key=lambda e: e.timestamp)
        recent_ev_flat = recent_ev_flat[-24:]
    else:
        recent_ev_flat = list(snap.recent_events or [])

    recent_events_json = [
        {
            "timestamp": round(float(ev.timestamp), 3),
            "category": ev.category,
            "summary": ev.summary,
            "model": ev.model,
            "duration_sec": round(float(ev.duration_sec), 2) if ev.duration_sec is not None else None,
            "is_heavy_media_timeout": bool(ev.is_heavy_media_timeout),
            "is_proxy_outage_timeout": bool(ev.is_proxy_outage_timeout),
            "timeout_kind": str(getattr(ev, "timeout_kind", "inference_server") or "inference_server"),
            "culprit_cid": ev.culprit_cid,
        }
        for ev in recent_ev_flat
    ]

    large_freshness_json = (
        []
        if snap.is_custom_account_view
        else [
            {
                "short_id": fc.short_id,
                "title": fc.title,
                "model": fc.model,
                "context_tokens": fc.context_tokens,
                "freshness_remaining_sec": fc.freshness_remaining_sec,
                "freshness_window_sec": int(getattr(fc, "freshness_window_sec", 210) or 210),
                "freshness_rescue_sec": (
                    int(getattr(fc, "freshness_rescue_sec"))
                    if getattr(fc, "freshness_rescue_sec", None) is not None
                    else 90
                ),
                "freshness_expire_sec": int(getattr(fc, "freshness_expire_sec", 0) or 0),
                "freshness_hit_prob_pct": getattr(fc, "freshness_hit_prob_pct", None),
                "freshness_basis": str(getattr(fc, "freshness_basis", "") or ""),
                "freshness_zone": str(getattr(fc, "freshness_zone", "") or ""),
                "freshness_invalid_reason": fc.freshness_invalid_reason,
            }
            for fc in (snap.large_freshness_list or [])[:12]
        ]
    )

    last_t2_ts = float(getattr(snap, "last_t2_error_ts", 0.0) or 0.0)
    last_t2_age_sec = max(0, int(round(snap.generated_at - last_t2_ts))) if last_t2_ts > 0.0 else None

    alerts_out = [
        {"key": k, "title": t, "message": m}
        for k, t, m in snap.alerts
    ]
    if snap.slot_inventory is not None and snap.slot_inventory.cap > 0 and snap.slot_inventory.main_at_risk:
        if not any(a["key"].startswith("slot:main_risk:") for a in alerts_out):
            alerts_out.append(
                {
                    "key": f"slot:main_risk:{snap.slot_inventory.total_db // 5}:{snap.slot_inventory.main_count}",
                    "title": f"Antigravity {snap.slot_inventory.cap} 槽位告急（主对话风险）",
                    "message": snap.slot_inventory.risk_message,
                }
            )
    if not alerts_out and snap.pressure in ("warn", "red", "degraded"):
        alerts_out.append({"key": f"status:{snap.grade}", "title": snap.headline, "message": snap.sub_headline})

    payload: Dict[str, Any] = {
        "schema_version": "1.0",
        "ok": True,
        "observed_at": _epoch_to_iso_utc(snap.generated_at),
        "observed_at_local": _epoch_to_iso_local(snap.generated_at),
        "observed_at_ts": round(snap.generated_at, 3),
        "grade": snap.grade,
        "level": snap.level,
        "pressure": snap.pressure,
        "exit_code": exit_code,
        "headline": snap.headline,
        "sub_headline": snap.sub_headline,
        "active_model": snap.active_model,
        "primary_conversation_id": str(getattr(snap, "primary_conversation_id", "") or ""),
        "view": {
            "view_account": snap.view_account,
            "resolved_account": snap.resolved_account,
            "available_accounts": list(snap.available_accounts),
            "is_custom_account_view": snap.is_custom_account_view,
            "history_range": snap.history_range,
            "history_range_label": snap.history_range_label,
            "is_historical_rating": snap.is_historical_rating,
            "rating_anchor_time_local": _epoch_to_iso_local(snap.rating_anchor_ts) if snap.rating_anchor_ts > 0 else None,
            "range_steps": snap.range_steps,
        },
        "account": {
            "short_label": snap.account.short_label,
            "email_masked": snap.account.email_masked,
            "online": snap.account.online,
            "hub_pid_alive": bool(getattr(snap, "hub_pid_alive", False)),
            "tier": snap.account.tier,
            "tier_label": str(getattr(snap.account, "tier_label", "") or ""),
            "tier_short": str(getattr(snap.account, "tier_short", "") or ""),
            "plan_status": snap.account.plan_status,
            "quota_family": snap.account.quota_family,
            "five_hour_pct": round(snap.account.five_hour_pct, 2) if snap.account.five_hour_pct is not None else None,
            "weekly_pct": round(snap.account.weekly_pct, 2) if snap.account.weekly_pct is not None else None,
            "effective_pct": (
                round(min(snap.account.five_hour_pct, snap.account.weekly_pct), 2)
                if (snap.account.five_hour_pct is not None and snap.account.weekly_pct is not None)
                else (
                    round(snap.account.five_hour_pct, 2)
                    if snap.account.five_hour_pct is not None
                    else (round(snap.account.weekly_pct, 2) if snap.account.weekly_pct is not None else None)
                )
            ),
            "clamped_by_weekly": bool(
                snap.account.five_hour_pct is not None
                and snap.account.weekly_pct is not None
                and snap.account.weekly_pct + 1.0 < snap.account.five_hour_pct
            ),
            "five_hour_reset_at": snap.account.five_hour_reset_at,
            "weekly_reset_at": snap.account.weekly_reset_at,
            "five_hour_reset_in_sec": getattr(snap.account, "five_hour_reset_in_sec", None),
            "weekly_reset_in_sec": getattr(snap.account, "weekly_reset_in_sec", None),
            "burn_pct_per_hour": getattr(snap.account, "burn_pct_per_hour", None),
            "eta_exhaust_sec": getattr(snap.account, "eta_exhaust_sec", None),
            "will_exhaust_before_reset": bool(getattr(snap.account, "will_exhaust_before_reset", False)),
            "weekly_pace_ratio": getattr(snap.account, "weekly_pace_ratio", None),
            "pools": pools_out,
        },
        "steps": (
            lambda _has24, _eff, _acct24, _tot24, _m24, _s24, _tm24, _ts24, _ph24, _pl24: {
                "scope_label": snap.steps_scope_label,
                "window_mode": "rolling_24h" if _has24 else "today",
                "effective_steps": _eff,
                "rolling_24h_steps": _eff if _has24 else snap.today_steps,
                "account_24h_steps": _acct24,
                "total_24h_steps": _tot24,
                "main_24h_steps": _m24,
                "subagent_24h_steps": _s24,
                "total_main_24h_steps": _tm24,
                "total_subagent_24h_steps": _ts24,
                "peak_hour_steps_24h": _ph24,
                "peak_hour_label_24h": _pl24,
                "today_steps": snap.today_steps,
                "account_today_steps": snap.account_today_steps,
                "total_today_steps": snap.total_today_steps,
                "main_today_steps": snap.main_today_steps,
                "subagent_today_steps": snap.subagent_today_steps,
                "total_main_today_steps": snap.total_main_today_steps,
                "total_subagent_today_steps": snap.total_subagent_today_steps,
                "daily_steps_warn": snap.daily_steps_warn,
                "daily_steps_alert": snap.daily_steps_alert,
                "daily_steps_base_alert": snap.daily_steps_base_alert,
                "daily_steps_limit_mode": snap.daily_steps_limit_mode,
                "daily_steps_limit_note": snap.daily_steps_limit_note,
                "account_hist_safe_peak": snap.account_hist_safe_peak,
                "remaining_to_warn": max(0, snap.daily_steps_warn - _eff),
                "remaining_to_alert": max(0, snap.daily_steps_alert - _eff),
                "usage_pct": round((_eff / max(1, snap.daily_steps_alert)) * 100.0, 1),
                "last_1h_steps": snap.last_1h_steps,
                "peak_hour_steps_today": snap.peak_hour_steps_today,
                "peak_hour_label": snap.peak_hour_label,
                "account_tier": str(getattr(snap, "account_tier_norm", "") or ""),
                "pool_family": snap.account.quota_family,
                "pool_24h_steps": int(getattr(snap, "steps_pool_24h", 0) or 0),
                "gemini_24h_steps": int(getattr(snap, "steps_gemini_24h", 0) or 0),
                "third_party_24h_steps": int(getattr(snap, "steps_3p_24h", 0) or 0),
                "effective_weighted_steps": int(getattr(snap, "steps_effective_weighted_24h", 0) or 0),
                "peer_prior_peak": int(getattr(snap, "steps_peer_prior_peak", 0) or 0),
                "peer_weight_pct": int(getattr(snap, "steps_peer_weight_pct", 0) or 0),
                "quota_headroom_steps": getattr(snap, "steps_quota_headroom", None),
                "soft_over_limit": bool(getattr(snap, "steps_soft_over_limit", False)),
                "low_quota_tightened": bool(getattr(snap, "steps_low_quota_tightened", False)),
                "high_deg_capped": bool(getattr(snap, "steps_high_deg_capped", False)),
                "high_deg_ref_steps": int(getattr(snap, "steps_high_deg_ref_steps", 0) or 0),
                "capacity_envelope": int(getattr(snap, "steps_capacity_envelope", 0) or 0),
                "adaptive_basis": str(getattr(snap, "steps_adaptive_basis", "default") or "default"),
                "throttle_belief_pct": int(getattr(snap, "steps_throttle_belief_pct", 0) or 0),
                "ignored_deg_events": int(getattr(snap, "steps_ignored_deg_events", 0) or 0),
                "refuted_deg_events": int(getattr(snap, "steps_refuted_deg_events", 0) or 0),
                "rate_limited_hold": bool(getattr(snap, "steps_rate_limited_hold", False)),
                "detail_lines": list(getattr(snap, "steps_detail_lines", ()) or ()),
            }
        )(
            snap.rolling_24h_steps is not None,
            snap.rolling_24h_steps if snap.rolling_24h_steps is not None else snap.today_steps,
            snap.account_24h_steps if snap.account_24h_steps is not None else snap.account_today_steps,
            snap.total_24h_steps if snap.total_24h_steps is not None else snap.total_today_steps,
            snap.main_24h_steps if snap.rolling_24h_steps is not None else snap.main_today_steps,
            snap.subagent_24h_steps if snap.rolling_24h_steps is not None else snap.subagent_today_steps,
            snap.total_main_24h_steps if snap.rolling_24h_steps is not None else snap.total_main_today_steps,
            snap.total_subagent_24h_steps if snap.rolling_24h_steps is not None else snap.total_subagent_today_steps,
            snap.peak_hour_steps_24h if snap.rolling_24h_steps is not None else snap.peak_hour_steps_today,
            snap.peak_hour_label_24h if snap.rolling_24h_steps is not None else snap.peak_hour_label,
        ),
        "cache": {
            "primary_conversation_id": str(getattr(snap, "primary_conversation_id", "") or ""),
            "primary_hit_rate": round(snap.primary_hit_rate, 2) if snap.primary_hit_rate is not None else None,
            "primary_hit_avg10": (
                round(float(getattr(snap, "primary_hit_avg10")), 2)
                if getattr(snap, "primary_hit_avg10", None) is not None
                else None
            ),
            "primary_hit_avg10_n": int(getattr(snap, "primary_hit_avg10_n", 0) or 0),
            "primary_hit_classification": snap.primary_hit_classification,
            "primary_hit_reason": snap.primary_hit_reason,
            "primary_hit_is_compact": getattr(snap, "primary_hit_is_compact", False),
            "primary_hit_is_revert": getattr(snap, "primary_hit_is_revert", False),
            "consec_miss": snap.max_consec_miss,
            "t1_consec_threshold": T1_CONSEC_MISS_THRESHOLD,
            "max_abnormal_recent10": snap.max_abnormal_recent10,
            "worst_recent10_hit_ratio": round(snap.worst_recent10_hit_ratio, 4) if snap.worst_recent10_hit_ratio is not None else None,
            "wasted_cold_tokens_total": snap.wasted_cold_tokens_total,
            "min_freshness_sec": snap.min_freshness_sec,
            "min_freshness_conv": snap.min_freshness_conv,
            "min_freshness_ctx": snap.min_freshness_ctx,
            "min_freshness_invalid_reason": snap.min_freshness_invalid_reason,
            "freshness_window_sec": snap.freshness_window_sec,
            "min_freshness_window_sec": int(getattr(snap, "min_freshness_window_sec", snap.freshness_window_sec) or snap.freshness_window_sec),
            "min_freshness_rescue_sec": int(getattr(snap, "min_freshness_rescue_sec", 90) or 90),
            "min_freshness_expire_sec": int(getattr(snap, "min_freshness_expire_sec", 0) or 0),
            "min_freshness_hit_prob_pct": getattr(snap, "min_freshness_hit_prob_pct", None),
            "min_freshness_basis": str(getattr(snap, "min_freshness_basis", "") or ""),
            "min_freshness_zone": str(getattr(snap, "min_freshness_zone", "") or ""),
            "expiring_soon_count": int(getattr(snap, "expiring_soon_count", 0) or 0),
            "large_freshness_list": large_freshness_json,
            "culprit_summary": getattr(snap, "cache_culprit_summary", ""),
        },
        "perf": {
            "primary_conversation_id": str(getattr(snap, "primary_conversation_id", "") or ""),
            "tps": round(snap.primary_tps, 2) if snap.primary_tps is not None else None,
            "tps_avg10_n": int(getattr(snap, "primary_tps_avg10_n", 0) or 0),
            "tps_spread_pct": (
                round(float(getattr(snap, "primary_tps_spread_pct")), 1)
                if getattr(snap, "primary_tps_spread_pct", None) is not None
                else None
            ),
            "tps_regime_shift": bool(getattr(snap, "primary_tps_regime_shift", False)),
            "ttft_sec": round(snap.primary_ttft, 2) if snap.primary_ttft is not None else None,
            "ttft_avg_sec": round(snap.primary_ttft_avg, 2) if snap.primary_ttft_avg is not None else None,
            "ttft_max_sec": round(snap.primary_ttft_max, 2) if snap.primary_ttft_max is not None else None,
            "speed_status": snap.primary_speed_status,
            "sustained_slow": bool(getattr(snap, "primary_sustained_slow", False)),
            "effective_slow_tps_th": round(float(getattr(snap, "primary_effective_slow_tps_th", 40.0)), 2),
            "effective_slow_ttft_th": round(float(getattr(snap, "primary_effective_slow_ttft_th", 45.0)), 2),
            "media_ttft_exempted": bool(getattr(snap, "primary_media_ttft_exempted", False)),
            "large_ctx_ttft_allowance_sec": round(float(getattr(snap, "primary_large_ctx_ttft_allowance_sec", 0.0)), 1),
        },
        "errors_30m": {
            "scope_label": snap.log_scope_label,
            "window_min": snap.sliding_window_min,
            "503": snap.recent_503,
            "timeout": snap.recent_timeout,
            "heavy_media_timeout": snap.heavy_media_timeout_recent,
            "proxy_outage_timeout": snap.proxy_outage_timeout_recent,
            "403": snap.recent_403,
            "retry": snap.recent_retry,
            "proxy_outage": snap.proxy_outage_recent,
            "proxy_outage_note": snap.proxy_outage_note,
            "t2_recovery_note": snap.t2_recovery_note,
            "last_t2_error_ts": round(last_t2_ts, 3),
            "last_t2_error_age_sec": last_t2_age_sec,
            "recent_events": recent_events_json,
            "log_session_start_ts": round(float(getattr(snap, "log_session_start_ts", 0.0) or 0.0), 3),
            "log_session_start_local": (
                _epoch_to_iso_local(float(getattr(snap, "log_session_start_ts", 0.0) or 0.0))
                if float(getattr(snap, "log_session_start_ts", 0.0) or 0.0) > 0.0
                else None
            ),
        },
        "errors_today": {
            "scope_label": snap.log_scope_label,
            "503": snap.today_503,
            "timeout": snap.today_timeout,
            "403": snap.today_403,
            "retry": snap.today_retry,
            "machine_503": snap.machine_today_503,
            "machine_timeout": snap.machine_today_timeout,
            "machine_403": snap.machine_today_403,
            "machine_retry": snap.machine_today_retry,
        },
        "models_recent": [
            {
                "model": m.model,
                "model_key": str(getattr(m, "model_key", "") or ""),
                "step_count": m.step_count,
                "hit_count": m.hit_count,
                "abnormal_miss_count": m.abnormal_miss_count,
                "ttft_avg_sec": round(m.ttft_avg_sec, 2) if m.ttft_avg_sec is not None else None,
                "ttft_max_sec": round(m.ttft_max_sec, 2) if m.ttft_max_sec is not None else None,
                "latest_ttft_sec": round(m.latest_ttft_sec, 2) if m.latest_ttft_sec is not None else None,
                "tps_avg": round(m.tps_avg, 2) if m.tps_avg is not None else None,
                "steps_after_last_t2": m.steps_after_last_t2,
                "ttft_after_last_t2_median": round(m.ttft_after_last_t2_median, 2) if m.ttft_after_last_t2_median is not None else None,
                "main_steps_after_last_t2": m.main_steps_after_last_t2,
                "main_adj_ttft_after_last_t2_median": (
                    round(m.main_adj_ttft_after_last_t2_median, 2)
                    if m.main_adj_ttft_after_last_t2_median is not None
                    else None
                ),
                "main_large_ctx_calibrated": bool(m.main_large_ctx_calibrated),
                "main_fast_healthy_post_steps": int(getattr(m, "main_fast_healthy_post_steps", 0) or 0),
            }
            for m in snap.model_stats
        ],
        "slots": (
            {
                "total_db": snap.slot_inventory.total_db,
                "cap": snap.slot_inventory.cap,
                "unlimited": bool(snap.slot_inventory.cap <= 0),
                "remaining_slots": snap.slot_inventory.remaining_slots,
                "headroom": snap.slot_inventory.remaining_slots,
                "usage_pct": snap.slot_inventory.usage_pct,
                "main_count": snap.slot_inventory.main_count,
                "cleanable_sub_count": snap.slot_inventory.cleanable_sub_count,
                "cleanable_30m_count": snap.slot_inventory.cleanable_30m_count,
                "protected_sub_count": snap.slot_inventory.protected_sub_count,
                "unknown_count": snap.slot_inventory.unknown_count,
                "pinned_floor_count": snap.slot_inventory.pinned_floor_count,
                "total_bytes": snap.slot_inventory.total_bytes,
                "cleanable_bytes": snap.slot_inventory.cleanable_bytes,
                "protect_age_min": snap.slot_inventory.protect_age_min,
                "status": snap.slot_inventory.status,
                "main_at_risk": snap.slot_inventory.main_at_risk,
                "risk_message": snap.slot_inventory.risk_message,
                "risk_headline": snap.slot_inventory.risk_message,
                "summary_db_ok": snap.slot_inventory.summary_db_ok,
                "last_auto_clean_summary": sanitize_local_paths(snap.slot_inventory.last_auto_clean_summary),
            }
            if snap.slot_inventory is not None
            else None
        ),
        "alerts": alerts_out,
        "counts": {
            "active_main": len(main_convs),
            "active_subagent": len(sub_convs),
            "active_total": len(snap.active_conversations),
            "total_matched_conversations": int(
                getattr(snap, "total_matched_conversations", 0) or len(snap.active_conversations)
            ),
            "total_matched_main": int(getattr(snap, "total_matched_main", 0) or len(main_convs)),
            "total_matched_sub": int(getattr(snap, "total_matched_sub", 0) or len(sub_convs)),
        },
        "active_conversations": [
            _serialize_conversation_summary(c, include_steps=False)
            for c in snap.active_conversations
        ],
        "carryover_conversations": [
            _serialize_conversation_summary(c, include_steps=False)
            for c in snap.carryover_conversations
        ],
    }

    if snap.target_conversation_query:
        payload["target_conversation_query"] = snap.target_conversation_query
        payload["target_conversation_found"] = snap.target_conversation is not None
        payload["target_conversation"] = (
            _serialize_conversation_summary(snap.target_conversation, include_steps=True)
            if snap.target_conversation is not None
            else None
        )
    else:
        payload["target_conversation"] = None

    def _scrub_nonfinite(obj: Any) -> Any:
        if isinstance(obj, float):
            return obj if math.isfinite(obj) else None
        if isinstance(obj, dict):
            return {k: _scrub_nonfinite(v) for k, v in obj.items()}
        if isinstance(obj, list):
            return [_scrub_nonfinite(v) for v in obj]
        return obj

    return mask_email(json.dumps(_scrub_nonfinite(payload), ensure_ascii=False, indent=2, allow_nan=False))


def format_detail_text_report(report: ConversationDetailReport) -> str:
    """Build a concise masked long-range diagnostic report for one conversation."""
    role = "子代理" if report.is_subagent else "主对话"
    hit_ratio = (
        f"{report.overall_cacheable_hit_ratio * 100:.1f}%"
        if report.overall_cacheable_hit_ratio is not None
        else "—"
    )
    avg_t = f"{report.avg_ttft_sec:.1f}s" if report.avg_ttft_sec is not None else "—"
    p95_t = f"{report.p95_ttft_sec:.1f}s" if report.p95_ttft_sec is not None else "—"
    max_t = f"{report.max_ttft_sec:.1f}s" if report.max_ttft_sec is not None else "—"
    avg_p = f"{report.avg_tps:.0f} t/s" if report.avg_tps is not None else "—"
    distinct_models = list(dict.fromkeys(pt.model for pt in report.points if pt.model))
    model_overview = f"{report.model} (含 {len(distinct_models)} 种模型: {', '.join(distinct_models[:4])})" if len(distinct_models) >= 2 else report.model
    title_part = f"{report.title} ({report.short_id})" if report.title else report.short_id
    scope_part = f" · 视角 {report.scope_label}" if getattr(report, "scope_label", "") else ""
    rev_s = f" | 回溯 {report.revert_count} 次" if report.revert_count > 0 else ""
    tok_hit_part = (
        f" | Token命中 {report.cacheable_token_hit_ratio:.1f}%"
        if getattr(report, "cacheable_token_hit_ratio", None) is not None
        else ""
    )
    lines = [
        f"Antigravity 单对话长线体检 ({title_part} · {role} · {model_overview}{scope_part})",
        f"步数概况: 总计 {report.total_steps} 步 (今日 {report.today_steps} 步) | 压缩 {report.compact_count} 次{rev_s}",
        f"请求体规模: 当前 {format_tokens(report.latest_context_tokens)} ({format_delta_tokens(report.latest_context_delta)}) | 峰值 {format_tokens(report.peak_context_tokens)}",
        f"缓存统计: 有效命中率 {hit_ratio}{tok_hit_part} (命中 {report.cache_hit_steps} / 异常掉缓存 {report.abnormal_miss_steps} / 正常冷启 {report.expected_cold_steps})",
        f"速度统计: TTFT 均 {avg_t} / P95 {p95_t} / 峰 {max_t} | 平均速度 {avg_p}",
    ]
    cur_pt = report.points[-1] if report.points else None
    peak_media_pt = max(report.points, key=lambda p: (p.active_media_count, p.active_media_bytes)) if report.points else None
    if peak_media_pt is not None and peak_media_pt.active_media_count > 0:
        cur_m_s = (
            format_media_tag(
                cur_pt.active_media_count,
                getattr(cur_pt, "active_media_images", 0),
                getattr(cur_pt, "active_media_videos", 0),
                getattr(cur_pt, "active_media_audios", 0),
                getattr(cur_pt, "active_media_docs", 0),
                cur_pt.active_media_bytes,
            )
            if (cur_pt is not None and cur_pt.active_media_count > 0)
            else "0项"
        )
        peak_m_s = format_media_tag(
            peak_media_pt.active_media_count,
            getattr(peak_media_pt, "active_media_images", 0),
            getattr(peak_media_pt, "active_media_videos", 0),
            getattr(peak_media_pt, "active_media_audios", 0),
            getattr(peak_media_pt, "active_media_docs", 0),
            peak_media_pt.active_media_bytes,
        )
        lines.append(
            f"多模态载荷: 当前 {cur_m_s} / 峰值 {peak_m_s}（多模态附件每轮随请求重传会拉高 TTFT 上传耗时，引擎已自动豁免暗限速误判）"
        )
    large_ctx_allow = compute_large_ctx_ttft_allowance(report.latest_context_tokens, report.max_context_tokens)
    if large_ctx_allow >= 10.0:
        lines.append(
            f"大上下文校准: 当前 {format_tokens(report.latest_context_tokens)} 逼近压缩窗（判定自动校准 TTFT 基线 +{large_ctx_allow:.0f}s，真实数值如实保留）"
        )
    lines.append("最近 12 步明细（新 → 旧）:")
    for pt in reversed(report.points[-12:]):
        hm = datetime.datetime.fromtimestamp(pt.timestamp).strftime("%m-%d %H:%M:%S") if pt.timestamp > 0 else "-- --:--:--"
        t_s = f"{pt.ttft_sec:.1f}s" if pt.ttft_sec is not None else "—"
        p_s = f"{pt.tps:.0f}t/s" if pt.tps is not None else "—"
        base_tag = CACHE_REASON_CN_MAP.get(pt.reason, pt.reason)
        if pt.reason in ("cached", "cached_diluted"):
            if pt.is_revert:
                r_tag = f"回溯·{base_tag}"
            elif getattr(pt, "is_compact", False):
                r_tag = f"压缩·{base_tag}"
            elif getattr(pt, "is_account_switch", False):
                r_tag = f"换号·{base_tag}"
            else:
                r_tag = base_tag
        else:
            r_tag = base_tag
        m_part = (
            f" │ {format_media_tag(pt.active_media_count, getattr(pt, 'active_media_images', 0), getattr(pt, 'active_media_videos', 0), getattr(pt, 'active_media_audios', 0), getattr(pt, 'active_media_docs', 0), pt.active_media_bytes)}"
            if pt.active_media_count > 0
            else ""
        )
        lines.append(
            f"  #{pt.step_index:<4} {hm} │ [{pt.model}] │ {format_tokens(pt.total_tokens):>6} ({format_delta_tokens(pt.context_delta):>7}){m_part} "
            f"│ 缓存 {pt.hit_rate:5.1f}% │ 首字 {t_s:>6} │ {p_s:>6} [{r_tag}]"
        )
    return mask_email("\n".join(lines))


def _format_hit_with_cold_badge(
    hit_rate: Optional[float],
    classification: str,
    reason: str,
    *,
    is_compact: bool = False,
) -> str:
    if hit_rate is None:
        return "—"
    if classification == "expected_cold":
        badge = COLD_SHORT_BADGE_MAP.get(reason, "冷启")
        return f"{hit_rate:.1f}%({badge})"
    if classification == "abnormal_miss" and reason == "partial_miss":
        badge = COLD_SHORT_BADGE_MAP.get(reason, "部分失")
        return f"{hit_rate:.1f}%({badge})"
    if is_compact and classification == "hit":
        return f"{hit_rate:.1f}%(压缩)"
    return f"{hit_rate:.1f}%"


def format_text_summary(snap: MonitorSnapshot) -> str:
    """Build a clean, email-masked plain-text health summary for sharing or CLI output."""
    ts_str = datetime.datetime.fromtimestamp(snap.generated_at).strftime("%Y-%m-%d %H:%M:%S")
    eff_primary_hit = (
        getattr(snap, "primary_hit_avg10", None)
        if getattr(snap, "primary_hit_avg10", None) is not None
        else snap.primary_hit_rate
    )
    hit_str = _format_hit_with_cold_badge(
        eff_primary_hit,
        snap.primary_hit_classification,
        getattr(snap, "primary_hit_reason", ""),
        is_compact=bool(getattr(snap, "primary_hit_is_compact", False)),
    )
    tps_str = f"{snap.primary_tps:.1f} tok/s" if snap.primary_tps is not None else "—"
    ttft_str = f"{snap.primary_ttft:.1f}s" if snap.primary_ttft is not None else "—"
    if snap.primary_ttft_avg is not None and snap.primary_ttft_max is not None:
        ttft_str += f" (近10步均 {snap.primary_ttft_avg:.1f}s / 峰 {snap.primary_ttft_max:.1f}s)"
    acc_5h = f"{snap.account.five_hour_pct:.1f}%" if snap.account.five_hour_pct is not None else "—"
    acc_wk = f"{snap.account.weekly_pct:.0f}%" if snap.account.weekly_pct is not None else "—"
    limit_note = getattr(snap, "daily_steps_limit_note", "")
    limit_mode = getattr(snap, "daily_steps_limit_mode", "default")
    if limit_mode != "default" and limit_note:
        limit_badge = f" [自适应·{limit_note}]"
    elif limit_mode != "default":
        limit_badge = " [自适应]"
    elif limit_note and (not limit_note.startswith("初始建议值")):
        limit_badge = f" [{limit_note}]"
    else:
        limit_badge = ""
    has_24h = getattr(snap, "rolling_24h_steps", None) is not None
    if has_24h:
        eff_steps = int(snap.rolling_24h_steps or 0)
        eff_main = int(getattr(snap, "main_24h_steps", 0))
        eff_sub = int(getattr(snap, "subagent_24h_steps", 0))
        eff_tot = int(snap.total_24h_steps) if snap.total_24h_steps is not None else int(snap.total_today_steps)
        eff_pk_steps = int(getattr(snap, "peak_hour_steps_24h", 0))
        eff_pk_lbl = getattr(snap, "peak_hour_label_24h", "")
        steps_str = f"近24h {snap.steps_scope_label} {eff_steps}/{snap.daily_steps_alert}{limit_badge}"
        steps_str += f" (主 {eff_main} / 子 {eff_sub} | 近1h {snap.last_1h_steps}"
        if eff_pk_steps > 0 and eff_pk_lbl:
            steps_str += f" | 峰值 {eff_pk_steps}@{eff_pk_lbl}"
        steps_str += f" | 今日自然日 {snap.today_steps})"
        if eff_tot > eff_steps:
            steps_str += f" · 全机 {eff_tot}"
    else:
        steps_str = f"{snap.steps_scope_label} {snap.today_steps}/{snap.daily_steps_alert}{limit_badge}"
        steps_str += f" (主 {snap.main_today_steps} / 子 {snap.subagent_today_steps} | 近1h {snap.last_1h_steps}"
        if snap.peak_hour_steps_today > 0 and snap.peak_hour_label:
            steps_str += f" | 峰值 {snap.peak_hour_steps_today}@{snap.peak_hour_label}"
        steps_str += ")"
        if snap.total_today_steps > snap.today_steps:
            steps_str += f" · 全机 {snap.total_today_steps}"

    lines = [
        f"Antigravity 实时体检摘要 ({ts_str})",
        f"健康评级: [{snap.grade}] {snap.headline} | 压力: {snap.pressure}",
        f"状态说明: {snap.sub_headline}",
    ]
    if snap.is_custom_account_view:
        online_s = snap.account.short_label if snap.account.online else "离线"
        lines.append(f"观察视角: {snap.resolved_account or '全机'} ({snap.history_range_label}) | 当前在线: {online_s}")
    else:
        range_suffix = f" | 范围 {snap.history_range_label}" if snap.history_range != "30m" else ""
        lines.append(f"当前账号: {snap.account.short_label} | 5h 额度 {acc_5h} | 周额度 {acc_wk}{range_suffix}")
        if snap.account.pools:
            pool_parts = []
            for pname in ("gemini", "3p"):
                pool = snap.account.pools.get(pname)
                if pool is None:
                    continue
                p5 = f"{pool.five_hour_pct:.1f}%" if pool.five_hour_pct is not None else "—"
                pw = f"{pool.weekly_pct:.0f}%" if pool.weekly_pct is not None else "—"
                rst5 = f" (重置 {pool.five_hour_reset_at})" if pool.five_hour_reset_at else ""
                rstw = f" (周重置 {pool.weekly_reset_at})" if pool.weekly_reset_at else ""
                cap_tag = (
                    " [受周额封顶]"
                    if (pool.five_hour_pct is not None and pool.weekly_pct is not None and pool.weekly_pct + 1.0 < pool.five_hour_pct)
                    else ""
                )
                pool_parts.append(f"{pname}: 5h {p5}{rst5} / 周 {pw}{rstw}{cap_tag}")
            if pool_parts:
                lines.append("分池配额: " + " | ".join(pool_parts))

    lines.extend(
        [
            f"实时性能: 平均命中 {hit_str} | 平均速度 {tps_str} | TTFT {ttft_str}",
            f"步数统计: {steps_str}",
            f"底层日志 ({snap.log_scope_label} · {snap.history_range_label} / 今日): 503={snap.recent_503}/{snap.today_503} | 流超时={snap.recent_timeout}/{snap.today_timeout} | 403={snap.recent_403}/{snap.today_403} | 代理重试={snap.recent_retry}/{snap.today_retry}",
        ]
    )
    if getattr(snap, "heavy_media_timeout_recent", 0) > 0:
        lines.append(f"多图超时: 近窗 {snap.heavy_media_timeout_recent} 次流超时归因为多图大包上传超时（已免误判红灯 T2）")
    if getattr(snap, "proxy_outage_timeout_recent", 0) > 0:
        lines.append(f"代理超时: 近窗 {snap.proxy_outage_timeout_recent} 次流超时归因为代理线路抖动超时（已免误判红灯 T2）")
    if getattr(snap, "proxy_outage_note", ""):
        lines.append(f"代理状态: {snap.proxy_outage_note}")
    if snap.slot_inventory is not None:
        si = snap.slot_inventory
        if si.cap <= 0:
            slot_line = (
                f"本地会话: {si.total_db} 条 ({format_bytes_human(si.total_bytes)} · 无限历史) | "
                f"主对话 {si.main_count} / 可清子代理 {si.cleanable_sub_count} ({format_bytes_human(si.cleanable_bytes)}) / 保护中 {si.protected_sub_count}"
            )
        else:
            slot_line = (
                f"本地槽位: {si.total_db}/{si.cap} ({si.usage_pct:.0f}% · 余 {si.headroom}) | "
                f"主对话 {si.main_count} / 可清子代理 {si.cleanable_sub_count} ({format_bytes_human(si.cleanable_bytes)}) / 保护中 {si.protected_sub_count}"
            )
        if si.unknown_count > 0:
            slot_line += f" / 未知 {si.unknown_count}"
        lines.append(slot_line)
        if si.cap > 0 and si.main_at_risk and si.risk_headline:
            lines.append(f"槽位警报: {si.risk_headline}")
    if len(snap.model_stats) >= 2:
        ms_parts = []
        for ms in snap.model_stats[:4]:
            ta = f"均{ms.ttft_avg_sec:.1f}s/峰{ms.ttft_max_sec:.1f}s" if (ms.ttft_avg_sec is not None and ms.ttft_max_sec is not None) else "—"
            ms_parts.append(f"{ms.model}({ms.step_count}步 TTFT {ta})")
        lines.append(f"{snap.history_range_label}分模型 TTFT: " + " | ".join(ms_parts))
    if getattr(snap, "carryover_conversations", None):
        carry_parts = []
        for cc in snap.carryover_conversations[:2]:
            ctitle = f" {truncate_display_width(cc.title, 16)}" if cc.title else ""
            carry_parts.append(f"↪{cc.short_id}{ctitle} ({cc.model} {format_tokens(cc.context_tokens)}, 待新号首步建缓)")
        lines.append("换号过渡: " + " | ".join(carry_parts))
    if snap.active_conversations:
        main_list = [c for c in snap.active_conversations if not c.is_subagent]
        sub_list = [c for c in snap.active_conversations if c.is_subagent]
        lines.append(f"活跃对话 (主对话 {len(main_list)} / 子代理 {len(sub_list)}，展示近 10 步):")
        ordered = main_list[:6] + sub_list[:4]
        for c in ordered:
            tag = "[子]" if c.is_subagent else "[主]"
            bar = "".join(
                "!" if (s.classification == "abnormal_miss" and s.reason == "partial_miss")
                else (
                    "×" if s.classification == "abnormal_miss"
                    else (
                        "◇" if ((s.is_compact or s.reason == "compact_reset") and not s.is_revert)
                        else ("▒" if (s.is_revert or s.classification == "expected_cold") else "█")
                    )
                )
                for s in c.recent_steps
            )
            delta_s = f"({format_delta_tokens(c.latest_context_delta)})" if c.latest_context_delta != 0 else ""
            sp = f" {c.tps:.0f}t/s" if c.tps is not None else ""
            tf = f" TTFT {c.ttft_sec:.1f}s" if c.ttft_sec is not None else ""
            if c.ttft_avg_sec is not None and c.ttft_max_sec is not None and len([x for x in c.recent_ttfts if x is not None]) >= 2:
                tf += f"(均{c.ttft_avg_sec:.0f}/峰{c.ttft_max_sec:.0f}s)"
            media_s = (
                f" {format_media_tag(c.active_media_count, getattr(c, 'active_media_images', 0), getattr(c, 'active_media_videos', 0), getattr(c, 'active_media_audios', 0), getattr(c, 'active_media_docs', 0), c.active_media_bytes)}"
                if c.active_media_count > 0
                else ""
            )
            last_st = c.recent_steps[-1] if c.recent_steps else None
            c_hit_s = _format_hit_with_cold_badge(
                c.latest_hit_rate,
                last_st.classification if last_st is not None else "",
                c.latest_cache_reason or (last_st.reason if last_st is not None else ""),
                is_compact=bool(last_st.is_compact) if last_st is not None else False,
            )
            title_s = f" {truncate_display_width(c.title, 20)}" if c.title else ""
            lines.append(
                f"  - {tag} {c.short_id}{title_s} {c.model} {format_tokens(c.context_tokens)}{delta_s}{media_s} [{bar}] {c_hit_s}{tf}{sp}"
            )
    if snap.target_conversation_query:
        tc = snap.target_conversation
        if tc is not None:
            fresh_s = tc.freshness_invalid_reason or format_countdown(tc.freshness_remaining_sec)
            tc_last = tc.recent_steps[-1] if tc.recent_steps else None
            tc_hit_s = _format_hit_with_cold_badge(
                tc.latest_hit_rate,
                tc_last.classification if tc_last is not None else "",
                tc.latest_cache_reason or (tc_last.reason if tc_last is not None else ""),
                is_compact=bool(tc_last.is_compact) if tc_last is not None else False,
            )
            tc_media_s = (
                f" | 多模态 {format_media_tag(tc.active_media_count, getattr(tc, 'active_media_images', 0), getattr(tc, 'active_media_videos', 0), getattr(tc, 'active_media_audios', 0), getattr(tc, 'active_media_docs', 0), tc.active_media_bytes)}"
                if tc.active_media_count > 0
                else ""
            )
            lines.append(
                f"定向对话 ({tc.short_id}): {tc.model} | 上下文 {format_tokens(tc.context_tokens)} ({format_delta_tokens(tc.latest_context_delta)}){tc_media_s} "
                f"| 缓存 {tc_hit_s} | 保鲜 {fresh_s}"
            )
        else:
            q_raw = str(snap.target_conversation_query or "").strip()
            q_disp = f"{q_raw[:6]}…" if (len(q_raw) >= 24 and "-" in q_raw) else q_raw
            lines.append(f"定向对话 ({q_disp}): 未找到匹配记录")
    if snap.wasted_cold_tokens_total > 0 and (snap.max_consec_miss >= 1 or snap.max_abnormal_recent10 >= 2):
        culprit_s = getattr(snap, "cache_culprit_summary", "")
        if snap.is_historical_rating or snap.history_range != "30m":
            who = f" {culprit_s} " if culprit_s else ""
            lines.append(
                f"冷算提醒: {snap.history_range_label}内{who}异常掉缓存累计多耗约 {format_tokens(snap.wasted_cold_tokens_total)} Token"
            )
        else:
            lines.append(f"冷算提醒: 近 10 步异常掉缓存累计多耗约 {format_tokens(snap.wasted_cold_tokens_total)} Token")
    return mask_email("\n".join(lines))
