//! Single focus resolver. The capsule bar, the speed card and the speed / cache / freshness
//! tooltips all read one `FocusView`, so the same moment never shows two different numbers.
//!
//! Focus order: pinned conversation > engine primary conversation (`primary_conversation_id`,
//! sticky selection by real user input) > first main conversation > snapshot scalars.
//! Freshness uses the focus conversation when it is a large-context one, otherwise the most
//! urgent conversation (`min_freshness_conv`).
//!
//! Core fields consumed (added to `ConversationSummary` in Wave B):
//! `hit_avg10`, `hit_avg10_n`, `tps_avg10_n`, `tps_spread_pct`, `tps_regime_shift`,
//! `freshness_rescue_sec`, `freshness_expire_sec` (T_expired window length),
//! `freshness_hit_prob_pct`, `freshness_basis`; and `MonitorSnapshot.primary_conversation_id`.

use crate::themes::{Rgb, ThemePalette};
use monitor_core::constants::{cold_short_badge, FRESHNESS_RESCUE_WINDOW_SEC};
use monitor_core::formatting::{
    compute_freshness_zone, format_freshness_bar_value_ex, format_freshness_card_header,
    format_freshness_card_main_ex, resolve_cache_visual_tier,
};
use monitor_core::models::{ConversationSummary, MonitorSnapshot};

#[derive(Debug, Clone, Default)]
pub struct FocusView<'a> {
    /// Focus conversation (None only when the snapshot has no conversation at all).
    pub conv: Option<&'a ConversationSummary>,
    #[allow(dead_code)]
    pub is_pinned: bool,
    pub model: &'a str,

    // Cache: number = 10-step cacheable token-weighted average, color = latest step tier.
    pub hit_avg10: Option<f64>,
    pub hit_avg10_n: usize,
    pub latest_hit_rate: Option<f64>,
    pub hit_classification: &'a str,
    pub hit_reason: &'a str,
    pub hit_is_compact: bool,
    pub hit_is_revert: bool,

    // Speed: number = robust 10-step average, color = fast per-step speed status.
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

    // Freshness (focus conversation if large-context, else most urgent conversation).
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

    let fresh = conv.filter(|c| has_freshness(c)).or_else(|| {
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

    /// Capsule / card cache value: 10-step average number colored by the latest step tier;
    /// a cold badge when the whole window is expected-cold.
    pub fn cache_text_and_color(&self, t: &ThemePalette) -> (String, Rgb) {
        let tier = self.cache_tier();
        let col = match tier {
            "red" => t.red,
            "purple" => t.purple,
            "orange" => t.orange,
            _ => t.green,
        };
        if let Some(avg) = self.hit_avg10 {
            return (format!("{avg:.1}%"), col);
        }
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

    /// Capsule / card speed value: robust 10-step average, orange when per-step status is slow.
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
        if self.model.is_empty() {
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
                let mut s = format!("平均速度(近10步): {v:.0} t/s");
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
        let latest = self
            .latest_tps
            .map(|v| format!(" · 最新一步 {v:.0} t/s"))
            .unwrap_or_default();
        out.push(format!("{avg}{latest}"));
        if self.tps_regime_shift {
            out.push("近 3 步速度整体换档，均值已只取新档位样本".to_string());
        }
        if self.speed_status == "slow" {
            out.push(format!("最近步速偏慢（分模型慢速线 <{:.0} t/s）", self.slow_tps_th));
        }
        let ttft = match (self.ttft, self.ttft_avg, self.ttft_max) {
            (Some(c), Some(a), Some(m)) => format!("首字 TTFT {c:.1}s · 近10步均 {a:.1}s / 峰 {m:.1}s"),
            (Some(c), _, _) => format!("首字 TTFT {c:.1}s"),
            _ => "首字 TTFT 等待采样".to_string(),
        };
        out.push(ttft);
        out
    }

    /// Plain tooltip line for the cache segment.
    pub fn cache_tooltip_line(&self) -> String {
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
