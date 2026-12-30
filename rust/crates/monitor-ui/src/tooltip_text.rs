//! Tooltip text builders covering all 7+ HUD categories and 10-step conversation breakdowns.

use crate::focus::{live_snap_elapsed_sec, resolve_focus};
use crate::themes::{Rgb, ThemePalette};
use monitor_core::constants::{cache_reason_cn, FRESHNESS_RESCUE_WINDOW_SEC, T1_CONSEC_MISS_THRESHOLD};
use monitor_core::formatting::{
    compute_freshness_zone, epoch_to_local_mdhms, format_bytes_human, format_countdown,
    format_delta_tokens, format_freshness_card_main, format_media_tag,
    format_thousands, format_tokens, resolve_cache_visual_tier,
};
use monitor_core::models::{ConversationSummary, MonitorSnapshot};

pub type TipLines = Vec<(String, Rgb, bool)>;

pub fn build_status_tooltip(snap: &MonitorSnapshot, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    let lvl_col = match snap.level.as_str() {
        "green" => t.green,
        "orange" => t.orange,
        "red" => t.red,
        _ => t.cyan,
    };
    out.push((format!("[{}] {}", snap.grade, snap.headline), lvl_col, true));
    if !snap.sub_headline.is_empty() {
        out.push((snap.sub_headline.clone(), t.text_primary, false));
    }
    if !snap.t2_recovery_note.is_empty() {
        out.push((format!("恢复进展: {}", snap.t2_recovery_note), t.cyan, false));
    }
    if !snap.proxy_outage_note.is_empty() {
        out.push((format!("代理状态: {}", snap.proxy_outage_note), t.orange, false));
    }
    if !snap.cache_culprit_summary.is_empty() {
        out.push((format!("主因定位: {}", snap.cache_culprit_summary), t.orange, false));
    }
    out.push((
        format!(
            "判定规则: T1 需连掉 ≥{} 步或近 10 步高频失效；T2 需 ≥2 次服务端 503/超时",
            T1_CONSEC_MISS_THRESHOLD
        ),
        t.text_muted,
        false,
    ));
    out
}

pub fn build_cache_tooltip(snap: &MonitorSnapshot, pinned: Option<&str>, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    let focus = resolve_focus(snap, pinned);
    let head_col = if focus.hit_avg10.is_some() { t.text_primary } else { t.orange };
    out.push((focus.cache_tooltip_line(), head_col, true));
    if !focus.hit_reason.is_empty() {
        out.push((
            format!("最新一步分类: {}", cache_reason_cn(focus.hit_reason)),
            t.cyan,
            false,
        ));
    }
    out.push((
        format!(
            "连掉步数: {} / {} (近10步最多异常 {} 次)",
            snap.max_consec_miss, T1_CONSEC_MISS_THRESHOLD, snap.max_abnormal_recent10
        ),
        if snap.max_consec_miss >= T1_CONSEC_MISS_THRESHOLD {
            t.red
        } else if snap.max_consec_miss > 0 {
            t.orange
        } else {
            t.text_secondary
        },
        false,
    ));
    if snap.wasted_cold_tokens_total > 0 {
        out.push((
            format!(
                "异常掉缓存冷算浪费: {}",
                format_tokens(snap.wasted_cold_tokens_total)
            ),
            t.orange,
            false,
        ));
    }
    out.push((
        "口径: 平均命中 = 近10步可缓存步 token 加权；首轮/切号/切模/回溯/压缩/闲置/<32K/改规为正常冷启，不计入也不误报".to_string(),
        t.text_muted,
        false,
    ));
    out
}

