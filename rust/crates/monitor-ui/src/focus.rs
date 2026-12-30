//! Focus resolver shared by the capsule bar, mid-cards and tooltips so the same moment never
//! shows conflicting numbers.
//!
//! Semantics:
//! - Default (not pinned):
//!   - Cache hit rate & speed (TPS / TTFT) aggregate across ALL active conversations in the current
//!     view window (each conversation's recent 10 steps pooled: token-weighted hit rate, sample-
//!     weighted average speed), instead of locking onto a single lowest or arbitrary conversation.
//!   - Freshness ALWAYS tracks the most urgent (lowest remaining time / invalidated) large-context
//!     conversation in the active scope (`large_freshness_list` / `min_freshness_conv`).
//! - Explicitly pinned (`pinned_cid` via row right-click):
//!   - Cache, speed and (if large-context) freshness lock onto that pinned conversation.

use crate::themes::{Rgb, ThemePalette};
use monitor_core::constants::{cold_short_badge, FRESHNESS_RESCUE_WINDOW_SEC};
use monitor_core::formatting::{
    compute_freshness_zone, format_freshness_bar_value_ex, format_freshness_card_header,
    format_freshness_card_main_ex, resolve_cache_visual_tier,
};
use monitor_core::models::{ConversationSummary, MonitorSnapshot};

#[derive(Debug, Clone, Default)]
pub struct FocusView<'a> {
    /// Focus conversation (pinned conversation, or primary conversation for fallback metadata).
    pub conv: Option<&'a ConversationSummary>,
    pub is_pinned: bool,
    /// True when cache / speed represent a multi-conversation active-scope aggregate.
    pub is_pooled: bool,
    pub hit_conv_count: usize,
    pub speed_conv_count: usize,
    /// Non-empty when all pooled speed conversations share one model label.
    pub pooled_uniform_model: Option<&'a str>,
    pub max_consec_miss: usize,
    pub model: &'a str,

    // Cache: number = 10-step cacheable token-weighted average (active-scope pooled unless pinned).
    pub hit_avg10: Option<f64>,
    pub hit_avg10_n: usize,
    pub latest_hit_rate: Option<f64>,
    pub hit_classification: &'a str,
    pub hit_reason: &'a str,
    pub hit_is_compact: bool,
    pub hit_is_revert: bool,

    // Speed: number = active-scope pooled 10-step average (or single pinned conversation).
    pub tps_avg10: Option<f64>,
    pub tps_avg10_n: usize,
    pub tps_spread_pct: Option<f64>,
    pub tps_regime_shift: bool,
    pub latest_tps: Option<f64>,
    pub speed_status: &'a str,
    pub slow_tps_th: f64,
    pub slow_ttft_th: f64,
    pub ttft: Option<f64>,
    pub ttft_avg: Option<f64>,
    pub ttft_max: Option<f64>,

    // Freshness: always the most urgent active large-context conversation (unless explicitly pinned).
    pub fresh_conv: Option<&'a ConversationSummary>,
    pub freshness_zone: &'a str,
    pub freshness_remaining_sec: Option<i64>,
    pub freshness_window_sec: i64,
    pub freshness_rescue_sec: i64,
    pub freshness_expire_sec: i64,
    pub freshness_hit_prob_pct: Option<u8>,
    pub freshness_basis: &'a str,
    pub freshness_invalid_reason: &'a str,
    pub consec_miss: usize,
}

fn find_conv<'a>(snap: &'a MonitorSnapshot, cid: &str) -> Option<&'a ConversationSummary> {
    if cid.is_empty() {
        return None;
    }
    snap.active_conversations
        .iter()
        .find(|c| c.conversation_id == cid)
}

fn has_freshness(c: &ConversationSummary) -> bool {
    c.freshness_remaining_sec.is_some()
        || !c.freshness_invalid_reason.is_empty()
        || !c.freshness_zone.is_empty()
}

