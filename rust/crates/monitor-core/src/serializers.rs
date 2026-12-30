//! JSON 1.0 contract serializer and human-readable text summary / detail formatters.
//! 1:1 port of `core/monitor/serializers.py`.

use crate::constants::{cache_reason_cn, cold_short_badge, T1_CONSEC_MISS_THRESHOLD};
use crate::formatting::{
    compute_large_ctx_ttft_allowance, epoch_to_iso_local, epoch_to_iso_utc, epoch_to_local_mdhms,
    epoch_to_local_ymdhms, format_bytes_human, format_countdown, format_delta_tokens,
    format_media_tag, format_model_name, format_tokens, mask_email, round_n,
    truncate_display_width,
};
use crate::models::{ConversationDetailReport, ConversationSummary, LogEvent, MonitorSnapshot};
use crate::step_classifier::{compute_cli_exit_code, freshness_sort_key};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

fn clean_round(val: f64, decimals: i32) -> f64 {
    if !val.is_finite() {
        return 0.0;
    }
    let r = round_n(val, decimals);
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn opt_round_val(val: Option<f64>, decimals: i32) -> Value {
    match val {
        Some(v) if v.is_finite() => json!(clean_round(v, decimals)),
        _ => Value::Null,
    }
}

fn serialize_conversation_summary(c: &ConversationSummary, include_steps: bool) -> Value {
    let mut data = Map::new();
    data.insert("conversation_id".into(), json!(c.conversation_id));
    data.insert("short_id".into(), json!(c.short_id));
    data.insert("title".into(), json!(c.title));
    data.insert("is_subagent".into(), json!(c.is_subagent));
    if c.is_subagent || !c.parent_conversation_id.is_empty() || !c.subagent_role.is_empty() {
        data.insert(
            "parent_conversation_id".into(),
            json!(c.parent_conversation_id),
        );
        data.insert("parent_title".into(), json!(c.parent_title));
        data.insert("subagent_role".into(), json!(c.subagent_role));
    }
    data.insert("model".into(), json!(c.model));
    data.insert("model_raw".into(), json!(c.model_raw));
    data.insert("context_tokens".into(), json!(c.context_tokens));
    data.insert("latest_context_delta".into(), json!(c.latest_context_delta));
    data.insert("max_context_tokens".into(), json!(c.max_context_tokens));
    data.insert("total_step_count".into(), json!(c.total_step_count));
    data.insert("latest_hit_rate".into(), json!(clean_round(c.latest_hit_rate, 2)));
    data.insert("hit_avg10".into(), opt_round_val(c.hit_avg10, 2));
    data.insert("hit_avg10_n".into(), json!(c.hit_avg10_n));
    data.insert("latest_cache_reason".into(), json!(c.latest_cache_reason));
    data.insert("latest_cached_in".into(), json!(c.latest_cached_in));
    data.insert("latest_uncached_in".into(), json!(c.latest_uncached_in));
    data.insert("latest_timestamp".into(), json!(clean_round(c.latest_timestamp, 3)));
    data.insert("last_user_input_ts".into(), json!(clean_round(c.last_user_input_ts, 3)));
    data.insert(
        "latest_time_local".into(),
        if c.latest_timestamp > 0.0 {
            json!(epoch_to_iso_local(c.latest_timestamp))
        } else {
            Value::Null
        },
    );
    data.insert("active_media_count".into(), json!(c.active_media_count));
    data.insert("active_media_bytes".into(), json!(c.active_media_bytes));
    data.insert(
        "active_media_breakdown".into(),
        json!({
            "image": c.active_media_images,
            "video": c.active_media_videos,
            "audio": c.active_media_audios,
            "doc": c.active_media_docs,
        }),
    );
    data.insert("media_ttft_exempted".into(), json!(c.media_ttft_exempted));
    data.insert("is_carryover_preview".into(), json!(c.is_carryover_preview));
    data.insert(
        "large_ctx_ttft_allowance_sec".into(),
        json!(clean_round(c.large_ctx_ttft_allowance_sec, 1)),
    );
    data.insert("ttft_sec".into(), opt_round_val(c.ttft_sec, 2));
    data.insert("ttft_avg_sec".into(), opt_round_val(c.ttft_avg_sec, 2));
    data.insert("ttft_max_sec".into(), opt_round_val(c.ttft_max_sec, 2));
    data.insert("tps".into(), opt_round_val(c.tps, 2));
    data.insert("tps_avg10_n".into(), json!(c.tps_avg10_n));
    data.insert("tps_spread_pct".into(), opt_round_val(c.tps_spread_pct, 1));
    data.insert("tps_regime_shift".into(), json!(c.tps_regime_shift));
    data.insert("speed_status".into(), json!(c.speed_status));
    data.insert("sustained_slow".into(), json!(c.sustained_slow));
    let eff_tps_th = if c.effective_slow_tps_th > 0.0 {
        c.effective_slow_tps_th
    } else {
        40.0
    };
    let eff_ttft_th = if c.effective_slow_ttft_th > 0.0 {
        c.effective_slow_ttft_th
    } else {
        45.0
    };
    data.insert(
        "effective_slow_tps_th".into(),
        json!(clean_round(eff_tps_th, 2)),
    );
    data.insert(
        "effective_slow_ttft_th".into(),
        json!(clean_round(eff_ttft_th, 2)),
    );
    data.insert("consec_miss".into(), json!(c.consec_miss));
    data.insert("abnormal_in_recent10".into(), json!(c.abnormal_in_recent10));
    data.insert("cacheable_in_recent10".into(), json!(c.cacheable_in_recent10));
    data.insert(
        "recent10_hit_ratio".into(),
        opt_round_val(c.recent10_hit_ratio, 4),
    );
    data.insert(
        "scoped_wasted_cold_tokens".into(),
        json!(c.scoped_wasted_cold_tokens),
    );
    data.insert(
        "freshness_remaining_sec".into(),
        json!(c.freshness_remaining_sec),
    );
    let fw = if c.freshness_window_sec > 0 {
        c.freshness_window_sec
    } else {
        210
    };
    data.insert("freshness_window_sec".into(), json!(fw));
    data.insert("freshness_rescue_sec".into(), json!(c.freshness_rescue_sec));
    data.insert("freshness_expire_sec".into(), json!(c.freshness_expire_sec));
    data.insert("freshness_hit_prob_pct".into(), json!(c.freshness_hit_prob_pct));
    data.insert("freshness_basis".into(), json!(c.freshness_basis));
    data.insert("freshness_zone".into(), json!(c.freshness_zone));
    data.insert(
        "freshness_invalid_reason".into(),
        json!(c.freshness_invalid_reason),
    );

    if include_steps {
        let steps_json: Vec<Value> = c
            .recent_steps
            .iter()
            .map(|s| {
                json!({
                    "step_index": s.step_index,
                    "timestamp": clean_round(s.timestamp, 3),
                    "model": format_model_name(&s.model, None),
                    "total_tokens": s.total_tokens,
                    "context_delta": s.context_delta,
                    "input_tokens": s.input_tokens,
                    "cache_read_tokens": s.cache_read_tokens,
                    "output_tokens": s.output_tokens,
                    "hit_rate": clean_round(s.hit_rate, 2),
                    "classification": s.classification,
                    "reason": s.reason,
                    "is_revert": s.is_revert,
                    "is_compact": s.is_compact,
                    "is_account_switch": s.is_account_switch,
                    "active_media_count": s.active_media_count,
                    "active_media_bytes": s.active_media_bytes,
                    "active_media_breakdown": {
                        "image": s.active_media_images,
                        "video": s.active_media_videos,
                        "audio": s.active_media_audios,
                        "doc": s.active_media_docs,
                    },
                })
            })
            .collect();
        data.insert("recent_steps".into(), Value::Array(steps_json));
    }

    Value::Object(data)
}

/// Serialize `MonitorSnapshot` into the stable, email-masked JSON 1.0 contract.
pub fn format_json_snapshot(snap: &MonitorSnapshot) -> String {
    let exit_code = compute_cli_exit_code(snap);
    let main_convs: Vec<&ConversationSummary> = snap
        .active_conversations
        .iter()
        .filter(|c| !c.is_subagent)
        .collect();
    let sub_convs: Vec<&ConversationSummary> = snap
        .active_conversations
        .iter()
        .filter(|c| c.is_subagent)
        .collect();

    let mut pools_out = Map::new();
    for pname in ["gemini", "3p"] {
        if let Some(pool) = snap.account.pools.get(pname) {
            let p5_r = pool.five_hour_pct.filter(|v| v.is_finite()).map(|v| clean_round(v, 2));
            let pw_r = pool.weekly_pct.filter(|v| v.is_finite()).map(|v| clean_round(v, 2));
            let eff_p = match (p5_r, pw_r) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let clamped_wk = matches!((p5_r, pw_r), (Some(p5), Some(pw)) if pw + 1.0 < p5);
            pools_out.insert(
                pname.to_string(),
                json!({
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
                    "will_exhaust_before_reset": pool.will_exhaust_before_reset,
                    "weekly_burn_pct_per_hour": pool.weekly_burn_pct_per_hour,
                    "weekly_eta_exhaust_sec": pool.weekly_eta_exhaust_sec,
                    "weekly_pace_ratio": pool.weekly_pace_ratio,
                }),
            );
        }
    }

    let has_by_cat = snap.recent_events_by_cat.values().any(|v| !v.is_empty());
    let recent_ev_flat: Vec<&LogEvent> = if has_by_cat {
        let mut seen: HashSet<(i64, &str, &str)> = HashSet::new();
        let mut flat: Vec<&LogEvent> = Vec::new();
        for cat_evs in snap.recent_events_by_cat.values() {
            for ev in cat_evs {
                let ts_ms = (clean_round(ev.timestamp, 3) * 1000.0).round() as i64;
                if seen.insert((ts_ms, ev.category.as_str(), ev.event_key.as_str())) {
                    flat.push(ev);
                }
            }
        }
        flat.sort_by(|a, b| a.timestamp.total_cmp(&b.timestamp));
        let start = flat.len().saturating_sub(24);
        flat[start..].to_vec()
    } else {
        snap.recent_events.iter().collect()
    };

    let recent_events_json: Vec<Value> = recent_ev_flat
        .iter()
        .map(|ev| {
            json!({
                "timestamp": clean_round(ev.timestamp, 3),
                "category": ev.category,
                "summary": ev.summary,
                "model": ev.model,
                "duration_sec": opt_round_val(ev.duration_sec, 2),
                "is_heavy_media_timeout": ev.is_heavy_media_timeout,
                "is_proxy_outage_timeout": ev.is_proxy_outage_timeout,
                "timeout_kind": ev.timeout_kind,
                "culprit_cid": ev.culprit_cid,
            })
        })
        .collect();

    // Serialize engine's authoritative large_freshness_list directly (already sorted & refreshed after recompute_conv_eval_stats)
    let large_freshness_json: Vec<Value> = if snap.is_custom_account_view {
        Vec::new()
    } else {
        let source_slice: Vec<&ConversationSummary> = if !snap.large_freshness_list.is_empty() {
            snap.large_freshness_list.iter().take(12).collect()
        } else {
            let mut lf: Vec<&ConversationSummary> = snap
                .active_conversations
                .iter()
                .filter(|c| {
                    !c.is_subagent
                        && (c.freshness_remaining_sec.is_some()
                            || !c.freshness_invalid_reason.is_empty())
                })
                .collect();
            lf.sort_by_key(|c| freshness_sort_key(c));
            lf.into_iter().take(12).collect()
        };
        source_slice
            .into_iter()
            .map(|fc| {
                let fw = if fc.freshness_window_sec > 0 {
                    fc.freshness_window_sec
                } else {
                    210
                };
                json!({
                    "short_id": fc.short_id,
                    "title": fc.title,
                    "model": fc.model,
                    "context_tokens": fc.context_tokens,
                    "freshness_remaining_sec": fc.freshness_remaining_sec,
                    "freshness_window_sec": fw,
                    "freshness_rescue_sec": fc.freshness_rescue_sec,
                    "freshness_expire_sec": fc.freshness_expire_sec,
                    "freshness_hit_prob_pct": fc.freshness_hit_prob_pct,
                    "freshness_basis": fc.freshness_basis,
                    "freshness_zone": fc.freshness_zone,
                    "freshness_invalid_reason": fc.freshness_invalid_reason,
                })
            })
            .collect()
    };

    let last_t2_ts = if snap.last_t2_error_ts.is_finite() && snap.last_t2_error_ts > 0.0 {
        snap.last_t2_error_ts
    } else {
        0.0
    };
    let last_t2_age_sec: Option<i64> = if last_t2_ts > 0.0 {
        Some(((snap.generated_at - last_t2_ts).round() as i64).max(0))
    } else {
        None
    };

    let mut alerts_out: Vec<Value> = snap
        .alerts
        .iter()
        .map(|(k, t, m)| json!({"key": k, "title": t, "message": m}))
        .collect();
    if let Some(si) = &snap.slot_inventory {
        if si.cap > 0 && si.main_at_risk {
            let already = alerts_out.iter().any(|a| {
                a.get("key")
                    .and_then(|v| v.as_str())
                    .is_some_and(|k| k.starts_with("slot:main_risk:"))
            });
            if !already {
                alerts_out.push(json!({
                    "key": format!("slot:main_risk:{}:{}", si.total_db / 5, si.main_count),
                    "title": format!("Antigravity {} 槽位告急（主对话风险）", si.cap),
                    "message": si.risk_message,
                }));
            }
        }
    }
    if alerts_out.is_empty() && matches!(snap.pressure.as_str(), "warn" | "red" | "degraded") {
        alerts_out.push(json!({
            "key": format!("status:{}", snap.grade),
            "title": snap.headline,
            "message": snap.sub_headline,
        }));
    }

    let acct_5h = snap
        .account
        .five_hour_pct
        .filter(|v| v.is_finite())
        .map(|v| clean_round(v, 2));
    let acct_wk = snap
        .account
        .weekly_pct
        .filter(|v| v.is_finite())
        .map(|v| clean_round(v, 2));
    let acct_eff = match (snap.account.five_hour_pct, snap.account.weekly_pct) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() => Some(clean_round(a.min(b), 2)),
        (Some(a), _) if a.is_finite() => Some(clean_round(a, 2)),
        (_, Some(b)) if b.is_finite() => Some(clean_round(b, 2)),
        _ => None,
    };
    let acct_clamped = matches!(
        (snap.account.five_hour_pct, snap.account.weekly_pct),
        (Some(p5), Some(pw)) if pw + 1.0 < p5
    );

    let has24 = snap.rolling_24h_steps.is_some();
    let eff_steps = snap.rolling_24h_steps.unwrap_or(snap.today_steps);
    let acct24 = snap.account_24h_steps.unwrap_or(snap.account_today_steps);
    let tot24 = snap.total_24h_steps.unwrap_or(snap.total_today_steps);
    let m24 = if has24 {
        snap.main_24h_steps
    } else {
        snap.main_today_steps
    };
    let s24 = if has24 {
        snap.subagent_24h_steps
    } else {
        snap.subagent_today_steps
    };
    let tm24 = if has24 {
        snap.total_main_24h_steps
    } else {
        snap.total_main_today_steps
    };
    let ts24 = if has24 {
        snap.total_subagent_24h_steps
    } else {
        snap.total_subagent_today_steps
    };
    let ph24 = if has24 {
        snap.peak_hour_steps_24h
    } else {
        snap.peak_hour_steps_today
    };
    let pl24 = if has24 {
        snap.peak_hour_label_24h.as_str()
    } else {
        snap.peak_hour_label.as_str()
    };

    let usage_pct = clean_round(
        (eff_steps as f64 / snap.daily_steps_alert.max(1) as f64) * 100.0,
        1,
    );
    let min_fw = if snap.min_freshness_window_sec > 0 {
        snap.min_freshness_window_sec
    } else {
        snap.freshness_window_sec
    };
    let prim_tps_th = if snap.primary_effective_slow_tps_th > 0.0 {
        snap.primary_effective_slow_tps_th
    } else {
        40.0
    };
    let prim_ttft_th = if snap.primary_effective_slow_ttft_th > 0.0 {
        snap.primary_effective_slow_ttft_th
    } else {
        45.0
    };
    let log_sess_ts = if snap.log_session_start_ts.is_finite() && snap.log_session_start_ts > 0.0 {
        snap.log_session_start_ts
    } else {
        0.0
    };

    let models_recent_json: Vec<Value> = snap
        .model_stats
        .iter()
        .map(|m| {
            json!({
                "model": m.model,
                "model_key": m.model_key,
                "step_count": m.step_count,
                "hit_count": m.hit_count,
                "abnormal_miss_count": m.abnormal_miss_count,
                "ttft_avg_sec": opt_round_val(m.ttft_avg_sec, 2),
                "ttft_max_sec": opt_round_val(m.ttft_max_sec, 2),
                "latest_ttft_sec": opt_round_val(m.latest_ttft_sec, 2),
                "tps_avg": opt_round_val(m.tps_avg, 2),
                "steps_after_last_t2": m.steps_after_last_t2,
                "ttft_after_last_t2_median": opt_round_val(m.ttft_after_last_t2_median, 2),
                "main_steps_after_last_t2": m.main_steps_after_last_t2,
                "main_adj_ttft_after_last_t2_median": opt_round_val(m.main_adj_ttft_after_last_t2_median, 2),
                "main_large_ctx_calibrated": m.main_large_ctx_calibrated,
                "main_fast_healthy_post_steps": m.main_fast_healthy_post_steps,
            })
        })
        .collect();

    let slots_json = match &snap.slot_inventory {
        Some(si) => json!({
            "total_db": si.total_db,
            "cap": si.cap,
            "unlimited": si.cap <= 0,
            "remaining_slots": si.remaining_slots,
            "headroom": si.remaining_slots,
            "usage_pct": si.usage_pct(),
            "main_count": si.main_count,
            "cleanable_sub_count": si.cleanable_sub_count,
            "cleanable_30m_count": si.cleanable_30m_count,
            "protected_sub_count": si.protected_sub_count,
            "unknown_count": si.unknown_count,
            "pinned_floor_count": si.pinned_floor_count,
            "total_bytes": si.total_bytes,
            "cleanable_bytes": si.cleanable_bytes,
            "protect_age_min": si.protect_age_min,
            "status": si.status,
            "main_at_risk": si.main_at_risk,
            "risk_message": si.risk_message,
            "risk_headline": si.risk_message,
            "summary_db_ok": si.summary_db_ok,
            "last_auto_clean_summary": crate::formatting::sanitize_local_paths(&si.last_auto_clean_summary),
        }),
        None => Value::Null,
    };

    let total_matched_convs = if snap.total_matched_conversations > 0 {
        snap.total_matched_conversations
    } else {
        snap.active_conversations.len()
    };
    let total_matched_main = if snap.total_matched_main > 0 {
        snap.total_matched_main
    } else {
        main_convs.len()
    };
    let total_matched_sub = if snap.total_matched_sub > 0 {
        snap.total_matched_sub
    } else {
        sub_convs.len()
    };

    let mut payload = Map::new();
    payload.insert("schema_version".into(), json!("1.0"));
    payload.insert("ok".into(), json!(true));
    payload.insert("observed_at".into(), json!(epoch_to_iso_utc(snap.generated_at)));
    payload.insert(
        "observed_at_local".into(),
        json!(epoch_to_iso_local(snap.generated_at)),
    );
    payload.insert(
        "observed_at_ts".into(),
        json!(clean_round(snap.generated_at, 3)),
    );
    payload.insert("grade".into(), json!(snap.grade));
    payload.insert("level".into(), json!(snap.level));
    payload.insert("pressure".into(), json!(snap.pressure));
    payload.insert("exit_code".into(), json!(exit_code));
    payload.insert("headline".into(), json!(snap.headline));
    payload.insert("sub_headline".into(), json!(snap.sub_headline));
    payload.insert("active_model".into(), json!(snap.active_model));
    payload.insert(
        "primary_conversation_id".into(),
        json!(snap.primary_conversation_id),
    );

    payload.insert(
        "view".into(),
        json!({
            "view_account": snap.view_account,
            "resolved_account": snap.resolved_account,
            "available_accounts": snap.available_accounts,
            "is_custom_account_view": snap.is_custom_account_view,
            "history_range": snap.history_range,
            "history_range_label": snap.history_range_label,
            "is_historical_rating": snap.is_historical_rating,
            "rating_anchor_time_local": if snap.rating_anchor_ts > 0.0 {
                json!(epoch_to_iso_local(snap.rating_anchor_ts))
            } else {
                Value::Null
            },
            "range_steps": snap.range_steps,
        }),
    );

    payload.insert(
        "account".into(),
        json!({
            "short_label": snap.account.short_label,
            "email_masked": snap.account.email_masked,
            "online": snap.account.online,
            "hub_pid_alive": snap.hub_pid_alive,
            "tier": snap.account.tier,
            "tier_label": snap.account.tier_label,
            "tier_short": snap.account.tier_short,
            "plan_status": snap.account.plan_status,
            "quota_family": snap.account.quota_family,
            "five_hour_pct": acct_5h,
            "weekly_pct": acct_wk,
            "effective_pct": acct_eff,
            "clamped_by_weekly": acct_clamped,
            "five_hour_reset_at": snap.account.five_hour_reset_at,
            "weekly_reset_at": snap.account.weekly_reset_at,
            "five_hour_reset_in_sec": snap.account.five_hour_reset_in_sec,
            "weekly_reset_in_sec": snap.account.weekly_reset_in_sec,
            "burn_pct_per_hour": snap.account.burn_pct_per_hour,
            "eta_exhaust_sec": snap.account.eta_exhaust_sec,
            "will_exhaust_before_reset": snap.account.will_exhaust_before_reset,
            "weekly_pace_ratio": snap.account.weekly_pace_ratio,
            "pools": Value::Object(pools_out),
        }),
    );

    payload.insert(
        "steps".into(),
        json!({
            "scope_label": snap.steps_scope_label,
            "window_mode": if has24 { "rolling_24h" } else { "today" },
            "effective_steps": eff_steps,
            "rolling_24h_steps": if has24 { eff_steps } else { snap.today_steps },
            "account_24h_steps": acct24,
            "total_24h_steps": tot24,
            "main_24h_steps": m24,
            "subagent_24h_steps": s24,
            "total_main_24h_steps": tm24,
            "total_subagent_24h_steps": ts24,
            "peak_hour_steps_24h": ph24,
            "peak_hour_label_24h": pl24,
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
            "remaining_to_warn": snap.daily_steps_warn.saturating_sub(eff_steps),
            "remaining_to_alert": snap.daily_steps_alert.saturating_sub(eff_steps),
            "usage_pct": usage_pct,
            "last_1h_steps": snap.last_1h_steps,
            "peak_hour_steps_today": snap.peak_hour_steps_today,
            "peak_hour_label": snap.peak_hour_label,
            "account_tier": snap.account_tier_norm,
            "pool_family": snap.account.quota_family,
            "pool_24h_steps": snap.steps_pool_24h,
            "gemini_24h_steps": snap.steps_gemini_24h,
            "third_party_24h_steps": snap.steps_3p_24h,
            "effective_weighted_steps": snap.steps_effective_weighted_24h,
            "peer_prior_peak": snap.steps_peer_prior_peak,
            "peer_weight_pct": snap.steps_peer_weight_pct,
            "quota_headroom_steps": snap.steps_quota_headroom,
            "soft_over_limit": snap.steps_soft_over_limit,
            "low_quota_tightened": snap.steps_low_quota_tightened,
            "high_deg_capped": snap.steps_high_deg_capped,
            "high_deg_ref_steps": snap.steps_high_deg_ref_steps,
            "capacity_envelope": snap.steps_capacity_envelope,
            "adaptive_basis": snap.steps_adaptive_basis,
            "throttle_belief_pct": snap.steps_throttle_belief_pct,
            "ignored_deg_events": snap.steps_ignored_deg_events,
            "refuted_deg_events": snap.steps_refuted_deg_events,
            "rate_limited_hold": snap.steps_rate_limited_hold,
            "detail_lines": snap.steps_detail_lines,
        }),
    );

    payload.insert(
        "cache".into(),
        json!({
            "primary_conversation_id": snap.primary_conversation_id,
            "primary_hit_rate": opt_round_val(snap.primary_hit_rate, 2),
            "primary_hit_avg10": opt_round_val(snap.primary_hit_avg10, 2),
            "primary_hit_avg10_n": snap.primary_hit_avg10_n,
            "primary_hit_classification": snap.primary_hit_classification,
            "primary_hit_reason": snap.primary_hit_reason,
            "primary_hit_is_compact": snap.primary_hit_is_compact,
            "primary_hit_is_revert": snap.primary_hit_is_revert,
            "consec_miss": snap.max_consec_miss,
            "t1_consec_threshold": T1_CONSEC_MISS_THRESHOLD,
            "max_abnormal_recent10": snap.max_abnormal_recent10,
            "worst_recent10_hit_ratio": opt_round_val(snap.worst_recent10_hit_ratio, 4),
            "wasted_cold_tokens_total": snap.wasted_cold_tokens_total,
            "min_freshness_sec": snap.min_freshness_sec,
            "min_freshness_conv": snap.min_freshness_conv,
            "min_freshness_ctx": snap.min_freshness_ctx,
            "min_freshness_invalid_reason": snap.min_freshness_invalid_reason,
            "freshness_window_sec": snap.freshness_window_sec,
            "min_freshness_window_sec": min_fw,
            "min_freshness_rescue_sec": snap.min_freshness_rescue_sec,
            "min_freshness_expire_sec": snap.min_freshness_expire_sec,
            "min_freshness_hit_prob_pct": snap.min_freshness_hit_prob_pct,
            "min_freshness_basis": snap.min_freshness_basis,
            "min_freshness_zone": snap.min_freshness_zone,
            "expiring_soon_count": snap.expiring_soon_count,
            "large_freshness_list": large_freshness_json,
            "culprit_summary": snap.cache_culprit_summary,
        }),
    );

    payload.insert(
        "perf".into(),
        json!({
            "primary_conversation_id": snap.primary_conversation_id,
            "tps": opt_round_val(snap.primary_tps, 2),
            "tps_avg10_n": snap.primary_tps_avg10_n,
            "tps_spread_pct": opt_round_val(snap.primary_tps_spread_pct, 1),
            "tps_regime_shift": snap.primary_tps_regime_shift,
            "ttft_sec": opt_round_val(snap.primary_ttft, 2),
            "ttft_avg_sec": opt_round_val(snap.primary_ttft_avg, 2),
            "ttft_max_sec": opt_round_val(snap.primary_ttft_max, 2),
            "speed_status": snap.primary_speed_status,
            "sustained_slow": snap.primary_sustained_slow,
            "effective_slow_tps_th": clean_round(prim_tps_th, 2),
            "effective_slow_ttft_th": clean_round(prim_ttft_th, 2),
            "media_ttft_exempted": snap.primary_media_ttft_exempted,
            "large_ctx_ttft_allowance_sec": clean_round(snap.primary_large_ctx_ttft_allowance_sec, 1),
        }),
    );

    payload.insert(
        "errors_30m".into(),
        json!({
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
            "last_t2_error_ts": clean_round(last_t2_ts, 3),
            "last_t2_error_age_sec": last_t2_age_sec,
            "recent_events": recent_events_json,
            "log_session_start_ts": clean_round(log_sess_ts, 3),
            "log_session_start_local": if log_sess_ts > 0.0 {
                json!(epoch_to_iso_local(log_sess_ts))
            } else {
                Value::Null
            },
        }),
    );

    payload.insert(
        "errors_today".into(),
        json!({
            "scope_label": snap.log_scope_label,
            "503": snap.today_503,
            "timeout": snap.today_timeout,
            "403": snap.today_403,
            "retry": snap.today_retry,
            "machine_503": snap.machine_today_503,
            "machine_timeout": snap.machine_today_timeout,
            "machine_403": snap.machine_today_403,
            "machine_retry": snap.machine_today_retry,
        }),
    );

    payload.insert("models_recent".into(), Value::Array(models_recent_json));
    payload.insert("slots".into(), slots_json);
    payload.insert("alerts".into(), Value::Array(alerts_out));
    payload.insert(
        "counts".into(),
        json!({
            "active_main": main_convs.len(),
            "active_subagent": sub_convs.len(),
            "active_total": snap.active_conversations.len(),
            "total_matched_conversations": total_matched_convs,
            "total_matched_main": total_matched_main,
            "total_matched_sub": total_matched_sub,
        }),
    );

    payload.insert(
        "active_conversations".into(),
        Value::Array(
            snap.active_conversations
                .iter()
                .map(|c| serialize_conversation_summary(c, false))
                .collect(),
        ),
    );
    payload.insert(
        "carryover_conversations".into(),
        Value::Array(
            snap.carryover_conversations
                .iter()
                .map(|c| serialize_conversation_summary(c, false))
                .collect(),
        ),
    );

    if !snap.target_conversation_query.is_empty() {
        payload.insert(
            "target_conversation_query".into(),
            json!(snap.target_conversation_query),
        );
        payload.insert(
            "target_conversation_found".into(),
            json!(snap.target_conversation.is_some()),
        );
        payload.insert(
            "target_conversation".into(),
            match &snap.target_conversation {
                Some(tc) => serialize_conversation_summary(tc, true),
                None => Value::Null,
            },
        );
    } else {
        payload.insert("target_conversation".into(), Value::Null);
    }

    let raw_json =
        serde_json::to_string_pretty(&Value::Object(payload)).unwrap_or_else(|_| "{}".to_string());
    mask_email(&raw_json)
}