pub fn build_speed_tooltip(snap: &MonitorSnapshot, pinned: Option<&str>, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    let focus = resolve_focus(snap, pinned);
    let head_title = if focus.is_pinned {
        let model = if focus.model.is_empty() { snap.active_model.as_str() } else { focus.model };
        format!("平均速度与首字延迟 ({model} · 已固定)")
    } else if focus.speed_conv_count > 1 {
        if let Some(m) = focus.pooled_uniform_model {
            format!("平均速度与首字延迟 ({m} · 活跃{}对话)", focus.speed_conv_count)
        } else {
            format!("平均速度与首字延迟 (活跃{}对话综合)", focus.speed_conv_count)
        }
    } else {
        let model = if focus.model.is_empty() { snap.active_model.as_str() } else { focus.model };
        format!("平均速度与首字延迟 ({model})")
    };
    out.push((head_title, t.cyan, true));
    for (i, line) in focus.speed_tooltip_lines().into_iter().enumerate() {
        let col = if i == 0 {
            if focus.speed_status == "slow" { t.orange } else { t.text_primary }
        } else if line.contains("偏慢") {
            t.orange
        } else {
            t.text_secondary
        };
        out.push((line, col, false));
    }
    out.push((
        format!(
            "分模型慢速线 <{:.0} t/s · 首字基线 {:.0}s",
            focus.slow_tps_th, focus.slow_ttft_th
        ),
        t.text_muted,
        false,
    ));
    let (allow, media_ex) = match focus.conv {
        Some(c) => (c.large_ctx_ttft_allowance_sec, c.media_ttft_exempted),
        None => (snap.primary_large_ctx_ttft_allowance_sec, snap.primary_media_ttft_exempted),
    };
    if allow > 0.0 {
        out.push((
            format!("大上下文自适应校准: +{allow:.1}s（真实 TTFT 如实保留）"),
            t.text_muted,
            false,
        ));
    }
    if media_ex {
        out.push(("多模态大包上传已自动豁免 TTFT 暗限速误判".to_string(), t.green, false));
    }
    if !snap.model_stats.is_empty() {
        out.push(("分模型（全对话池化·近30样本）：".to_string(), t.text_secondary, true));
    }
    for ms in snap.model_stats.iter().take(4) {
        let ta = match (ms.ttft_avg_sec, ms.ttft_max_sec) {
            (Some(a), Some(m)) => format!("均{a:.1}s/峰{m:.1}s"),
            _ => "—".to_string(),
        };
        let tp = ms.tps_avg.map(|v| format!("{v:.0}t/s")).unwrap_or_else(|| "—".to_string());
        out.push((
            format!("  • {} ({}步): 平均速度 {} | TTFT {}", ms.model, ms.step_count, tp, ta),
            t.text_secondary,
            false,
        ));
    }
    out
}

pub fn build_freshness_tooltip(snap: &MonitorSnapshot, pinned: Option<&str>, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    let focus = resolve_focus(snap, pinned);
    out.push((focus.freshness_header(), t.text_primary, true));
    if snap.large_freshness_list.is_empty() {
        out.push(("当前暂无活跃大上下文主对话（≥100K）".to_string(), t.text_secondary, false));
        return out;
    }
    let live_dt = live_snap_elapsed_sec(snap);
    for fc in snap.large_freshness_list.iter().take(6) {
        let rem_live = if live_dt > 0 && fc.freshness_invalid_reason.is_empty() {
            fc.freshness_remaining_sec.map(|r| r.saturating_sub(live_dt))
        } else {
            fc.freshness_remaining_sec
        };
        let rw = if fc.freshness_expire_sec > 0 {
            fc.freshness_rescue_sec.max(0)
        } else if fc.freshness_rescue_sec > 0 {
            fc.freshness_rescue_sec
        } else {
            FRESHNESS_RESCUE_WINDOW_SEC
        };
        let zone_live = if live_dt > 0 && fc.freshness_invalid_reason.is_empty() && rem_live.is_some() {
            compute_freshness_zone(rem_live, &fc.freshness_invalid_reason, rw)
        } else {
            fc.freshness_zone.as_str()
        };
        let expire_left = rem_live.map(|rem| rem.saturating_add(rw));
        let (st_txt, col_k) = format_freshness_card_main(
            zone_live,
            rem_live,
            expire_left,
            fc.freshness_hit_prob_pct,
            fc.consec_miss,
        );
        let col = match col_k {
            "green" => t.green,
            "orange" => t.orange,
            "red" => t.red,
            _ => t.text_secondary,
        };
        let title_s = if fc.title.is_empty() {
            fc.short_id.clone()
        } else {
            format!("{} ({})", fc.title, fc.short_id)
        };
        let st_full = if zone_live == "invalid" && !fc.freshness_invalid_reason.is_empty() {
            format!("{st_txt} · {}", fc.freshness_invalid_reason)
        } else {
            st_txt
        };
        out.push((
            format!("• {title_s} · {} {} → {st_full}", fc.model, format_tokens(fc.context_tokens)),
            col,
            false,
        ));
    }
    out
}