/// Real-time elapsed whole seconds since `snap.generated_at` for smooth 1-second UI countdowns
/// without increasing background engine poll frequency. Returns 0 for historical/offline/test snapshots.
pub fn live_snap_elapsed_sec(snap: &MonitorSnapshot) -> i64 {
    if snap.is_historical_rating || snap.is_custom_account_view || snap.grade == "IDLE" {
        return 0;
    }
    if !snap.generated_at.is_finite() || snap.generated_at < 1_000_000_000.0 {
        return 0;
    }
    let now = monitor_core::formatting::now_epoch_f64();
    let diff = now - snap.generated_at;
    if diff.is_finite() && (0.0..=30.0).contains(&diff) {
        diff.floor() as i64
    } else {
        0
    }
}

/// Resolve the single focus. `pinned_cid` comes from UI state; a stale pin (conversation no longer
/// listed) silently falls back to the primary conversation.
pub fn resolve_focus<'a>(snap: &'a MonitorSnapshot, pinned_cid: Option<&str>) -> FocusView<'a> {
    let pinned = pinned_cid.and_then(|pid| find_conv(snap, pid));
    let conv = pinned
        .or_else(|| find_conv(snap, &snap.primary_conversation_id))
        .or_else(|| snap.active_conversations.iter().find(|c| !c.is_subagent))
        .or_else(|| snap.active_conversations.first());

    let mut v = FocusView {
        conv,
        is_pinned: pinned.is_some(),
        max_consec_miss: snap.max_consec_miss,
        ..Default::default()
    };

    if let Some(c) = conv {
        let last = c.recent_steps.last();
        v.model = c.model.as_str();
        v.hit_avg10 = c.hit_avg10;
        v.hit_avg10_n = c.hit_avg10_n;
        v.latest_hit_rate = Some(c.latest_hit_rate);
        v.hit_classification = last.map(|s| s.classification.as_str()).unwrap_or("");
        v.hit_reason = if !c.latest_cache_reason.is_empty() {
            c.latest_cache_reason.as_str()
        } else {
            last.map(|s| s.reason.as_str()).unwrap_or("")
        };
        v.hit_is_compact = last.is_some_and(|s| s.is_compact);
        v.hit_is_revert = last.is_some_and(|s| s.is_revert);
        v.tps_avg10 = c.tps;
        v.tps_avg10_n = c.tps_avg10_n;
        v.tps_spread_pct = c.tps_spread_pct;
        v.tps_regime_shift = c.tps_regime_shift;
        v.latest_tps = c.recent_tps_list.last().copied().flatten();
        v.speed_status = c.speed_status.as_str();
        v.slow_tps_th = c.effective_slow_tps_th;
        v.slow_ttft_th = c.effective_slow_ttft_th;
        v.ttft = c.ttft_sec;
        v.ttft_avg = c.ttft_avg_sec;
        v.ttft_max = c.ttft_max_sec;
        if pinned.is_some() {
            v.hit_conv_count = if c.hit_avg10.is_some() { 1 } else { 0 };
            v.speed_conv_count = if c.tps.is_some() { 1 } else { 0 };
        }
    } else {
        // Legacy scalar fallback (no conversation listed).
        v.model = snap.active_model.as_str();
        v.latest_hit_rate = snap.primary_hit_rate;
        v.hit_avg10 = snap.primary_hit_avg10.or(snap.primary_hit_rate);
        v.hit_avg10_n = snap.primary_hit_avg10_n;
        v.hit_classification = snap.primary_hit_classification.as_str();
        v.hit_reason = snap.primary_hit_reason.as_str();
        v.hit_is_compact = snap.primary_hit_is_compact;
        v.hit_is_revert = snap.primary_hit_is_revert;
        v.tps_avg10 = snap.primary_tps;
        v.tps_avg10_n = snap.primary_tps_avg10_n;
        v.tps_spread_pct = snap.primary_tps_spread_pct;
        v.tps_regime_shift = snap.primary_tps_regime_shift;
        v.speed_status = snap.primary_speed_status.as_str();
        v.slow_tps_th = snap.primary_effective_slow_tps_th;
        v.slow_ttft_th = snap.primary_effective_slow_ttft_th;
        v.ttft = snap.primary_ttft;
        v.ttft_avg = snap.primary_ttft_avg;
        v.ttft_max = snap.primary_ttft_max;
    }

    // Default (unpinned) mode: aggregate cache hit rate & speed across ALL active conversations'
    // recent 10 steps rather than locking onto one single conversation.
    if pinned.is_none() && !snap.active_conversations.is_empty() {
        let active = &snap.active_conversations;
        // 1. Token-weighted cache hit average across all active conversations' recent 10 steps
        let mut tot_cr: i128 = 0;
        let mut tot_tok: i128 = 0;
        let mut tot_hit_steps: usize = 0;
        let mut hit_convs: usize = 0;
        for c in active {
            let mut c_cr: i128 = 0;
            let mut c_tok: i128 = 0;
            let mut c_n: usize = 0;
            for st in &c.recent_steps {
                if st.classification == "expected_cold" {
                    continue;
                }
                let denom = st.cache_read_tokens.max(0) + st.input_tokens.max(0);
                if denom <= 0 {
                    continue;
                }
                c_cr += st.cache_read_tokens.max(0) as i128;
                c_tok += denom as i128;
                c_n += 1;
            }
            if c_n > 0 && c_tok > 0 {
                tot_cr += c_cr;
                tot_tok += c_tok;
                tot_hit_steps += c_n;
                hit_convs += 1;
            }
        }
        if tot_tok > 0 && tot_hit_steps > 0 {
            v.hit_avg10 = Some(((tot_cr as f64) * 100.0 / (tot_tok as f64)).clamp(0.0, 100.0));
            v.hit_avg10_n = tot_hit_steps;
            v.hit_conv_count = hit_convs;
        } else {
            // Fallback when synthetic snapshots omit recent_steps but provide per-conv hit_avg10
            let mut w_sum = 0.0_f64;
            let mut w_tot = 0usize;
            let mut hc = 0usize;
            for c in active {
                if let Some(h) = c.hit_avg10 {
                    if h.is_finite() {
                        let w = c.hit_avg10_n.max(1);
                        w_sum += h * (w as f64);
                        w_tot += w;
                        hc += 1;
                    }
                }
            }
            if w_tot > 0 {
                v.hit_avg10 = Some((w_sum / (w_tot as f64)).clamp(0.0, 100.0));
                v.hit_avg10_n = w_tot;
                v.hit_conv_count = hc;
            }
        }

        // 2. Sample-weighted average speed & pooled TTFT across all active conversations
        let mut tps_w_sum = 0.0_f64;
        let mut tps_w_tot = 0usize;
        let mut slow_w_tot = 0usize;
        let mut spd_convs = 0usize;
        let mut uniform_model: Option<&'a str> = None;
        let mut mixed_models = false;
        let mut tps_vals: Vec<f64> = Vec::new();
        let mut ttft_sum = 0.0_f64;
        let mut ttft_cnt = 0usize;
        let mut ttft_max_v: Option<f64> = None;

        for c in active {
            if let Some(tp) = c.tps {
                if tp.is_finite() && tp > 0.0 {
                    let w = c.tps_avg10_n.max(1);
                    tps_w_sum += tp * (w as f64);
                    tps_w_tot += w;
                    if c.speed_status == "slow" {
                        slow_w_tot += w;
                    }
                    spd_convs += 1;
                    tps_vals.push(tp);
                    if !c.model.is_empty() {
                        match uniform_model {
                            None => uniform_model = Some(c.model.as_str()),
                            Some(prev) if prev != c.model.as_str() => mixed_models = true,
                            _ => {}
                        }
                    }
                }
            }
            let mut added_step_ttft = false;
            for tv in c.recent_ttfts.iter().flatten() {
                if tv.is_finite() && *tv > 0.0 {
                    ttft_sum += *tv;
                    ttft_cnt += 1;
                    ttft_max_v = Some(ttft_max_v.map_or(*tv, |m| m.max(*tv)));
                    added_step_ttft = true;
                }
            }
            if !added_step_ttft {
                if let Some(ta) = c.ttft_avg_sec.or(c.ttft_sec) {
                    if ta.is_finite() && ta > 0.0 {
                        ttft_sum += ta;
                        ttft_cnt += 1;
                        ttft_max_v = Some(ttft_max_v.map_or(ta, |m| m.max(ta)));
                    }
                }
            }
        }
        if tps_w_tot > 0 {
            let avg_tps = tps_w_sum / (tps_w_tot as f64);
            v.tps_avg10 = Some(avg_tps);
            v.tps_avg10_n = tps_w_tot;
            v.speed_conv_count = spd_convs;
            v.pooled_uniform_model = if mixed_models { None } else { uniform_model };
            if spd_convs > 1 {
                v.speed_status = if slow_w_tot * 2 >= tps_w_tot { "slow" } else { "ok" };
                v.tps_regime_shift = false;
                // Spread across active conversations when pooled
                tps_vals.sort_by(|a, b| a.total_cmp(b));
                let med = tps_vals[tps_vals.len() / 2];
                if med > 0.0 {
                    let mut devs: Vec<f64> = tps_vals.iter().map(|x| (x - med).abs()).collect();
                    devs.sort_by(|a, b| a.total_cmp(b));
                    let mad = devs[devs.len() / 2];
                    v.tps_spread_pct = Some(((mad / med) * 100.0 * 10.0).round() / 10.0);
                }
            }
        }
        if ttft_cnt > 0 {
            v.ttft_avg = Some(ttft_sum / (ttft_cnt as f64));
            v.ttft_max = ttft_max_v;
        }
        v.is_pooled = v.hit_conv_count > 1 || v.speed_conv_count > 1;
    }

    // Freshness ALWAYS tracks the most urgent active large-context conversation unless the user
    // explicitly pinned a specific large-context conversation.
    let fresh = pinned.filter(|c| has_freshness(c)).or_else(|| {
        snap.large_freshness_list
            .iter()
            .find(|c| {
                !snap.min_freshness_conv.is_empty()
                    && (c.short_id == snap.min_freshness_conv
                        || c.conversation_id == snap.min_freshness_conv)
            })
            .or_else(|| snap.large_freshness_list.first())
    });
    v.fresh_conv = fresh;
    if let Some(fc) = fresh {
        v.freshness_zone = fc.freshness_zone.as_str();
        v.freshness_remaining_sec = fc.freshness_remaining_sec;
        v.freshness_window_sec = fc.freshness_window_sec;
        v.freshness_rescue_sec = fc.freshness_rescue_sec;
        v.freshness_expire_sec = fc.freshness_expire_sec;
        v.freshness_hit_prob_pct = fc.freshness_hit_prob_pct;
        v.freshness_basis = fc.freshness_basis.as_str();
        v.freshness_invalid_reason = fc.freshness_invalid_reason.as_str();
        v.consec_miss = fc.consec_miss;
    } else {
        v.freshness_zone = snap.min_freshness_zone.as_str();
        v.freshness_remaining_sec = snap.min_freshness_sec;
        v.freshness_window_sec = snap.min_freshness_window_sec;
        v.freshness_rescue_sec = snap.min_freshness_rescue_sec;
        v.freshness_expire_sec = snap.min_freshness_expire_sec;
        v.freshness_hit_prob_pct = snap.min_freshness_hit_prob_pct;
        v.freshness_basis = snap.min_freshness_basis.as_str();
        v.freshness_invalid_reason = snap.min_freshness_invalid_reason.as_str();
        if !v.freshness_invalid_reason.is_empty() {
            v.consec_miss = snap.max_consec_miss;
        }
    }
    let live_dt = live_snap_elapsed_sec(snap);
    if live_dt > 0 && v.freshness_invalid_reason.is_empty() {
        if let Some(rem) = v.freshness_remaining_sec {
            let adj = rem.saturating_sub(live_dt);
            v.freshness_remaining_sec = Some(adj);
            let rw = if v.freshness_expire_sec > 0 {
                v.freshness_rescue_sec.max(0)
            } else if v.freshness_rescue_sec > 0 {
                v.freshness_rescue_sec
            } else {
                FRESHNESS_RESCUE_WINDOW_SEC
            };
            v.freshness_zone = compute_freshness_zone(Some(adj), v.freshness_invalid_reason, rw);
        }
    }
    if v.freshness_zone.is_empty()
        && (v.freshness_remaining_sec.is_some() || !v.freshness_invalid_reason.is_empty())
    {
        let rw = if v.freshness_rescue_sec > 0 {
            v.freshness_rescue_sec
        } else {
            FRESHNESS_RESCUE_WINDOW_SEC
        };
        v.freshness_zone = compute_freshness_zone(
            v.freshness_remaining_sec,
            v.freshness_invalid_reason,
            rw,
        );
    }
    v
}