fn format_hit_with_cold_badge(
    hit_rate: Option<f64>,
    classification: &str,
    reason: &str,
    is_compact: bool,
) -> String {
    let Some(hr) = hit_rate else {
        return "—".to_string();
    };
    if classification == "expected_cold" {
        let badge = cold_short_badge(reason).unwrap_or("冷启");
        return format!("{hr:.1}%({badge})");
    }
    if classification == "abnormal_miss" && reason == "partial_miss" {
        let badge = cold_short_badge(reason).unwrap_or("部分失");
        return format!("{hr:.1}%({badge})");
    }
    if is_compact && classification == "hit" {
        return format!("{hr:.1}%(压缩)");
    }
    format!("{hr:.1}%")
}

/// Build a concise, email-masked plain-text health summary for sharing or CLI output.
pub fn format_text_summary(snap: &MonitorSnapshot) -> String {
    let ts_str = epoch_to_local_ymdhms(snap.generated_at);
    let hit_str = format_hit_with_cold_badge(
        snap.primary_hit_avg10.or(snap.primary_hit_rate),
        &snap.primary_hit_classification,
        &snap.primary_hit_reason,
        snap.primary_hit_is_compact,
    );
    let tps_str = match snap.primary_tps {
        Some(v) => format!("{v:.1} tok/s"),
        None => "—".to_string(),
    };
    let mut ttft_str = match snap.primary_ttft {
        Some(v) => format!("{v:.1}s"),
        None => "—".to_string(),
    };
    if let (Some(avg), Some(mx)) = (snap.primary_ttft_avg, snap.primary_ttft_max) {
        ttft_str.push_str(&format!(" (近10步均 {avg:.1}s / 峰 {mx:.1}s)"));
    }
    let acc_5h = match snap.account.five_hour_pct {
        Some(v) => format!("{v:.1}%"),
        None => "—".to_string(),
    };
    let acc_wk = match snap.account.weekly_pct {
        Some(v) => format!("{v:.0}%"),
        None => "—".to_string(),
    };

    let limit_mode = if snap.daily_steps_limit_mode.is_empty() {
        "default"
    } else {
        snap.daily_steps_limit_mode.as_str()
    };
    let limit_badge = if limit_mode != "default" && !snap.daily_steps_limit_note.is_empty() {
        format!(" [自适应·{}]", snap.daily_steps_limit_note)
    } else if limit_mode != "default" {
        " [自适应]".to_string()
    } else if !snap.daily_steps_limit_note.is_empty()
        && !snap.daily_steps_limit_note.starts_with("初始建议值")
    {
        format!(" [{}]", snap.daily_steps_limit_note)
    } else {
        String::new()
    };

    let steps_str = if let Some(eff_steps) = snap.rolling_24h_steps {
        let eff_tot = snap.total_24h_steps.unwrap_or(snap.total_today_steps);
        let mut s = format!(
            "近24h {} {}/{}{limit_badge} (主 {} / 子 {} | 近1h {}",
            snap.steps_scope_label,
            eff_steps,
            snap.daily_steps_alert,
            snap.main_24h_steps,
            snap.subagent_24h_steps,
            snap.last_1h_steps,
        );
        if snap.peak_hour_steps_24h > 0 && !snap.peak_hour_label_24h.is_empty() {
            s.push_str(&format!(
                " | 峰值 {}@{}",
                snap.peak_hour_steps_24h, snap.peak_hour_label_24h
            ));
        }
        s.push_str(&format!(" | 今日自然日 {})", snap.today_steps));
        if eff_tot > eff_steps {
            s.push_str(&format!(" · 全机 {eff_tot}"));
        }
        s
    } else {
        let mut s = format!(
            "{} {}/{}{limit_badge} (主 {} / 子 {} | 近1h {}",
            snap.steps_scope_label,
            snap.today_steps,
            snap.daily_steps_alert,
            snap.main_today_steps,
            snap.subagent_today_steps,
            snap.last_1h_steps,
        );
        if snap.peak_hour_steps_today > 0 && !snap.peak_hour_label.is_empty() {
            s.push_str(&format!(
                " | 峰值 {}@{}",
                snap.peak_hour_steps_today, snap.peak_hour_label
            ));
        }
        s.push(')');
        if snap.total_today_steps > snap.today_steps {
            s.push_str(&format!(" · 全机 {}", snap.total_today_steps));
        }
        s
    };

    let mut lines = vec![
        format!("Antigravity 实时体检摘要 ({ts_str})"),
        format!(
            "健康评级: [{}] {} | 压力: {}",
            snap.grade, snap.headline, snap.pressure
        ),
        format!("状态说明: {}", snap.sub_headline),
    ];

    if snap.is_custom_account_view {
        let online_s = if snap.account.online {
            snap.account.short_label.as_str()
        } else {
            "离线"
        };
        let resolved = if snap.resolved_account.is_empty() {
            "全机"
        } else {
            snap.resolved_account.as_str()
        };
        lines.push(format!(
            "观察视角: {resolved} ({}) | 当前在线: {online_s}",
            snap.history_range_label
        ));
    } else {
        let range_suffix = if snap.history_range != "30m" && !snap.history_range_label.is_empty() {
            format!(" | 范围 {}", snap.history_range_label)
        } else {
            String::new()
        };
        lines.push(format!(
            "当前账号: {} | 5h 额度 {acc_5h} | 周额度 {acc_wk}{range_suffix}",
            snap.account.short_label
        ));
        if !snap.account.pools.is_empty() {
            let mut pool_parts = Vec::new();
            for pname in ["gemini", "3p"] {
                if let Some(pool) = snap.account.pools.get(pname) {
                    let p5 = pool
                        .five_hour_pct
                        .map_or_else(|| "—".to_string(), |v| format!("{v:.1}%"));
                    let pw = pool
                        .weekly_pct
                        .map_or_else(|| "—".to_string(), |v| format!("{v:.0}%"));
                    let rst5 = pool
                        .five_hour_reset_at
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map_or_else(String::new, |r| format!(" (重置 {r})"));
                    let rstw = pool
                        .weekly_reset_at
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map_or_else(String::new, |r| format!(" (周重置 {r})"));
                    let cap_tag = match (pool.five_hour_pct, pool.weekly_pct) {
                        (Some(f), Some(w)) if w + 1.0 < f => " [受周额封顶]",
                        _ => "",
                    };
                    pool_parts.push(format!("{pname}: 5h {p5}{rst5} / 周 {pw}{rstw}{cap_tag}"));
                }
            }
            if !pool_parts.is_empty() {
                lines.push(format!("分池配额: {}", pool_parts.join(" | ")));
            }
        }
    }

    lines.push(format!(
        "实时性能: 平均命中 {hit_str} | 平均速度 {tps_str} | TTFT {ttft_str}"
    ));
    lines.push(format!("步数统计: {steps_str}"));
    lines.push(format!(
        "底层日志 ({} · {} / 今日): 503={}/{} | 流超时={}/{} | 403={}/{} | 代理重试={}/{}",
        snap.log_scope_label,
        snap.history_range_label,
        snap.recent_503,
        snap.today_503,
        snap.recent_timeout,
        snap.today_timeout,
        snap.recent_403,
        snap.today_403,
        snap.recent_retry,
        snap.today_retry,
    ));

    if snap.heavy_media_timeout_recent > 0 {
        lines.push(format!(
            "多图超时: 近窗 {} 次流超时归因为多图大包上传超时（已免误判红灯 T2）",
            snap.heavy_media_timeout_recent
        ));
    }
    if snap.proxy_outage_timeout_recent > 0 {
        lines.push(format!(
            "代理超时: 近窗 {} 次流超时归因为代理线路抖动超时（已免误判红灯 T2）",
            snap.proxy_outage_timeout_recent
        ));
    }
    if !snap.proxy_outage_note.is_empty() {
        lines.push(format!("代理状态: {}", snap.proxy_outage_note));
    }

    if let Some(si) = &snap.slot_inventory {
        let mut slot_line = if si.cap <= 0 {
            format!(
                "本地会话: {} 条 ({} · 无限历史) | 主对话 {} / 可清子代理 {} ({}) / 保护中 {}",
                si.total_db,
                format_bytes_human(si.total_bytes),
                si.main_count,
                si.cleanable_sub_count,
                format_bytes_human(si.cleanable_bytes),
                si.protected_sub_count,
            )
        } else {
            format!(
                "本地槽位: {}/{} ({:.0}% · 余 {}) | 主对话 {} / 可清子代理 {} ({}) / 保护中 {}",
                si.total_db,
                si.cap,
                si.usage_pct(),
                si.remaining_slots,
                si.main_count,
                si.cleanable_sub_count,
                format_bytes_human(si.cleanable_bytes),
                si.protected_sub_count,
            )
        };
        if si.unknown_count > 0 {
            slot_line.push_str(&format!(" / 未知 {}", si.unknown_count));
        }
        lines.push(slot_line);
        if si.cap > 0 && si.main_at_risk && !si.risk_message.is_empty() {
            lines.push(format!("槽位警报: {}", si.risk_message));
        }
    }

    if snap.model_stats.len() >= 2 {
        let ms_parts: Vec<String> = snap
            .model_stats
            .iter()
            .take(4)
            .map(|ms| {
                let ta = match (ms.ttft_avg_sec, ms.ttft_max_sec) {
                    (Some(a), Some(m)) => format!("均{a:.1}s/峰{m:.1}s"),
                    _ => "—".to_string(),
                };
                format!("{}({}步 TTFT {ta})", ms.model, ms.step_count)
            })
            .collect();
        lines.push(format!(
            "{}分模型 TTFT: {}",
            snap.history_range_label,
            ms_parts.join(" | ")
        ));
    }

    if !snap.carryover_conversations.is_empty() {
        let carry_parts: Vec<String> = snap
            .carryover_conversations
            .iter()
            .take(2)
            .map(|cc| {
                let ctitle = if cc.title.is_empty() {
                    String::new()
                } else {
                    format!(" {}", truncate_display_width(&cc.title, 16))
                };
                format!(
                    "↪{}{ctitle} ({} {}, 待新号首步建缓)",
                    cc.short_id,
                    cc.model,
                    format_tokens(cc.context_tokens)
                )
            })
            .collect();
        lines.push(format!("换号过渡: {}", carry_parts.join(" | ")));
    }

    if !snap.active_conversations.is_empty() {
        let main_list: Vec<&ConversationSummary> = snap
            .active_conversations
            .iter()
            .filter(|c| !c.is_subagent)
            .collect();
        let sub_list: Vec<&ConversationSummary> = snap
            .active_conversations
            .iter()
            .filter(|c| c.is_subagent)
            .collect();
        lines.push(format!(
            "活跃对话 (主对话 {} / 子代理 {}，展示近 10 步):",
            main_list.len(),
            sub_list.len()
        ));
        for c in main_list
            .iter()
            .take(6)
            .chain(sub_list.iter().take(4))
            .copied()
        {
            let tag = if c.is_subagent { "[子]" } else { "[主]" };
            let bar: String = c
                .recent_steps
                .iter()
                .map(|s| {
                    if s.classification == "abnormal_miss" && s.reason == "partial_miss" {
                        '!'
                    } else if s.classification == "abnormal_miss" {
                        '×'
                    } else if (s.is_compact || s.reason == "compact_reset") && !s.is_revert {
                        '◇'
                    } else if s.is_revert || s.classification == "expected_cold" {
                        '▒'
                    } else {
                        '█'
                    }
                })
                .collect();
            let delta_s = if c.latest_context_delta != 0 {
                format!("({})", format_delta_tokens(c.latest_context_delta))
            } else {
                String::new()
            };
            let sp = c
                .tps
                .map_or_else(String::new, |v| format!(" {v:.0}t/s"));
            let mut tf = c
                .ttft_sec
                .map_or_else(String::new, |v| format!(" TTFT {v:.1}s"));
            let valid_ttfts = c.recent_ttfts.iter().filter(|x| x.is_some()).count();
            if let (Some(avg), Some(mx)) = (c.ttft_avg_sec, c.ttft_max_sec) {
                if valid_ttfts >= 2 {
                    tf.push_str(&format!("(均{avg:.0}/峰{mx:.0}s)"));
                }
            }
            let media_s = if c.active_media_count > 0 {
                format!(
                    " {}",
                    format_media_tag(
                        c.active_media_count,
                        c.active_media_images,
                        c.active_media_videos,
                        c.active_media_audios,
                        c.active_media_docs,
                        c.active_media_bytes
                    )
                )
            } else {
                String::new()
            };
            let last_st = c.recent_steps.last();
            let c_cls = last_st.map_or("", |s| s.classification.as_str());
            let c_reason = if !c.latest_cache_reason.is_empty() {
                c.latest_cache_reason.as_str()
            } else {
                last_st.map_or("", |s| s.reason.as_str())
            };
            let c_hit_s = format_hit_with_cold_badge(
                Some(c.latest_hit_rate),
                c_cls,
                c_reason,
                last_st.is_some_and(|s| s.is_compact),
            );
            let title_s = if c.title.is_empty() {
                String::new()
            } else {
                format!(" {}", truncate_display_width(&c.title, 20))
            };
            lines.push(format!(
                "  - {tag} {}{title_s} {} {}{delta_s}{media_s} [{bar}] {c_hit_s}{tf}{sp}",
                c.short_id,
                c.model,
                format_tokens(c.context_tokens)
            ));
        }
    }

    if !snap.target_conversation_query.is_empty() {
        if let Some(tc) = &snap.target_conversation {
            let fresh_s = if !tc.freshness_invalid_reason.is_empty() {
                tc.freshness_invalid_reason.clone()
            } else {
                format_countdown(tc.freshness_remaining_sec)
            };
            let tc_last = tc.recent_steps.last();
            let tc_cls = tc_last.map_or("", |s| s.classification.as_str());
            let tc_reason = if !tc.latest_cache_reason.is_empty() {
                tc.latest_cache_reason.as_str()
            } else {
                tc_last.map_or("", |s| s.reason.as_str())
            };
            let tc_hit_s = format_hit_with_cold_badge(
                Some(tc.latest_hit_rate),
                tc_cls,
                tc_reason,
                tc_last.is_some_and(|s| s.is_compact),
            );
            let tc_media_s = if tc.active_media_count > 0 {
                format!(
                    " | 多模态 {}",
                    format_media_tag(
                        tc.active_media_count,
                        tc.active_media_images,
                        tc.active_media_videos,
                        tc.active_media_audios,
                        tc.active_media_docs,
                        tc.active_media_bytes
                    )
                )
            } else {
                String::new()
            };
            lines.push(format!(
                "定向对话 ({}): {} | 上下文 {} ({}){tc_media_s} | 缓存 {tc_hit_s} | 保鲜 {fresh_s}",
                tc.short_id,
                tc.model,
                format_tokens(tc.context_tokens),
                format_delta_tokens(tc.latest_context_delta)
            ));
        } else {
            let q = snap.target_conversation_query.trim();
            let q_disp = if q.chars().count() >= 24 && q.contains('-') {
                let head: String = q.chars().take(6).collect();
                format!("{head}…")
            } else {
                q.to_string()
            };
            lines.push(format!("定向对话 ({q_disp}): 未找到匹配记录"));
        }
    }

    if snap.wasted_cold_tokens_total > 0
        && (snap.max_consec_miss >= 1 || snap.max_abnormal_recent10 >= 2)
    {
        if snap.is_historical_rating || snap.history_range != "30m" {
            let who = if snap.cache_culprit_summary.is_empty() {
                String::new()
            } else {
                format!(" {} ", snap.cache_culprit_summary)
            };
            lines.push(format!(
                "冷算提醒: {}内{who}异常掉缓存累计多耗约 {} Token",
                snap.history_range_label,
                format_tokens(snap.wasted_cold_tokens_total)
            ));
        } else {
            lines.push(format!(
                "冷算提醒: 近 10 步异常掉缓存累计多耗约 {} Token",
                format_tokens(snap.wasted_cold_tokens_total)
            ));
        }
    }

    mask_email(&lines.join("\n"))
}