pub fn build_account_tooltip(snap: &MonitorSnapshot, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    let acc = &snap.account;
    let status = if acc.online { "在线" } else if snap.hub_pid_alive { "连接中" } else { "离线" };
    out.push((
        format!("账号配额详情 · {} {} ({status})", acc.short_label, acc.tier_label),
        t.cyan,
        true,
    ));
    for pname in ["gemini", "3p"] {
        if let Some(p) = acc.pools.get(pname) {
            let label = if pname == "3p" { "3P 池 (Claude/GPT)" } else { "Gemini 池" };
            let p5 = p.five_hour_pct.map(|v| format!("{v:.1}%")).unwrap_or_else(|| "—".to_string());
            let pw = p.weekly_pct.map(|v| format!("{v:.0}%")).unwrap_or_else(|| "—".to_string());
            let mut line = format!("• {label}: 5h {p5} / 周 {pw}");
            if let Some(sec) = p.five_hour_reset_in_sec {
                line.push_str(&format!(" | 5h重置 {}", format_countdown(Some(sec.max(0)))));
            }
            if let Some(burn) = p.burn_pct_per_hour {
                if burn > 0.01 {
                    line.push_str(&format!(" | 燃速 {burn:.1}%/h"));
                }
            }
            if let Some(eta) = p.eta_exhaust_sec {
                let eta_s = if eta > 0 && eta < 60 {
                    "<1m".to_string()
                } else {
                    format_countdown(Some((eta / 60) * 60))
                };
                line.push_str(&format!(" | 预计耗尽 {eta_s}"));
            }
            out.push((line, if p.will_exhaust_before_reset { t.orange } else { t.text_primary }, false));
        }
    }
    if !snap.available_accounts.is_empty() {
        out.push((
            format!("本机已记录账号 ({}): {}", snap.available_accounts.len(), snap.available_accounts.join(", ")),
            t.text_muted,
            false,
        ));
    }
    out
}

pub fn build_steps_tooltip(snap: &MonitorSnapshot, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    let eff = snap.rolling_24h_steps.unwrap_or(snap.today_steps);
    out.push((
        format!(
            "近 24h 步数压力 ({})：{}/{}（预警线 {}）",
            snap.steps_scope_label, eff, snap.daily_steps_alert, snap.daily_steps_warn
        ),
        t.text_primary,
        true,
    ));
    out.push((
        format!(
            "构成: 主对话 {} / 子代理 {} | 近1h {} | 今日自然日 {}",
            snap.main_24h_steps, snap.subagent_24h_steps, snap.last_1h_steps, snap.today_steps
        ),
        t.text_secondary,
        false,
    ));
    if !snap.daily_steps_limit_note.is_empty() {
        out.push((format!("自适应说明: {}", snap.daily_steps_limit_note), t.cyan, false));
    }
    if snap.steps_capacity_envelope > 0 || !snap.steps_adaptive_basis.is_empty() {
        let basis = match snap.steps_adaptive_basis.as_str() {
            "envelope" => "本号已验证包络",
            "peer_lift" => "同级多号托高",
            "throttled" => "真限流收紧",
            "cold_prior" => "冷启先验",
            "quota_tight" => "低额度收紧",
            "" | "default" => "默认建议值",
            other => other,
        };
        let env = if snap.steps_capacity_envelope > 0 {
            format!("本号已验证 {} · ", format_thousands(snap.steps_capacity_envelope as u64))
        } else {
            String::new()
        };
        out.push((
            format!("容量包络: {env}依据 {basis} · 上限 {}", format_thousands(snap.daily_steps_alert.max(0) as u64)),
            t.text_primary,
            false,
        ));
    }
    if snap.steps_throttle_belief_pct > 0 {
        out.push((
            format!("真限流置信度 {}%（干净运行会逐小时自愈）", snap.steps_throttle_belief_pct),
            if snap.steps_throttle_belief_pct >= 50 { t.orange } else { t.text_secondary },
            false,
        ));
    }
    if snap.steps_ignored_deg_events > 0 || snap.steps_refuted_deg_events > 0 {
        out.push((
            format!(
                "已忽略假降级 {} 条 · 事后证伪 {} 条",
                snap.steps_ignored_deg_events, snap.steps_refuted_deg_events
            ),
            t.text_muted,
            false,
        ));
    }
    if snap.steps_rate_limited_hold {
        out.push(("平稳保护生效：单日回落上限 15%，保护线暂托稳不骤降".to_string(), t.cyan, false));
    }
    for dl in snap.steps_detail_lines.iter().take(5) {
        out.push((format!("  {dl}"), t.text_muted, false));
    }
    out
}