impl<'a> FocusView<'a> {
    fn cache_tier(&self) -> &'static str {
        let eff_rev = self.hit_is_revert || self.hit_reason == "revert_reset";
        let eff_cmp = (self.hit_is_compact || self.hit_reason == "compact_reset") && !eff_rev;
        resolve_cache_visual_tier(self.hit_classification, self.hit_reason, eff_cmp, eff_rev)
    }

    /// Capsule / card cache value: active-scope pooled 10-step average (or single pinned conv).
    pub fn cache_text_and_color(&self, t: &ThemePalette) -> (String, Rgb) {
        if let Some(avg) = self.hit_avg10 {
            let col = if !self.is_pinned && self.hit_conv_count > 1 {
                if self.max_consec_miss >= 3 {
                    t.red
                } else if avg < 85.0 || self.max_consec_miss == 2 {
                    t.orange
                } else {
                    t.green
                }
            } else {
                match self.cache_tier() {
                    "red" => t.red,
                    "purple" => t.purple,
                    "orange" => t.orange,
                    _ => t.green,
                }
            };
            return (format!("{avg:.1}%"), col);
        }
        let tier = self.cache_tier();
        let col = match tier {
            "red" => t.red,
            "purple" => t.purple,
            "orange" => t.orange,
            _ => t.green,
        };
        if self.conv.is_none() && self.latest_hit_rate.is_none() {
            return ("—".to_string(), t.text_secondary);
        }
        let eff_rev = self.hit_is_revert || self.hit_reason == "revert_reset";
        let fallback = if tier == "purple" {
            "压缩冷"
        } else if eff_rev {
            "回溯冷"
        } else {
            "冷启"
        };
        let badge = cold_short_badge(self.hit_reason).unwrap_or(fallback).to_string();
        let badge_col = if tier == "green" { t.orange } else { col };
        (badge, badge_col)
    }

    /// Capsule / card speed value: active-scope pooled 10-step average, orange when slow.
    pub fn speed_text_and_color(&self, t: &ThemePalette) -> (String, Rgb) {
        match self.tps_avg10 {
            Some(v) => (
                if v >= 1000.0 {
                    format!("{:.1}k/s", v / 1000.0)
                } else {
                    format!("{v:.0} t/s")
                },
                if self.speed_status == "slow" { t.orange } else { t.cyan },
            ),
            None => ("— t/s".to_string(), t.text_muted),
        }
    }

    /// Speed card title.
    pub fn speed_card_title(&self) -> String {
        if self.is_pinned {
            if self.model.is_empty() {
                "平均速度与首字 · 已固定".to_string()
            } else {
                format!("平均速度与首字 · {} (已固定)", self.model)
            }
        } else if self.speed_conv_count > 1 {
            if let Some(m) = self.pooled_uniform_model {
                format!("平均速度与首字 · {m} (活跃{}对话)", self.speed_conv_count)
            } else {
                format!("平均速度与首字 · 活跃{}对话综合", self.speed_conv_count)
            }
        } else if self.model.is_empty() {
            "平均速度与首字".to_string()
        } else {
            format!("平均速度与首字 · {}", self.model)
        }
    }

    /// Plain tooltip lines for the speed segment (caller applies colors).
    pub fn speed_tooltip_lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(4);
        let avg = match self.tps_avg10 {
            Some(v) => {
                let mut s = if !self.is_pinned && self.speed_conv_count > 1 {
                    format!("活跃范围平均速度({}对话·近10步): {v:.0} t/s", self.speed_conv_count)
                } else {
                    format!("平均速度(近10步): {v:.0} t/s")
                };
                if let Some(sp) = self.tps_spread_pct {
                    s.push_str(&format!(" ±{sp:.0}%"));
                }
                if self.tps_avg10_n > 0 {
                    s.push_str(&format!("（{} 样本）", self.tps_avg10_n));
                }
                s
            }
            None => "平均速度(近10步): 暂无有效样本".to_string(),
        };
        let latest = if self.is_pinned || self.speed_conv_count <= 1 {
            self.latest_tps
                .map(|v| format!(" · 最新一步 {v:.0} t/s"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        out.push(format!("{avg}{latest}"));
        if self.tps_regime_shift {
            out.push("近 3 步速度整体换档，均值已只取新档位样本".to_string());
        }
        if self.speed_status == "slow" {
            out.push(format!("最近步速偏慢（分模型慢速线 <{:.0} t/s）", self.slow_tps_th));
        }
        let ttft = match (self.ttft, self.ttft_avg, self.ttft_max) {
            (Some(c), Some(a), Some(m)) => format!("首字 TTFT {c:.1}s · 近10步均 {a:.1}s / 峰 {m:.1}s"),
            (None, Some(a), Some(m)) => format!("首字 TTFT 近10步均 {a:.1}s / 峰 {m:.1}s"),
            (Some(c), _, _) => format!("首字 TTFT {c:.1}s"),
            _ => "首字 TTFT 等待采样".to_string(),
        };
        out.push(ttft);
        out
    }

    /// Plain tooltip line for the cache segment.
    pub fn cache_tooltip_line(&self) -> String {
        if !self.is_pinned && self.hit_conv_count > 1 {
            if let Some(avg) = self.hit_avg10 {
                return format!(
                    "活跃范围平均命中({}对话 · 近10步共 {} 步): {avg:.1}%",
                    self.hit_conv_count, self.hit_avg10_n
                );
            }
        }
        match (self.hit_avg10, self.latest_hit_rate) {
            (Some(avg), Some(latest)) => format!(
                "平均命中(近10步可缓存 {} 步): {avg:.1}% · 最新一步 {latest:.1}%",
                self.hit_avg10_n
            ),
            (Some(avg), None) => format!("平均命中(近10步): {avg:.1}%"),
            (None, _) => "近10步均为预期冷启（首轮/压缩/闲置回温），暂无可评估命中".to_string(),
        }
    }

    /// Capsule freshness value (prefix `FRESHNESS_BAR_PREFIX` drawn separately in grey).
    pub fn freshness_bar(&self) -> (String, &'static str) {
        format_freshness_bar_value_ex(
            self.freshness_zone,
            self.freshness_remaining_sec,
            self.freshness_hit_prob_pct,
            self.consec_miss,
            self.freshness_invalid_reason,
        )
    }

    /// Remaining seconds until the expired line (`T_expired - elapsed`).
    pub fn freshness_expire_remaining_sec(&self) -> Option<i64> {
        let rw = if self.freshness_expire_sec > 0 {
            self.freshness_rescue_sec.max(0)
        } else if self.freshness_rescue_sec > 0 {
            self.freshness_rescue_sec
        } else {
            FRESHNESS_RESCUE_WINDOW_SEC
        };
        self.freshness_remaining_sec
            .map(|rem| rem.saturating_add(rw))
    }

    /// Freshness card main value.
    pub fn freshness_card(&self) -> (String, &'static str) {
        format_freshness_card_main_ex(
            self.freshness_zone,
            self.freshness_remaining_sec,
            self.freshness_expire_remaining_sec(),
            self.freshness_hit_prob_pct,
            self.consec_miss,
            self.freshness_invalid_reason,
        )
    }

    /// Freshness card header.
    pub fn freshness_header(&self) -> String {
        let t_exp = if self.freshness_expire_sec > 0 {
            Some(self.freshness_expire_sec)
        } else if self.freshness_rescue_sec > 0 {
            Some(self.freshness_window_sec + self.freshness_rescue_sec)
        } else {
            None
        };
        format_freshness_card_header(self.freshness_window_sec, t_exp, self.freshness_basis)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monitor_core::models::StepRecord;

    fn mk_step(cr: i64, inp: i64) -> StepRecord {
        StepRecord {
            classification: "hit".to_string(),
            reason: "cached".to_string(),
            cache_read_tokens: cr,
            input_tokens: inp,
            ..Default::default()
        }
    }

    #[test]
    fn unpinned_pools_active_cache_and_speed_while_freshness_picks_most_urgent() {
        let c_low = ConversationSummary {
            conversation_id: "cid-low".into(),
            short_id: "cidlow".into(),
            model: "Neon XHigh".into(),
            hit_avg10: Some(88.0),
            hit_avg10_n: 1,
            latest_hit_rate: 88.0,
            recent_steps: vec![mk_step(88_000, 12_000)],
            tps: Some(130.0),
            tps_avg10_n: 5,
            speed_status: "ok".into(),
            freshness_zone: "safe".into(),
            freshness_remaining_sec: Some(450),
            freshness_window_sec: 480,
            freshness_rescue_sec: 90,
            freshness_expire_sec: 570,
            ..Default::default()
        };
        let c_high = ConversationSummary {
            conversation_id: "cid-high".into(),
            short_id: "cidhig".into(),
            model: "Neon XHigh".into(),
            hit_avg10: Some(98.0),
            hit_avg10_n: 1,
            latest_hit_rate: 98.0,
            recent_steps: vec![mk_step(98_000, 2_000)],
            tps: Some(210.0),
            tps_avg10_n: 5,
            speed_status: "ok".into(),
            freshness_zone: "warn".into(),
            freshness_remaining_sec: Some(35),
            freshness_window_sec: 480,
            freshness_rescue_sec: 90,
            freshness_expire_sec: 570,
            ..Default::default()
        };
        let snap = MonitorSnapshot {
            active_conversations: vec![c_low.clone(), c_high.clone()],
            large_freshness_list: vec![c_high, c_low],
            primary_conversation_id: "cid-low".into(),
            min_freshness_conv: "cidhig".into(),
            ..Default::default()
        };

        let f = resolve_focus(&snap, None);
        assert!(f.is_pooled);
        assert!((f.hit_avg10.unwrap() - 93.0).abs() < 1e-6);
        assert!((f.tps_avg10.unwrap() - 170.0).abs() < 1e-6);
        assert_eq!(f.fresh_conv.unwrap().conversation_id, "cid-high");
        assert_eq!(f.freshness_remaining_sec, Some(35));

        let fp = resolve_focus(&snap, Some("cid-low"));
        assert!(fp.is_pinned);
        assert!((fp.hit_avg10.unwrap() - 88.0).abs() < 1e-6);
        assert!((fp.tps_avg10.unwrap() - 130.0).abs() < 1e-6);
        assert_eq!(fp.fresh_conv.unwrap().conversation_id, "cid-low");
        assert_eq!(fp.freshness_remaining_sec, Some(450));
    }
}