/// Build a concise email-masked long-range diagnostic report for one conversation.
pub fn format_detail_text_report(report: &ConversationDetailReport) -> String {
    let role = if report.is_subagent {
        "子代理"
    } else {
        "主对话"
    };
    let hit_ratio = match report.overall_cacheable_hit_ratio {
        Some(r) => format!("{:.1}%", r * 100.0),
        None => "—".to_string(),
    };
    let avg_t = report
        .avg_ttft_sec
        .map_or_else(|| "—".to_string(), |v| format!("{v:.1}s"));
    let p95_t = report
        .p95_ttft_sec
        .map_or_else(|| "—".to_string(), |v| format!("{v:.1}s"));
    let max_t = report
        .max_ttft_sec
        .map_or_else(|| "—".to_string(), |v| format!("{v:.1}s"));
    let avg_p = report
        .avg_tps
        .map_or_else(|| "—".to_string(), |v| format!("{v:.0} t/s"));

    let mut seen_models: HashSet<&str> = HashSet::new();
    let mut distinct_models: Vec<&str> = Vec::new();
    for pt in &report.points {
        if !pt.model.is_empty() && seen_models.insert(pt.model.as_str()) {
            distinct_models.push(pt.model.as_str());
        }
    }
    let model_overview = if distinct_models.len() >= 2 {
        let preview = distinct_models
            .iter()
            .take(4)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{} (含 {} 种模型: {preview})",
            report.model,
            distinct_models.len()
        )
    } else {
        report.model.clone()
    };

    let title_part = if report.title.is_empty() {
        report.short_id.clone()
    } else {
        format!("{} ({})", report.title, report.short_id)
    };
    let scope_part = if report.scope_label.is_empty() {
        String::new()
    } else {
        format!(" · 视角 {}", report.scope_label)
    };
    let rev_s = if report.revert_count > 0 {
        format!(" | 回溯 {} 次", report.revert_count)
    } else {
        String::new()
    };
    let tok_hit_part = match report.cacheable_token_hit_ratio {
        Some(r) => format!(" | Token命中 {r:.1}%"),
        None => String::new(),
    };

    let mut lines = vec![
        format!(
            "Antigravity 单对话长线体检 ({title_part} · {role} · {model_overview}{scope_part})"
        ),
        format!(
            "步数概况: 总计 {} 步 (今日 {} 步) | 压缩 {} 次{rev_s}",
            report.total_steps, report.today_steps, report.compact_count
        ),
        format!(
            "请求体规模: 当前 {} ({}) | 峰值 {}",
            format_tokens(report.latest_context_tokens),
            format_delta_tokens(report.latest_context_delta),
            format_tokens(report.peak_context_tokens)
        ),
        format!(
            "缓存统计: 有效命中率 {hit_ratio}{tok_hit_part} (命中 {} / 异常掉缓存 {} / 正常冷启 {})",
            report.cache_hit_steps, report.abnormal_miss_steps, report.expected_cold_steps
        ),
        format!(
            "速度统计: TTFT 均 {avg_t} / P95 {p95_t} / 峰 {max_t} | 平均速度 {avg_p}"
        ),
    ];

    let cur_pt = report.points.last();
    let peak_media_pt = report
        .points
        .iter()
        .max_by_key(|p| (p.active_media_count, p.active_media_bytes));
    if let Some(pm) = peak_media_pt {
        if pm.active_media_count > 0 {
            let cur_m_s = match cur_pt {
                Some(cp) if cp.active_media_count > 0 => format_media_tag(
                    cp.active_media_count,
                    cp.active_media_images,
                    cp.active_media_videos,
                    cp.active_media_audios,
                    cp.active_media_docs,
                    cp.active_media_bytes,
                ),
                _ => "0项".to_string(),
            };
            let peak_m_s = format_media_tag(
                pm.active_media_count,
                pm.active_media_images,
                pm.active_media_videos,
                pm.active_media_audios,
                pm.active_media_docs,
                pm.active_media_bytes,
            );
            lines.push(format!(
                "多模态载荷: 当前 {cur_m_s} / 峰值 {peak_m_s}（多模态附件每轮随请求重传会拉高 TTFT 上传耗时，引擎已自动豁免暗限速误判）"
            ));
        }
    }

    let large_ctx_allow =
        compute_large_ctx_ttft_allowance(report.latest_context_tokens, report.max_context_tokens);
    if large_ctx_allow >= 10.0 {
        lines.push(format!(
            "大上下文校准: 当前 {} 逼近压缩窗（判定自动校准 TTFT 基线 +{large_ctx_allow:.0}s，真实数值如实保留）",
            format_tokens(report.latest_context_tokens)
        ));
    }

    lines.push("最近 12 步明细（新 → 旧）:".to_string());
    let start = report.points.len().saturating_sub(12);
    for pt in report.points[start..].iter().rev() {
        let hm = if pt.timestamp > 0.0 {
            epoch_to_local_mdhms(pt.timestamp)
        } else {
            "-- --:--:--".to_string()
        };
        let t_s = pt
            .ttft_sec
            .map_or_else(|| "—".to_string(), |v| format!("{v:.1}s"));
        let p_s = pt
            .tps
            .map_or_else(|| "—".to_string(), |v| format!("{v:.0}t/s"));
        let base_tag = cache_reason_cn(&pt.reason);
        let r_tag = if matches!(pt.reason.as_str(), "cached" | "cached_diluted") {
            if pt.is_revert {
                format!("回溯·{base_tag}")
            } else if pt.is_compact {
                format!("压缩·{base_tag}")
            } else if pt.is_account_switch {
                format!("换号·{base_tag}")
            } else {
                base_tag.to_string()
            }
        } else {
            base_tag.to_string()
        };
        let m_part = if pt.active_media_count > 0 {
            format!(
                " │ {}",
                format_media_tag(
                    pt.active_media_count,
                    pt.active_media_images,
                    pt.active_media_videos,
                    pt.active_media_audios,
                    pt.active_media_docs,
                    pt.active_media_bytes
                )
            )
        } else {
            String::new()
        };
        lines.push(format!(
            "  #{:<4} {hm} │ [{}] │ {:>6} ({:>7}){m_part} │ 缓存 {:5.1}% │ 首字 {:>6} │ {:>6} [{r_tag}]",
            pt.step_index,
            pt.model,
            format_tokens(pt.total_tokens),
            format_delta_tokens(pt.context_delta),
            pt.hit_rate,
            t_s,
            p_s,
        ));
    }

    mask_email(&lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AccountQuotaInfo, DetailPoint, QuotaPoolInfo, StepRecord};
    use std::collections::HashMap;

    #[test]
    fn json_snapshot_contract_fields_conditional_keys_and_email_masking() {
        let mut pools = HashMap::new();
        pools.insert(
            "gemini".to_string(),
            QuotaPoolInfo {
                pool_name: "gemini".into(),
                five_hour_pct: Some(92.345),
                weekly_pct: Some(40.0),
                model_count: 6,
                ..Default::default()
            },
        );
        let main_c = ConversationSummary {
            conversation_id: "main-123456".into(),
            short_id: "main-1".into(),
            title: "Testing alice123@secret.org".into(),
            is_subagent: false,
            model: "Neon XHigh".into(),
            context_tokens: 180_000,
            freshness_remaining_sec: Some(120),
            freshness_window_sec: 240,
            freshness_zone: "safe".into(),
            ..Default::default()
        };
        let sub_c = ConversationSummary {
            conversation_id: "sub-999999".into(),
            short_id: "sub-99".into(),
            is_subagent: true,
            parent_conversation_id: "main-123456".into(),
            parent_title: "Parent".into(),
            subagent_role: "Researcher".into(),
            model: "Hydrogen XH".into(),
            recent_steps: vec![StepRecord {
                step_index: 1,
                timestamp: 1_700_000_000.0,
                model: "MODEL_PLACEHOLDER_M528".into(),
                total_tokens: 40_000,
                cache_read_tokens: 36_000,
                input_tokens: 4_000,
                hit_rate: 90.0,
                classification: "hit".into(),
                reason: "cached".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let snap = MonitorSnapshot {
            generated_at: 1_700_000_100.0,
            level: "orange".into(),
            grade: "WARN".into(),
            pressure: "warn".into(),
            headline: "留意预警 · Neon XHigh".into(),
            sub_headline: "偶发 1 次 503".into(),
            active_model: "Neon XHigh".into(),
            account: AccountQuotaInfo {
                email_masked: "al***3@secret.org".into(),
                short_label: "al***3".into(),
                raw_email_lower: "alice123@secret.org".into(),
                online: true,
                quota_family: "gemini".into(),
                five_hour_pct: Some(92.345),
                weekly_pct: Some(40.0),
                pools,
                ..Default::default()
            },
            daily_steps_warn: 960,
            daily_steps_alert: 1200,
            today_steps: 300,
            rolling_24h_steps: Some(420),
            active_conversations: vec![main_c.clone(), sub_c.clone()],
            target_conversation_query: "sub-99".into(),
            target_conversation: Some(sub_c),
            ..Default::default()
        };

        let raw = format_json_snapshot(&snap);
        assert!(!raw.contains("alice123@secret.org"));
        assert!(raw.contains("al***3@secret.org"));

        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["schema_version"], "1.0");
        assert_eq!(v["ok"], true);
        assert_eq!(v["exit_code"], 1);
        assert_eq!(v["account"]["clamped_by_weekly"], true);
        assert_eq!(v["account"]["effective_pct"], 40.0);
        assert!(v["account"].get("raw_email_lower").is_none());
        assert_eq!(v["steps"]["window_mode"], "rolling_24h");
        assert_eq!(v["steps"]["effective_steps"], 420);
        // Main conv does NOT have subagent-only keys; sub conv DOES
        assert!(v["active_conversations"][0].get("subagent_role").is_none());
        assert_eq!(v["active_conversations"][1]["subagent_role"], "Researcher");
        assert_eq!(v["active_conversations"][1]["parent_conversation_id"], "main-123456");
        // target_conversation_query / found present & includes recent_steps
        assert_eq!(v["target_conversation_query"], "sub-99");
        assert_eq!(v["target_conversation_found"], true);
        assert_eq!(v["target_conversation"]["recent_steps"].as_array().unwrap().len(), 1);
        // Fallback status alert populated because alerts was empty while pressure == "warn"
        assert_eq!(v["alerts"][0]["key"], "status:WARN");
        // large_freshness_list populated from non-subagent active convs
        assert_eq!(v["cache"]["large_freshness_list"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn text_summary_and_detail_report_mask_emails() {
        let snap = MonitorSnapshot {
            generated_at: 1_700_000_100.0,
            grade: "T0".into(),
            pressure: "normal".into(),
            headline: "T0 健康 · Neon XHigh".into(),
            sub_headline: "近 30 分钟缓存与底层日志均健康 owner99@example.com".into(),
            steps_scope_label: "ow***9".into(),
            log_scope_label: "ow***9".into(),
            history_range: "30m".into(),
            history_range_label: "近 30 分钟".into(),
            daily_steps_alert: 1200,
            ..Default::default()
        };
        let txt = format_text_summary(&snap);
        assert!(txt.contains("Antigravity 实时体检摘要"));
        assert!(!txt.contains("owner99@example.com"));
        assert!(txt.contains("ow***9@example.com"));

        let rep = ConversationDetailReport {
            conversation_id: "cid123456".into(),
            short_id: "cid123".into(),
            title: "排查 user88@example.com".into(),
            model: "Neon XHigh".into(),
            max_context_tokens: 512_000,
            total_steps: 2,
            today_steps: 2,
            latest_context_tokens: 400_000,
            peak_context_tokens: 400_000,
            cache_hit_steps: 1,
            expected_cold_steps: 1,
            overall_cacheable_hit_ratio: Some(1.0),
            points: vec![DetailPoint {
                step_index: 2,
                timestamp: 1_700_000_000.0,
                model: "Neon XHigh".into(),
                total_tokens: 400_000,
                context_delta: 20_000,
                cache_read_tokens: 380_000,
                input_tokens: 20_000,
                hit_rate: 95.0,
                classification: "hit".into(),
                reason: "cached".into(),
                ttft_sec: Some(6.5),
                tps: Some(88.0),
                ..Default::default()
            }],
            ..Default::default()
        };
        let dtxt = format_detail_text_report(&rep);
        assert!(dtxt.contains("Antigravity 单对话长线体检"));
        assert!(dtxt.contains("大上下文校准"));
        assert!(!dtxt.contains("user88@example.com"));
        assert!(dtxt.contains("us***8@example.com"));
    }
}