pub fn build_slots_tooltip(snap: &MonitorSnapshot, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    if let Some(ref si) = snap.slot_inventory {
        let head = if si.cap <= 0 {
            format!("本地会话盘点：{} 条（{} · 无限历史）", si.total_db, format_bytes_human(si.total_bytes))
        } else {
            format!(
                "本地槽位：{}/{} ({:.0}% · 余 {})",
                si.total_db, si.cap, si.usage_pct(), si.remaining_slots
            )
        };
        out.push((head, if si.main_at_risk { t.red } else { t.text_primary }, true));
        out.push((
            format!(
                "主对话 {}（永久保护） | 可清子代理 {} ({}) | 保护中 {} | 未知 {}",
                si.main_count,
                si.cleanable_sub_count,
                format_bytes_human(si.cleanable_bytes),
                si.protected_sub_count,
                si.unknown_count
            ),
            t.text_secondary,
            false,
        ));
        if !si.risk_message.is_empty() {
            out.push((si.risk_message.clone(), t.orange, false));
        }
    }
    out
}

pub fn build_conversation_tooltip(c: &ConversationSummary, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    let role = if c.is_subagent { "[子代理]" } else { "[主对话]" };
    let title = if c.title.is_empty() {
        c.short_id.clone()
    } else {
        format!("{} ({})", c.title, c.short_id)
    };
    out.push((format!("{role} {title} · {}", c.model), t.cyan, true));
    let mut meta = format!(
        "上下文 {} ({}) | 总计 {} 步 | 近10步异常 {} / 可缓存 {}",
        format_tokens(c.context_tokens),
        format_delta_tokens(c.latest_context_delta),
        c.total_step_count,
        c.abnormal_in_recent10,
        c.cacheable_in_recent10
    );
    if c.active_media_count > 0 {
        let tag = format_media_tag(
            c.active_media_count,
            c.active_media_images,
            c.active_media_videos,
            c.active_media_audios,
            c.active_media_docs,
            c.active_media_bytes,
        );
        meta.push_str(&format!(" | 多模态 {tag}"));
    }
    out.push((meta, t.text_primary, false));
    let hit_avg_s = c
        .hit_avg10
        .map(|v| format!("{v:.1}%"))
        .unwrap_or_else(|| "冷启".to_string());
    let tps_avg_s = c
        .tps
        .map(|v| format!("{v:.0} t/s"))
        .unwrap_or_else(|| "—".to_string());
    out.push((
        format!("近10步: 平均命中 {hit_avg_s} · 平均速度 {tps_avg_s}"),
        t.text_primary,
        false,
    ));
    if let Some(ref ptitle) = (!c.parent_title.is_empty()).then_some(&c.parent_title) {
        out.push((format!("所属主对话: {ptitle}"), t.text_muted, false));
    }
    if c.recent_steps.is_empty() {
        out.push(("最近 10 步：暂无采样步骤".to_string(), t.text_muted, false));
    } else {
        out.push(("最近 10 步逐条明细（新 → 旧）：".to_string(), t.text_secondary, true));
        for (idx, st) in c.recent_steps.iter().rev().take(10).enumerate() {
            let tier = resolve_cache_visual_tier(&st.classification, &st.reason, st.is_compact, st.is_revert);
            let col = match tier {
                "red" => t.red,
                "purple" => t.purple,
                "orange" => t.orange,
                _ => t.green,
            };
            // Tail-align each parallel slice independently so length mismatch never shifts TTFT/TPS across steps
            let ttft_s = c
                .recent_ttfts
                .len()
                .checked_sub(1 + idx)
                .and_then(|i| c.recent_ttfts.get(i))
                .and_then(|v| *v)
                .filter(|v| v.is_finite())
                .map(|v| format!("{v:.1}s"))
                .unwrap_or_else(|| "—".to_string());
            let tps_s = c
                .recent_tps_list
                .len()
                .checked_sub(1 + idx)
                .and_then(|i| c.recent_tps_list.get(i))
                .and_then(|v| *v)
                .filter(|v| v.is_finite())
                .map(|v| format!("{v:.0}t/s"))
                .unwrap_or_else(|| "—".to_string());
            let line = format!(
                "#{:<4} {} │ {} ({}) │ 缓存 {:5.1}% [{}] │ TTFT {} │ {}",
                st.step_index,
                epoch_to_local_mdhms(st.timestamp),
                format_tokens(st.total_tokens),
                format_delta_tokens(st.context_delta),
                st.hit_rate,
                cache_reason_cn(&st.reason),
                ttft_s,
                tps_s
            );
            out.push((line, col, false));
        }
    }
    out.push(("单击打开长线 3 图体检窗 · 右键可固定聚焦/复制".to_string(), t.text_muted, false));
    out
}

fn strip_leading_hms_bracket(s: &str) -> &str {
    let trimmed = s.trim();
    let b = trimmed.as_bytes();
    if b.len() >= 10
        && b[0] == b'['
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3] == b':'
        && b[4].is_ascii_digit()
        && b[5].is_ascii_digit()
        && b[6] == b':'
        && b[7].is_ascii_digit()
        && b[8].is_ascii_digit()
        && b[9] == b']'
    {
        return trimmed[10..].trim_start();
    }
    trimmed
}

pub fn build_log_cell_tooltip(snap: &MonitorSnapshot, category: &str, t: &ThemePalette) -> TipLines {
    let mut out = Vec::new();
    let title = match category {
        "503" => "503 服务端繁忙明细",
        "timeout" => "请求流超时明细",
        "403" => "403 权限/风控明细",
        _ => "网络重试明细",
    };
    let evs = snap.recent_events_by_cat.get(category);
    let has_evs = evs.is_some_and(|l| !l.is_empty());
    let heading = if has_evs {
        format!("{title}（单击复制）")
    } else {
        title.to_string()
    };
    out.push((heading, t.cyan, true));
    if let Some(list) = evs {
        if !list.is_empty() {
            for ev in list.iter().rev().take(8) {
                let mut tag = String::new();
                if ev.is_heavy_media_timeout {
                    tag = "[大包媒体豁免] ".to_string();
                } else if ev.is_proxy_outage_timeout {
                    tag = "[代理断流豁免] ".to_string();
                }
                let col = if ev.is_heavy_media_timeout || ev.is_proxy_outage_timeout {
                    t.orange
                } else if category == "403" || category == "503" {
                    t.red
                } else {
                    t.text_primary
                };
                let clean_summary = strip_leading_hms_bracket(&ev.summary);
                let mut parts: Vec<String> = Vec::new();
                let mod_s = ev.model.trim();
                if !mod_s.is_empty() && !clean_summary.contains(mod_s) {
                    parts.push(mod_s.to_string());
                }
                if !clean_summary.is_empty() {
                    parts.push(clean_summary.to_string());
                }
                let detail = if parts.is_empty() {
                    title.to_string()
                } else {
                    parts.join(" · ")
                };
                out.push((
                    format!("{} {tag}{detail}", epoch_to_local_mdhms(ev.timestamp)),
                    col,
                    false,
                ));
            }
            return out;
        }
    }
    out.push(("当前观测窗口内无该类日志记录".to_string(), t.text_secondary, false));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::themes::get_base_theme;
    use monitor_core::models::LogEvent;

    #[test]
    fn log_cell_tooltip_strips_duplicate_hms_timestamp() {
        let mut snap = MonitorSnapshot::default();
        snap.recent_events_by_cat.insert(
            "403".to_string(),
            vec![LogEvent {
                timestamp: 1_796_969_215.588,
                category: "403".to_string(),
                summary: "[14:06:55] 403 账号核验挑战 (Verify your account)".to_string(),
                event_key: "log:403:1:abcd".to_string(),
                model: "Neon XHigh".to_string(),
                is_verify_challenge_403: true,
                ..Default::default()
            }],
        );
        let t = get_base_theme("obsidian_dark");
        let lines = build_log_cell_tooltip(&snap, "403", &t);
        assert_eq!(lines.len(), 2);
        let row = &lines[1].0;
        assert!(!row.contains("[14:06:55]"), "duplicate [HH:MM:SS] leaked: {row}");
        assert!(row.contains("Neon XHigh · 403 账号核验挑战 (Verify your account)"));
    }
}
