"""Lazy hover tooltips, timeline copy, conversation row interactions, and detail launcher."""

from __future__ import annotations

import datetime
import re
import time
import tkinter as tk
from typing import Any, Dict, List, Optional

from core.log_monitor import (
    CACHE_REASON_CN_MAP,
    MonitorSnapshot,
    compute_adaptive_daily_steps_limits,
    format_delta_tokens,
    format_media_size,
    format_media_tag,
    format_model_name,
    format_tokens,
    truncate_display_width,
)
from core.slot_manager import SlotInventorySnapshot, format_bytes_human
from ui.capsule._compat import facade_attr
from ui.capsule.formatters import (
    FRESHNESS_RESCUE_WINDOW_SEC,
    MONO_FONT,
    _CACHE_REASON_CN_FALLBACK,
    _LOG_CELL_TITLES,
    _format_beijing_reset_clock,
    _format_duration_short,
    _resolve_reset_remaining_sec,
    focus_cache_tooltip_line,
    focus_freshness_header,
    focus_speed_tooltip_lines,
    format_freshness_status,
    resolve_focus,
)
from core.monitor.formatting import format_freshness_card_main
from ui.detail_window import ConversationDetailWindow
from ui.win32_topmost import _apply_win11_rounded_corners, _get_virtual_screen_bounds


class CapsuleTooltipsMixin:
    """Lazy tooltip builders/renderers and conversation row click/context/detail handlers."""

    # ------------------------------------------------------------------ Lazy hover tooltips
    @property
    def _status_hover_text(self) -> str:
        if self._status_hover_override is not None:
            return self._status_hover_override
        if self._latest_snapshot is None:
            return ""
        return self._build_status_tooltip_text(self._latest_snapshot)

    @_status_hover_text.setter
    def _status_hover_text(self, value: str) -> None:
        self._status_hover_override = value

    @property
    def _cache_hover_text(self) -> str:
        if self._cache_hover_override is not None:
            return self._cache_hover_override
        if self._latest_snapshot is None:
            return ""
        return self._build_cache_tooltip_text(self._latest_snapshot)

    @_cache_hover_text.setter
    def _cache_hover_text(self, value: str) -> None:
        self._cache_hover_override = value

    @property
    def _acc_hover_text(self) -> str:
        if self._acc_hover_override is not None:
            return self._acc_hover_override
        if self._latest_snapshot is None:
            return ""
        return self._build_account_tooltip_text(self._latest_snapshot)

    @_acc_hover_text.setter
    def _acc_hover_text(self, value: str) -> None:
        self._acc_hover_override = value

    @property
    def _steps_hover_text(self) -> str:
        if self._steps_hover_override is not None:
            return self._steps_hover_override
        if self._latest_snapshot is None:
            return ""
        return self._build_steps_tooltip_text(self._latest_snapshot)

    @_steps_hover_text.setter
    def _steps_hover_text(self, value: str) -> None:
        self._steps_hover_override = value

    @property
    def _slots_hover_text(self) -> str:
        if self._slots_hover_override is not None:
            return self._slots_hover_override
        if self._latest_snapshot is None or self._latest_snapshot.slot_inventory is None:
            return ""
        return self._build_slots_tooltip_text(self._latest_snapshot.slot_inventory)

    @_slots_hover_text.setter
    def _slots_hover_text(self, value: str) -> None:
        self._slots_hover_override = value

    @property
    def _speed_hover_text(self) -> str:
        if self._speed_hover_override is not None:
            return self._speed_hover_override
        if self._latest_snapshot is None:
            return ""
        return self._build_model_stats_tooltip_text(self._latest_snapshot)

    @_speed_hover_text.setter
    def _speed_hover_text(self, value: str) -> None:
        self._speed_hover_override = value

    @property
    def _fresh_hover_text(self) -> str:
        if self._fresh_hover_override is not None:
            return self._fresh_hover_override
        if self._latest_snapshot is None:
            return ""
        return self._build_freshness_tooltip_text(
            self._latest_snapshot.large_freshness_list,
            self._latest_snapshot.freshness_window_sec,
        )

    @_fresh_hover_text.setter
    def _fresh_hover_text(self, value: str) -> None:
        self._fresh_hover_override = value

    def _build_status_tooltip_text(self, snap: MonitorSnapshot) -> str:
        grade_explain = {
            "T0": "运行健康，缓存命中与响应速度都在正常范围内",
            "WARN": "检测到轻微波动或提醒项，建议留意后续变化",
            "T1": "出现连续掉缓存，重复冷启动会明显消耗额度",
            "T2": "服务端繁忙或请求超时，当前可能处于限流排队",
            "T3": "收到 403 权限拒绝，请核查账号状态",
            "WAIT": "客户端运行中，正在等待下一拍状态数据",
            "IDLE": "当前未检测到 Antigravity 运行，已暂停实时告警",
        }.get(snap.grade, "正在监控当前运行状态")
        lines = [
            f"当前整体状态: {snap.headline}",
            f"  人话说明: {grade_explain}",
        ]
        if snap.sub_headline:
            lines.append(f"  补充摘要: {snap.sub_headline}")
        if snap.t2_recovery_note:
            lines.append(f"  恢复观察: {snap.t2_recovery_note}")
        if getattr(snap, "proxy_outage_note", ""):
            lines.append(f"  代理线路: {snap.proxy_outage_note}")
        return "\n".join(lines)

    def _show_status_tooltip(self, event: tk.Event) -> None:
        if self._closing:
            return
        text = self._status_hover_text
        if text:
            self._show_text_tooltip(text, event)

    def _build_cache_tooltip_text(self, snap: MonitorSnapshot) -> str:
        focus = resolve_focus(snap, self._pinned_conv_id)
        conv = focus.conv
        reason = focus.hit_reason
        if focus.is_pinned and conv is not None:
            target_s = f"已聚焦对话 {conv.short_id}" + (f" ({truncate_display_width(conv.title, 18)})" if conv.title else "")
        elif conv is not None:
            target_s = f"当前主对话 {conv.short_id} ({focus.model})" if focus.model else f"当前主对话 {conv.short_id}"
        else:
            target_s = f"当前主对话 ({snap.active_model})" if snap.active_model else "当前主对话"
        reason_cn = CACHE_REASON_CN_MAP.get(reason, _CACHE_REASON_CN_FALLBACK.get(reason, reason or "待采样"))
        explain_map = {
            "cached": "已有历史前缀顺利复用，请求既快又省额度。",
            "cached_diluted": "已有前缀已完整命中，比例偏低仅因本步新输入内容较多。",
            "small_ctx": "当前对话内容还不到 32K 缓存门槛，达到后会自动建缓。",
            "first_cacheable": "本步首次跨过 32K 正在建立缓存，下一拍起就会命中。",
            "account_switch": "刚刚切换了账号，服务端缓存按账号隔离，本步重新建缓属正常现象。",
            "model_switch": "刚刚切换了模型，新模型会独立重建缓存，下一拍起恢复命中。",
            "compact_reset": "刚刚做完上下文压缩，旧前缀重新整理，下一拍起恢复高命中。",
            "revert_reset": "刚刚回退了对话进度，需要重建该分叉点后的缓存。",
            "rule_change": "全局规则发生改动，本步自动重新预热前缀。",
            "idle_rewarm": "距离上次发言较久，缓存已自然冷却，本步属于正常重新预热。",
            "partial_miss": "只命中了一小部分前缀，大部分历史缓存丢失，属于异常掉缓存。",
            "abnormal_zero": "本应命中的历史缓存完全没用上，属于异常掉缓存。",
        }
        lines = [
            f"缓存状态（{target_s}）:",
            f"  {focus_cache_tooltip_line(focus)}",
            f"  最新一步分类: {reason_cn}",
        ]
        if reason in explain_map:
            lines.append(f"  说明: {explain_map[reason]}")
        if snap.wasted_cold_tokens_total > 0:
            lines.append(f"  冷算损耗: 近期异常掉缓存额外多耗约 {format_tokens(snap.wasted_cold_tokens_total)} 输入")
        lines.append("  口径: 平均命中 = 近10步可缓存步 token 加权，预期冷启不计入；颜色跟随最新一步")
        return "\n".join(lines)

    def _show_cache_tooltip(self, event: tk.Event) -> None:
        if self._closing:
            return
        text = self._cache_hover_text
        if text:
            self._show_text_tooltip(text, event)

    def _build_account_tooltip_text(self, snap: MonitorSnapshot) -> str:
        acc = snap.account
        now_ts = float(snap.generated_at or time.time())
        tier_label, _tier_short = self._resolve_account_tier(snap)
        tier_part = f" · {tier_label} 档" if tier_label else ""
        if acc.online:
            head = f"在线账号: {acc.short_label or '已登录'}{tier_part}"
        elif getattr(snap, "hub_pid_alive", False):
            head = "账号状态: Antigravity 连接中，等待额度回报"
        else:
            head = "账号状态: 当前离线"
        lines = [head]
        if snap.is_custom_account_view:
            lines.append(f"  当前视角: 正在回看 {snap.resolved_account or '全机'}（{snap.history_range_label}），下方仍显示本机在线账号额度")

        def _append_pool_lines(
            title: str,
            p5h: Optional[float],
            pwk: Optional[float],
            rst5_in: Optional[int],
            rst5_iso: Optional[str],
            rstw_in: Optional[int],
            rstw_iso: Optional[str],
            burn_h: Optional[float],
            eta_s: Optional[int],
            will_exh: bool,
            wk_pace: Optional[float],
        ) -> None:
            if p5h is None and pwk is None:
                return
            lines.append(f"  {title}:")
            if p5h is not None:
                rem5 = _resolve_reset_remaining_sec(rst5_in, rst5_iso, now_ts)
                rem5_s = _format_duration_short(rem5)
                bj5 = _format_beijing_reset_clock(rst5_iso, rem5, now_ts)
                rst5_tail = ""
                if rem5_s and bj5:
                    rst5_tail = f"（约 {rem5_s} 后重置 · 北京时间 {bj5}）"
                elif rem5_s:
                    rst5_tail = f"（约 {rem5_s} 后重置）"
                elif bj5:
                    rst5_tail = f"（北京时间 {bj5} 重置）"
                lines.append(f"    5 小时余量: {p5h:.1f}%{rst5_tail}")
            if burn_h is not None:
                if float(burn_h) > 0.05:
                    eta_str = _format_duration_short(eta_s)
                    if will_exh and eta_str:
                        lines.append(f"    ⚡ 重置前可能用完: 当前约 {burn_h:.1f}%/小时，预计约 {eta_str} 后用完 5 小时额度，早于下次重置时间")
                    elif eta_str:
                        cap_note = (
                            "（实际受周额封顶）"
                            if (pwk is not None and p5h is not None and float(pwk) + 1.0 < float(p5h))
                            else ""
                        )
                        lines.append(f"    当前消耗速度: 约 {burn_h:.1f}%/小时，按此节奏 5 小时额度预计可持续约 {eta_str}{cap_note}")
                    else:
                        lines.append(f"    当前消耗速度: 约 {burn_h:.1f}%/小时")
                else:
                    lines.append("    当前消耗速度: 平稳（近期几乎无扣减）")
            if pwk is not None:
                remw = _resolve_reset_remaining_sec(rstw_in, rstw_iso, now_ts)
                remw_s = _format_duration_short(remw)
                bjw = _format_beijing_reset_clock(rstw_iso, remw, now_ts)
                rstw_tail = ""
                if remw_s and bjw:
                    rstw_tail = f"（约 {remw_s} 后重置 · 北京时间 {bjw}）"
                elif remw_s:
                    rstw_tail = f"（约 {remw_s} 后重置）"
                elif bjw:
                    rstw_tail = f"（北京时间 {bjw} 重置）"
                lines.append(f"    本周余量: {pwk:.1f}%{rstw_tail}")
                if p5h is not None and float(pwk) + 1.0 < float(p5h):
                    lines.append(
                        f"    受周额封顶: 本周余量 ({pwk:.1f}%) 低于 5 小时余量 ({p5h:.1f}%)，实际可用上限以周额为准"
                    )
                if wk_pace is not None and float(wk_pace) >= 1.5:
                    used_pct = max(0.0, 100.0 - float(pwk))
                    elapsed_pct = 0.0
                    if remw is not None:
                        elapsed_pct = max(0.0, min(100.0, ((7.0 * 86400.0 - float(remw)) / (7.0 * 86400.0)) * 100.0))
                    if elapsed_pct > 0.5:
                        lines.append(
                            f"    本周消耗偏快 ({wk_pace:.1f}倍速): 本周进度已过 {elapsed_pct:.0f}%，已用周额 {used_pct:.0f}%，周末前可能偏紧"
                        )
                    else:
                        lines.append(f"    本周消耗偏快 ({wk_pace:.1f}倍速): 照此节奏周末前可能偏紧")

        pools = getattr(acc, "pools", None) or {}
        has_pool_rendered = False
        if isinstance(pools, dict) and pools:
            for pname, plabel in (("gemini", "Gemini 池"), ("3p", "Claude / GPT 池")):
                p = pools.get(pname)
                if p is not None and (p.five_hour_pct is not None or p.weekly_pct is not None):
                    has_pool_rendered = True
                    _append_pool_lines(
                        plabel,
                        p.five_hour_pct,
                        p.weekly_pct,
                        getattr(p, "five_hour_reset_in_sec", None),
                        getattr(p, "five_hour_reset_at", None),
                        getattr(p, "weekly_reset_in_sec", None),
                        getattr(p, "weekly_reset_at", None),
                        getattr(p, "burn_pct_per_hour", None),
                        getattr(p, "eta_exhaust_sec", None),
                        bool(getattr(p, "will_exhaust_before_reset", False)),
                        getattr(p, "weekly_pace_ratio", None),
                    )
        if not has_pool_rendered and (acc.five_hour_pct is not None or acc.weekly_pct is not None):
            fam_lbl = "Claude / GPT 池" if str(getattr(acc, "quota_family", "gemini")).lower() == "3p" else "Gemini 池"
            _append_pool_lines(
                fam_lbl,
                acc.five_hour_pct,
                acc.weekly_pct,
                getattr(acc, "five_hour_reset_in_sec", None),
                getattr(acc, "five_hour_reset_at", None),
                getattr(acc, "weekly_reset_in_sec", None),
                getattr(acc, "weekly_reset_at", None),
                getattr(acc, "burn_pct_per_hour", None),
                getattr(acc, "eta_exhaust_sec", None),
                bool(getattr(acc, "will_exhaust_before_reset", False)),
                getattr(acc, "weekly_pace_ratio", None),
            )
        if len(lines) == 1:
            lines.append("  暂无在线额度数据，待客户端连接后自动显示双池余量与重置时间。")
        return "\n".join(lines)

    def _show_acc_tooltip(self, event: tk.Event) -> None:
        if self._closing:
            return
        text = self._acc_hover_text
        if text:
            self._show_text_tooltip(text, event)

    def _build_steps_tooltip_text(self, snap: MonitorSnapshot) -> str:
        mode = getattr(snap, "daily_steps_limit_mode", "default")
        note = getattr(snap, "daily_steps_limit_note", "") or "初始建议值"
        base_alert = int(getattr(snap, "daily_steps_base_alert", 1200) or 1200)
        hist_peak = int(getattr(snap, "account_hist_safe_peak", 0) or 0)
        has_24h = getattr(snap, "rolling_24h_steps", None) is not None
        eff_steps = int(snap.rolling_24h_steps or 0) if has_24h else int(snap.today_steps)
        eff_main = int(getattr(snap, "main_24h_steps", 0)) if has_24h else int(snap.main_today_steps)
        eff_sub = int(getattr(snap, "subagent_24h_steps", 0)) if has_24h else int(snap.subagent_today_steps)
        eff_total = (
            int(snap.total_24h_steps)
            if (has_24h and getattr(snap, "total_24h_steps", None) is not None)
            else int(snap.total_today_steps)
        )
        eff_tot_main = int(getattr(snap, "total_main_24h_steps", 0)) if has_24h else int(snap.total_main_today_steps)
        eff_tot_sub = int(getattr(snap, "total_subagent_24h_steps", 0)) if has_24h else int(snap.total_subagent_today_steps)
        eff_pk_steps = int(getattr(snap, "peak_hour_steps_24h", 0)) if has_24h else int(snap.peak_hour_steps_today)
        eff_pk_label = getattr(snap, "peak_hour_label_24h", "") if has_24h else snap.peak_hour_label
        detail_lines = [str(s).strip() for s in (getattr(snap, "steps_detail_lines", ()) or ()) if str(s).strip()]
        peer_peak = int(getattr(snap, "steps_peer_prior_peak", 0) or 0)
        peer_weight = int(getattr(snap, "steps_peer_weight_pct", 0) or 0)
        eff_weighted = int(getattr(snap, "steps_effective_weighted_24h", 0) or 0)
        gem_24h = int(getattr(snap, "steps_gemini_24h", 0) or 0)
        p3_24h = int(getattr(snap, "steps_3p_24h", 0) or 0)
        quota_headroom = getattr(snap, "steps_quota_headroom", None)
        soft_over = bool(getattr(snap, "steps_soft_over_limit", False))
        low_q_tight = bool(getattr(snap, "steps_low_quota_tightened", False))
        tier_label, _tier_short = self._resolve_account_tier(snap)

        lines = [
            f"近 24h 请求步数保护线 ({snap.steps_scope_label}):",
            f"  24h 步数: {eff_steps} / {snap.daily_steps_alert} 步（提醒线 {snap.daily_steps_warn} / 保护线 {snap.daily_steps_alert} · 初始基准 {base_alert}）",
        ]
        if detail_lines:
            for dl in detail_lines[:5]:
                lines.append(f"  · {dl}")
            if hist_peak > 0 and not any(str(hist_peak) in dl for dl in detail_lines):
                lines.append(f"  · 近期稳跑记录约 {hist_peak} 步（越近的日子权重越高）")
        else:
            lines.append(f"  调整依据: {note}" + (f"（近期稳跑记录约 {hist_peak} 步）" if hist_peak > 0 else ""))
            if peer_weight > 0 and peer_peak > 0:
                t_name = tier_label or "同档位"
                lines.append(f"  同级参考: 结合同为 {t_name} 账号的近期表现（约 {peer_peak} 步，占 {peer_weight}% 参考）")
            if low_q_tight:
                lines.append("  额度保护: 当前 5 小时或本周余量偏低，已主动收紧提醒线保护额度")
            if soft_over:
                lines.append("  状态提醒: 当前 24 小时步数较多，但剩余额度充裕且状态健康，可放心继续")
            if quota_headroom is not None and int(quota_headroom) >= 0:
                lines.append(f"  余量估算: 按当前消耗速度，5 小时余量预计还可跑约 {int(quota_headroom)} 步")
            if eff_steps > 0 and eff_weighted > int(eff_steps * 1.25):
                lines.append(f"  算力折算: 近期冷启动/大输入较多，实际算力消耗约折合 {eff_weighted} 步")

        if gem_24h > 0 or p3_24h > 0:
            lines.append(f"  分池统计: Gemini {gem_24h} 步 / Claude·GPT {p3_24h} 步")
        cap_env = int(getattr(snap, "steps_capacity_envelope", 0) or 0)
        ad_basis = str(getattr(snap, "steps_adaptive_basis", "") or "")
        if cap_env > 0 or ad_basis:
            basis_cn = {
                "envelope": "本号已验证包络",
                "peer_lift": "同级多号托高",
                "throttled": "真限流收紧",
                "cold_prior": "冷启先验",
                "quota_tight": "低额度收紧",
                "default": "默认建议值",
            }.get(ad_basis, ad_basis or "默认建议值")
            env_part = f"本号已验证 {cap_env:,} · " if cap_env > 0 else ""
            lines.append(f"  容量包络: {env_part}依据 {basis_cn} · 上限 {int(snap.daily_steps_alert):,}")
        belief_pct = int(getattr(snap, "steps_throttle_belief_pct", 0) or 0)
        if belief_pct > 0:
            lines.append(f"  真限流置信度: {belief_pct}%（干净运行会逐小时自愈）")
        ign_n = int(getattr(snap, "steps_ignored_deg_events", 0) or 0)
        ref_n = int(getattr(snap, "steps_refuted_deg_events", 0) or 0)
        if ign_n > 0 or ref_n > 0:
            lines.append(f"  降级自愈: 已忽略假降级 {ign_n} 条 · 事后证伪 {ref_n} 条")
        if bool(getattr(snap, "steps_rate_limited_hold", False)):
            lines.append("  平稳保护生效: 单日回落上限 15%，保护线暂托稳不骤降")
        lines.append(f"  近24h拆解: 主对话 {eff_main} 步 / 子代理 {eff_sub} 步 │ 近 1h {snap.last_1h_steps} 步")
        if eff_pk_steps > 0 and eff_pk_label:
            lines.append(f"  峰值时段: {eff_pk_label} ({eff_pk_steps} 步)")
        lines.append(
            f"  今日自然日: {snap.today_steps} 步（主 {snap.main_today_steps} / 子 {snap.subagent_today_steps}，0 点起算对照）"
        )
        if eff_total > eff_steps:
            lines.append(f"  全机近24h: {eff_total} 步（主 {eff_tot_main} / 子 {eff_tot_sub}）")
        has_cur_deg = bool(getattr(snap, "current_24h_has_degradation", False))
        high_deg_capped = bool(getattr(snap, "steps_high_deg_capped", False))
        high_deg_ref = int(getattr(snap, "steps_high_deg_ref_steps", 0) or 0)
        if (
            snap.history_range == "30m"
            and not snap.is_historical_rating
            and not snap.is_custom_account_view
            and snap.grade == "T0"
            and mode != "adaptive_down"
            and not has_cur_deg
            and not low_q_tight
            and not high_deg_capped
            and snap.resolved_account
            and eff_steps > max(base_alert, snap.daily_steps_alert)
        ):
            tier_norm = str(getattr(snap, "account_tier_norm", "") or "")
            try:
                from core.adaptive_steps import compute_adaptive_steps_v2
                sim_now = float(getattr(snap, "observed_at", 0.0) or time.time())
                sim_h = int((sim_now - 48 * 3600.0) // 3600.0)
                sim_res = compute_adaptive_steps_v2(
                    int(self.config.get("daily_steps_warn", 960)),
                    base_alert,
                    {sim_h: {"steps": eff_steps}},
                    now_ts=sim_now,
                    account_tier=tier_norm,
                )
                next_alert = int(sim_res.alert_limit)
            except Exception:
                _, next_alert, _, _, _ = compute_adaptive_daily_steps_limits(
                    int(self.config.get("daily_steps_warn", 960)),
                    base_alert,
                    [{"date": "2026-01-01", "safe_steps": eff_steps, "degraded_at": None}],
                )
            if next_alert > snap.daily_steps_alert:
                lines.append(f"  沉淀预告: 当前 24h 已健康跑至 {eff_steps} 步，待本批步数完整退出 24h 窗后自动上调保护线至 {next_alert} 步")
        elif (
            high_deg_capped
            and high_deg_ref > 0
            and not low_q_tight
            and eff_steps > snap.daily_steps_alert
        ):
            lines.append(f"  解除条件: 连续健康跑过 {high_deg_ref} 步后将自动解除高位异常保护")
        elif mode == "default" and not detail_lines:
            lines.append("  说明: 仅依据已沉淀的稳跑记录自动调整，当前窗口超线仍友好提醒而不盲目追高")
        return "\n".join(lines)

    def _show_steps_tooltip(self, event: tk.Event) -> None:
        if self._closing:
            return
        text = self._steps_hover_text
        if text:
            self._show_text_tooltip(text, event)

    def _build_slots_tooltip_text(self, inv: SlotInventorySnapshot) -> str:
        auto_enabled = bool(self.config.get("slot_auto_clean_enabled", False))
        mode_map = {"recycle": "Windows 系统回收站（可还原）", "archive": "tar+SHA256 归档后删除", "delete": "直接删除"}
        mode_s = mode_map.get(str(self.config.get("slot_clean_mode", "recycle")), "系统回收站")
        if inv.cap <= 0:
            auto_s = "开启（离线或在线每 30m 温和自动清理超期子代理）" if auto_enabled else "已关闭（默认，可按需手动一键清理）"
            lines = [
                "本地会话存储与磁盘减负（Antigravity v2.35+ 默认无限历史 · 点击展开明细）:",
                f"  本地会话: 共 {inv.total_db} 条（约 {format_bytes_human(inv.total_bytes)} · 不限上限）",
                f"  主对话: {inv.main_count} 条（永久保护，绝不自动清理）",
                f"  可清理子代理 (>{inv.protect_age_min}m): {inv.cleanable_sub_count} 条（可释放约 {format_bytes_human(inv.cleanable_bytes)}）",
                f"  保护中子代理: {inv.protected_sub_count} 条（30m 硬下限不可突破；30m 外可清 {inv.cleanable_30m_count} 条）",
            ]
        else:
            auto_s = "开启（离线空闲 / 高水位自动让位）" if auto_enabled else "已关闭"
            lines = [
                f"Antigravity 本机 {inv.cap} 会话槽位池（旧版上限兼容模式 · 点击展开完整明细）:",
                f"  当前占用: {inv.total_db} / {inv.cap} ({inv.usage_pct:.0f}% · 安全余量 {inv.headroom} 槽 · 约 {format_bytes_human(inv.total_bytes)})",
                f"  主对话: {inv.main_count} 条（永久保护，绝不自动清理）",
                f"  可清理子代理 (>{inv.protect_age_min}m): {inv.cleanable_sub_count} 条（约 {format_bytes_human(inv.cleanable_bytes)}）",
                f"  保护中子代理: {inv.protected_sub_count} 条（30m 硬下限不可突破；30m 外可清 {inv.cleanable_30m_count} 条）",
            ]
        if inv.unknown_count > 0:
            lines.append(f"  未知 .db: {inv.unknown_count} 条（不在摘要库中，保守跳过）")
        lines.append(f"  清理策略: {mode_s} │ 自动清理: {auto_s}")
        if inv.last_auto_clean_summary:
            lines.append(f"  最近清理: {inv.last_auto_clean_summary}")
        if inv.cap > 0 and inv.main_at_risk and inv.risk_headline:
            lines.append(f"  ⚠ 风险提醒: {inv.risk_headline}")
        return "\n".join(lines)

    def _show_slots_tooltip(self, event: tk.Event) -> None:
        if self._closing:
            return
        text = self._slots_hover_text
        if text:
            self._show_text_tooltip(text, event)

    def _ttft_color(self, sec: Optional[float]) -> str:
        t = self.theme
        if sec is None:
            return t["text_muted"]
        if sec >= 90.0:
            return t["red"]
        if sec >= 45.0:
            return t["orange"]
        if sec >= 15.0:
            return t["cyan"]
        return t["green"]

    def _build_model_stats_tooltip_text(self, snap: MonitorSnapshot) -> str:
        lines: List[str] = []
        focus = resolve_focus(snap, self._pinned_conv_id)
        lines.append(f"平均速度与首字延迟 ({focus.model or snap.active_model or '—'}):")
        for fl in focus_speed_tooltip_lines(focus):
            lines.append(f"  {fl}")
        if focus.speed_status == "slow":
            lines.append("响应偏慢: 首字等待偏久或生成变慢，可能正在排队或限速（已自动按模型基线校准）")
        elif focus.speed_status == "ok":
            lines.append("速度正常: 首字等待与生成速度均在当前模型正常范围内")
        fc = focus.conv
        media_exempt = (
            bool(getattr(fc, "media_ttft_exempted", False))
            if fc is not None
            else bool(getattr(snap, "primary_media_ttft_exempted", False))
        )
        if media_exempt:
            lines.append("  多模态说明: 当前对话含图片/附件上传耗时，已自动放宽首字判定")
        large_allow = float(
            (getattr(fc, "large_ctx_ttft_allowance_sec", 0.0) if fc is not None else getattr(snap, "primary_large_ctx_ttft_allowance_sec", 0.0))
            or 0.0
        )
        if large_allow >= 10.0:
            lines.append(f"  大上下文校准: 上下文偏大，首字判定基线已自动放宽 +{large_allow:.0f}s")
        if snap.model_stats:
            lines.append(f"{snap.history_range_label}分模型实测（全对话池化·近30样本，{snap.log_scope_label}）:")
            for ms in snap.model_stats[:6]:
                ttft_s = (
                    f"均 {ms.ttft_avg_sec:4.1f}s / 峰 {ms.ttft_max_sec:4.1f}s"
                    if (ms.ttft_avg_sec is not None and ms.ttft_max_sec is not None)
                    else "TTFT 待采样"
                )
                tps_s = f"均速 {ms.tps_avg:3.0f}t/s" if ms.tps_avg is not None else "均速  — "
                cacheable = ms.hit_count + ms.abnormal_miss_count
                hit_s = f"{(ms.hit_count / cacheable) * 100:4.0f}%" if cacheable > 0 else "  — "
                post_s = f" │ 503后+{ms.steps_after_last_t2}步" if ms.steps_after_last_t2 > 0 else ""
                cal_s = " [大窗校准]" if getattr(ms, "main_large_ctx_calibrated", False) else ""
                lines.append(f"  {ms.model:<12} │ {ms.step_count:>2}步 │ 命中 {hit_s} │ TTFT {ttft_s} │ {tps_s}{post_s}{cal_s}")
        if snap.t2_recovery_note:
            lines.append(f"恢复判定: {snap.t2_recovery_note}")
        if getattr(snap, "proxy_outage_note", ""):
            lines.append(f"代理状态: {snap.proxy_outage_note}")
        if not lines:
            lines.append("实时速度与首字等待: 正在等待下一轮采样")
        else:
            lines.append("口径说明: 平均速度为同模型近 10 步稳健均值（滤除工具突刺与短停顿、截尾并限制超长步权重），颜色跟随逐步慢速判定，逐拍明细为单步实测")
        return "\n".join(lines)

    def _show_speed_tooltip(self, event: tk.Event) -> None:
        if self._closing:
            return
        text = self._speed_hover_text
        if text:
            self._show_text_tooltip(text, event)

    def _build_freshness_tooltip_text(self, fresh_list: List[Any], window_sec: int) -> str:
        if not fresh_list:
            return "大上下文保鲜监控:\n  当前没有活跃的大上下文主对话，无需担心缓存冷却。"
        head = ""
        if self._latest_snapshot is not None:
            head = focus_freshness_header(resolve_focus(self._latest_snapshot, self._pinned_conv_id))
        lines = [head or f"大上下文缓存保鲜 · 安全 {window_sec}s", f"全部活跃大上下文主对话 (共 {len(fresh_list)} 个):"]
        has_rescue = False
        has_expired = False
        for c in fresh_list:
            c_win = int(getattr(c, "freshness_window_sec", window_sec) or window_sec)
            c_zone = str(getattr(c, "freshness_zone", "") or "")
            if not c_zone and not c.freshness_invalid_reason and c.freshness_remaining_sec is not None:
                if -FRESHNESS_RESCUE_WINDOW_SEC <= c.freshness_remaining_sec <= 0:
                    c_zone = "rescue"
                elif c.freshness_remaining_sec < -FRESHNESS_RESCUE_WINDOW_SEC:
                    c_zone = "expired"
                elif c.freshness_remaining_sec > 60:
                    c_zone = "safe"
                else:
                    c_zone = "warn"
            if c.freshness_invalid_reason and not c_zone:
                c_zone = "invalid"
            exp_s = int(getattr(c, "freshness_expire_sec", 0) or 0)
            raw_rescue = getattr(c, "freshness_rescue_sec", None)
            if exp_s > 0 and raw_rescue is not None:
                rescue_s = max(0, int(raw_rescue))
            else:
                rescue_s = int(raw_rescue or 0) or FRESHNESS_RESCUE_WINDOW_SEC
            rem = c.freshness_remaining_sec
            st_txt, _col_key = format_freshness_card_main(
                c_zone,
                rem,
                (int(rem) + rescue_s) if rem is not None else None,
                getattr(c, "freshness_hit_prob_pct", None),
                int(getattr(c, "consec_miss", 0) or 0),
                invalid_reason=c.freshness_invalid_reason,
            )
            if c_zone == "rescue":
                has_rescue = True
            elif c_zone == "expired":
                has_expired = True
            pin_mk = "📌 " if self._pinned_conv_id == c.conversation_id else "   "
            name_part = f" {truncate_display_width(c.title, 20)}" if getattr(c, "title", "") else ""
            lines.append(f"{pin_mk}{c.short_id}{name_part} · {c.model} ({c_win}s) │ {format_tokens(c.context_tokens):>6} │ {st_txt}")
        if has_rescue:
            lines.append("抢救区说明: 已过安全窗但仍在实测抢救窗内，现在发消息按上方命中概率大概率还能接上热缓存。")
        if has_expired:
            lines.append("已冷说明: 已超过实测过期线，下次发言大概率需要重新预热缓存。")
        lines.append("提示: 右键对话行或点进长线详情可切换主面板聚焦目标")
        return "\n".join(lines)

    def _show_freshness_tooltip(self, event: tk.Event) -> None:
        if self._closing:
            return
        text = self._fresh_hover_text
        if text:
            self._show_text_tooltip(text, event)

    def _build_log_cell_tooltip_text(self, cat: str, snap: Optional[MonitorSnapshot]) -> str:
        cat_title = _LOG_CELL_TITLES.get(cat, cat)
        if snap is None:
            return f"{cat_title}:\n  正在等待日志采样…"
        by_cat = getattr(snap, "recent_events_by_cat", None)
        evs: List[Any] = []
        if isinstance(by_cat, dict) and cat in by_cat and by_cat[cat]:
            evs = list(by_cat[cat])
        else:
            evs = [e for e in (snap.recent_events or []) if getattr(e, "category", "") == cat]
        evs.sort(key=lambda e: float(getattr(e, "timestamp", 0.0) or 0.0), reverse=True)
        conv_title_map = {
            c.conversation_id: (c.title, c.short_id)
            for c in (snap.active_conversations or [])
            if getattr(c, "conversation_id", "")
        }
        lines = [f"{cat_title}明细（{snap.log_scope_label} · {snap.history_range_label}，新 → 旧）:"]
        if evs:
            for ev in evs[:8]:
                ts = float(getattr(ev, "timestamp", 0.0) or 0.0)
                hms = datetime.datetime.fromtimestamp(ts).strftime("%H:%M:%S") if ts > 0 else "--:--:--"
                parts: List[str] = []
                mod = str(getattr(ev, "model", "") or "").strip()
                if mod:
                    parts.append(mod)
                cid = str(getattr(ev, "culprit_cid", "") or "").strip()
                if cid:
                    if cid in conv_title_map:
                        ctitle, csid = conv_title_map[cid]
                        parts.append(f"{truncate_display_width(ctitle, 14)}({csid})" if ctitle else csid)
                    else:
                        parts.append(cid[:6])
                summ = str(getattr(ev, "summary", "") or "").strip()
                if summ:
                    summ = re.sub(r"^\[\d{2}:\d{2}:\d{2}\]\s*", "", summ).strip()
                if summ:
                    parts.append(summ)
                row_txt = f"  [{hms}] {' · '.join(parts)}" if parts else f"  [{hms}] {cat_title}"
                if cat == "timeout" and bool(getattr(ev, "is_heavy_media_timeout", False)):
                    row_txt += "（已识别为多图上传耗时，不计入限流）"
                elif cat == "timeout" and bool(getattr(ev, "is_proxy_outage_timeout", False)):
                    row_txt += "（已识别为代理线路抖动超时，不计入服务端限流）"
                lines.append(row_txt)
        else:
            lines.append("  当前窗口无此类异常，运行平稳")
        if cat == "retry" and getattr(snap, "proxy_outage_note", ""):
            lines.append(f"  代理线路: {snap.proxy_outage_note}")
        lines.append("提示: 左键点击此格可复制该类明细到剪贴板")
        return "\n".join(lines)

    def _show_log_cell_tooltip(self, cat: str, event: tk.Event) -> None:
        if self._closing:
            return
        text = self._build_log_cell_tooltip_text(cat, self._latest_snapshot)
        if text:
            self._show_text_tooltip(text, event)

    def _copy_log_cell_timeline(self, cat: str) -> None:
        if self._closing:
            return
        text = self._build_log_cell_tooltip_text(cat, self._latest_snapshot)
        if not text:
            return
        try:
            self.root.clipboard_clear()
            self.root.clipboard_append(text)
            self.root.update_idletasks()
        except tk.TclError:
            return
        self._set_temp_banner_notice("已复制日志明细 ✓", duration_sec=2.5, level="green")

    def _build_conv_tooltip_text(self, conv: Any) -> str:
        delta_s = f" ({format_delta_tokens(conv.latest_context_delta)})" if conv.latest_context_delta != 0 else ""
        total_s = f" · 共 {conv.total_step_count} 步" if getattr(conv, "total_step_count", 0) > 0 else ""
        head_name = f"{conv.title} ({conv.short_id})" if getattr(conv, "title", "") else conv.short_id
        if getattr(conv, "is_subagent", False) and not getattr(conv, "title", ""):
            p_title = str(getattr(conv, "parent_title", "") or "").strip()
            p_id = str(getattr(conv, "parent_conversation_id", "") or "").strip()
            s_role = str(getattr(conv, "subagent_role", "") or "").strip()
            role_tag = f"子代理[{s_role}]" if s_role else "子代理"
            if p_title:
                head_name = f"{role_tag} · 隶属「{p_title}」({conv.short_id})"
            elif p_id:
                head_name = f"{role_tag} · 隶属 {p_id[:6]} ({conv.short_id})"
            else:
                head_name = f"{role_tag} ({conv.short_id})"
        if getattr(conv, "is_carryover_preview", False):
            return "\n".join(
                [
                    f"{head_name} · {conv.model} · {format_tokens(conv.context_tokens)}（同窗口换号过渡入口，左键看完整长线）",
                    "说明: 服务端缓存按账号严格隔离，刚切到当前账号时该窗口尚未产生新步。",
                    "      当前号发出的第 1 步属于换号冷启建缓（≥32K 起建），第 2 步起正常显示命中率。",
                    "提示: 左键点击此行可打开长线详情，直接查看换号前后的完整跨号轨迹与换号竖线。",
                ]
            )
        lines = [f"{head_name} · {conv.model} · {format_tokens(conv.context_tokens)}{delta_s}{total_s}（左键看长线详情）"]
        hit_avg = getattr(conv, "hit_avg10", None)
        hit_avg_s = f"{float(hit_avg):.1f}%" if hit_avg is not None else "冷启"
        tps_avg_s = f"{float(conv.tps):.0f} t/s" if conv.tps is not None else "—"
        lines.append(f"近10步: 平均命中 {hit_avg_s}  │  平均速度 {tps_avg_s}")
        if conv.ttft_avg_sec is not None and conv.ttft_max_sec is not None:
            cur_t = f"{conv.ttft_sec:.1f}s" if conv.ttft_sec is not None else "—"
            lines.append(f"TTFT: 新 {cur_t}  │  均 {conv.ttft_avg_sec:.1f}s  │  峰 {conv.ttft_max_sec:.1f}s")
        media_cnt = int(getattr(conv, "active_media_count", 0) or 0)
        media_bytes = int(getattr(conv, "active_media_bytes", 0) or 0)
        if media_cnt > 0:
            exempt_note = "（含多模态上传耗时，已豁免暗限速误判）" if getattr(conv, "media_ttft_exempted", False) else ""
            m_img = int(getattr(conv, "active_media_images", 0) or 0)
            m_vid = int(getattr(conv, "active_media_videos", 0) or 0)
            m_aud = int(getattr(conv, "active_media_audios", 0) or 0)
            m_doc = int(getattr(conv, "active_media_docs", 0) or 0)
            b_parts = []
            if m_img > 0:
                b_parts.append(f"图{m_img}")
            if m_vid > 0:
                b_parts.append(f"视{m_vid}")
            if m_aud > 0:
                b_parts.append(f"音{m_aud}")
            if m_doc > 0:
                b_parts.append(f"文档{m_doc}")
            bd_s = f" [{'·'.join(b_parts)}]" if b_parts else ""
            lines.append(f"多模态载荷: {media_cnt} 项 ({format_media_size(media_bytes)}){bd_s}{exempt_note}")
        large_ctx_allow = float(getattr(conv, "large_ctx_ttft_allowance_sec", 0.0) or 0.0)
        if large_ctx_allow >= 10.0:
            lines.append(f"大上下文校准: 逼近压缩窗（判定自动校准 TTFT 基线 +{large_ctx_allow:.0f}s，真值如实展示）")
        steps = conv.recent_steps[-10:]
        ttfts = conv.recent_ttfts[-len(steps):] if conv.recent_ttfts else []
        tpss = conv.recent_tps_list[-len(steps):] if conv.recent_tps_list else []
        t_offset = len(steps) - len(ttfts)
        s_offset = len(steps) - len(tpss)
        lines.append("近 10 步逐拍明细（新 → 旧，最新置顶）:")
        step_rows = []
        for i, st in enumerate(steps):
            t_val = ttfts[i - t_offset] if (i - t_offset) >= 0 and (i - t_offset) < len(ttfts) else None
            p_val = tpss[i - s_offset] if (i - s_offset) >= 0 and (i - s_offset) < len(tpss) else None
            hm = datetime.datetime.fromtimestamp(st.timestamp).strftime("%m-%d %H:%M:%S") if st.timestamp > 0 else "-- --:--:--"
            t_str = f"{t_val:5.1f}s" if t_val is not None else "    — "
            p_str = f"{p_val:3.0f}t/s" if p_val is not None else "   — "
            ctx_s = f"{format_tokens(st.total_tokens):>6}"
            d_s = f"({format_delta_tokens(st.context_delta):>7})" if st.context_delta != 0 else "(    +0)"
            mod_s = format_model_name(st.model, enum_map=self.engine._model_enum_map)
            base_tag = CACHE_REASON_CN_MAP.get(st.reason, _CACHE_REASON_CN_FALLBACK.get(st.reason, st.reason))
            if st.reason in ("cached", "cached_diluted"):
                hit_label = "命中" if st.reason == "cached" else "稀释命中"
                if getattr(st, "is_revert", False):
                    tag = f"回溯·{hit_label}"
                elif getattr(st, "is_compact", False):
                    tag = f"压缩·{hit_label}"
                elif getattr(st, "is_account_switch", False):
                    tag = f"换号·{hit_label}"
                else:
                    tag = base_tag
            else:
                tag = base_tag
            st_mc = int(getattr(st, "active_media_count", 0) or 0)
            st_mb = int(getattr(st, "active_media_bytes", 0) or 0)
            m_str = (
                f" │ {format_media_tag(st_mc, getattr(st, 'active_media_images', 0), getattr(st, 'active_media_videos', 0), getattr(st, 'active_media_audios', 0), getattr(st, 'active_media_docs', 0), st_mb)}"
                if st_mc > 0
                else ""
            )
            step_rows.append((hm, mod_s, ctx_s, d_s, st.hit_rate, t_str, p_str, tag, m_str))
        show_per_step_model = len({r[1] for r in step_rows}) >= 2
        for rev_idx, (hm, mod_s, ctx_s, d_s, hr, t_str, p_str, tag, m_str) in enumerate(reversed(step_rows), 1):
            badge = "最新" if rev_idx == 1 else f"#{rev_idx:<2}"
            mod_col = f" │ {mod_s:<11}" if show_per_step_model else ""
            lines.append(f"  {badge:<3} {hm}{mod_col} │ {ctx_s} {d_s}{m_str} │ 缓存 {hr:5.1f}% │ 首字 {t_str} │ {p_str} [{tag}]")
        latest_r = getattr(conv, "latest_cache_reason", "") or (steps[-1].reason if steps else "")
        cold_explain = {
            "small_ctx": "提示: 上下文 <32K 未达服务端缓存门槛，跨过 32K 首建后的下一步起出现命中率。",
            "first_cacheable": "提示: 本步首次跨过 32K 门槛正在建缓，属于正常冷启，下一步起命中缓存。",
            "account_switch": "提示: 换号后服务端缓存按账号隔离，本步为新号首次建缓，下一步起命中缓存。",
            "model_switch": "提示: 切换模型后缓存按模型独立重建，本步为正常冷启，下一步起命中缓存。",
            "rule_change": "提示: 检测到全局 GEMINI.md 规则变更触发前缀重热，本步为正常冷启，下一步起恢复命中。",
            "compact_reset": "提示: 上下文刚完成压缩，旧历史前缀已重构重热（紫色标识），下一步起恢复高命中率。",
            "partial_miss": "提示: 仅命中少量静态前缀且大幅丢弃历史缓存，属于异常部分失效，已计入掉缓存观测。",
            "cached_diluted": "提示: 已有前缀完全命中，命中率偏低仅因本步新增大量工具返回/用户输入，属于正常绿色命中。",
        }.get(latest_r, "")
        if cold_explain:
            lines.append(cold_explain)
        return "\n".join(lines)

    def _ensure_tooltip_pool(self) -> Optional[tuple]:
        """Return a reusable opaque top-level tooltip (win, inner, lbl), always withdrawn on creation."""
        win = getattr(self, "_tooltip_pool_win", None)
        inner = getattr(self, "_tooltip_pool_inner", None)
        lbl = getattr(self, "_tooltip_pool_lbl", None)
        if win is not None and inner is not None and lbl is not None:
            try:
                if win.winfo_exists() and inner.winfo_exists() and lbl.winfo_exists():
                    return (win, inner, lbl)
            except tk.TclError:
                pass
        t = self.theme
        try:
            win = tk.Toplevel(self.root)
            # Withdraw BEFORE overrideredirect/update_idletasks so Windows never flashes a frame at (0, 0)
            win.withdraw()
            win.overrideredirect(True)
            win.attributes("-topmost", bool(getattr(self, "_effective_topmost", True)))
            # Keep opaque (no -alpha / WS_EX_LAYERED) to avoid per-hover DWM layered surface churn
            win.configure(bg=t["border"])
            inner = tk.Frame(win, bg=t["panel_bg"], padx=9, pady=7)
            inner.pack(fill="both", expand=True, padx=1, pady=1)
            lbl = tk.Label(
                inner,
                text="",
                font=(MONO_FONT, 8),
                bg=t["panel_bg"],
                fg=t["text_primary"],
                justify="left",
                anchor="w",
            )
            lbl.pack()
            self._tooltip_pool_win = win
            self._tooltip_pool_inner = inner
            self._tooltip_pool_lbl = lbl
            return (win, inner, lbl)
        except tk.TclError:
            self._tooltip_pool_win = None
            self._tooltip_pool_inner = None
            self._tooltip_pool_lbl = None
            return None

    def _show_text_tooltip(self, text: str, event: tk.Event) -> None:
        if self._closing:
            return
        if not text or self._is_any_window_dragging():
            self._hide_conv_tooltip()
            return
        t = self.theme
        raw_lines = text.splitlines()
        if len(raw_lines) > 18:
            display_text = "\n".join(
                raw_lines[:18] + ["…（内容较长已折叠）"]
            )
        else:
            display_text = text
        try:
            vx, vy, vr, vb = facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds)(self.root)
            avail_w = max(320, (vr - vx) - 60)
            # High-DPI screens (e.g. 150% scaling) need wider wrap bounds so tabular step rows stay on one line
            cap_px = 1220 if ("│" in display_text or "|" in display_text) else 860
            wrap_px = max(320, min(cap_px, int(avail_w * 0.78), avail_w))
            pool = self._ensure_tooltip_pool()
            if pool is None:
                self._tooltip_win = None
                return
            win, inner, lbl = pool
            # Withdraw first while re-measuring & moving so the window NEVER flashes at (0, 0) or stale coords
            if win.state() != "withdrawn":
                win.withdraw()
            win.attributes("-topmost", bool(getattr(self, "_effective_topmost", True)))
            win.configure(bg=t["border"])
            inner.configure(bg=t["panel_bg"])
            lbl.configure(
                text=display_text,
                bg=t["panel_bg"],
                fg=t["text_primary"],
                wraplength=wrap_px,
            )
            win.update_idletasks()
            tw, th = win.winfo_reqwidth(), win.winfo_reqheight()
            px = min(vr - tw - 8, max(vx + 8, event.x_root + 14))
            py = event.y_root + 16
            if py + th > vb - 44:
                py = max(vy + 8, event.y_root - th - 12)
            win.geometry(f"+{px}+{py}")
            win.deiconify()
            win.lift()
            self._tooltip_win = win
        except tk.TclError:
            self._tooltip_win = None

    def _show_conv_tooltip(self, row_idx: int, event: tk.Event) -> None:
        if self._closing or row_idx < 0 or row_idx >= len(self._conv_hover_texts):
            return
        text = self._conv_hover_texts[row_idx]
        if text:
            self._show_text_tooltip(text, event)

    def _set_conv_row_bg(self, row_idx: int, bg_hex: str) -> None:
        if not self._expanded_built or row_idx < 0 or row_idx >= len(self._conv_rows):
            return
        row_ui = self._conv_rows[row_idx]
        for k in ("id", "title", "model", "ctx", "ttft_canvas", "ttft_val", "canvas", "hit", "speed"):
            try:
                row_ui[k].configure(bg=bg_hex)
            except tk.TclError:
                pass

    def _on_conv_row_enter(self, row_idx: int, event: tk.Event) -> None:
        if self._hovered_row_idx is not None and self._hovered_row_idx != row_idx:
            self._set_conv_row_bg(self._hovered_row_idx, self.theme["card_bg"])
        self._hovered_row_idx = row_idx
        self._set_conv_row_bg(row_idx, self.theme["card_alt_bg"])
        self._show_conv_tooltip(row_idx, event)

    def _on_conv_row_leave(self, row_idx: int) -> None:
        if self._hovered_row_idx == row_idx:
            self._hovered_row_idx = None
        self._set_conv_row_bg(row_idx, self.theme["card_bg"])
        self._hide_conv_tooltip()

    def _on_conv_row_click(self, row_idx: int) -> None:
        if row_idx < 0 or row_idx >= len(self._conv_row_ids):
            return
        conv_id = self._conv_row_ids[row_idx]
        if conv_id:
            self._hide_conv_tooltip()
            self.open_conversation_detail(conv_id)

    def _on_conv_row_right_click(self, row_idx: int, event: tk.Event) -> None:
        self._dragger.finish_or_cancel(commit=self._dragger.moved)
        if row_idx < 0 or row_idx >= len(self._conv_row_ids) or not self._conv_row_ids[row_idx]:
            self._show_context_menu(event)
            return
        conv_id = self._conv_row_ids[row_idx]
        is_carryover = row_idx < len(self._conv_row_carryover) and self._conv_row_carryover[row_idx]
        short_id = conv_id[:6]
        self._hide_conv_tooltip()
        menu = tk.Menu(self.root, tearoff=False)
        menu.add_command(label=f"📈 查看 {short_id} 长线详情", command=lambda cid=conv_id: self.open_conversation_detail(cid))
        if not is_carryover:
            if self._pinned_conv_id == conv_id:
                menu.add_command(label=f"取消聚焦 {short_id}", command=lambda: self.set_pinned_conversation(None))
            else:
                menu.add_command(label=f"📌 聚焦 {short_id} 到主面板", command=lambda cid=conv_id: self.set_pinned_conversation(cid))
        menu.add_separator()
        menu.add_command(label="打开监控主菜单...", command=lambda e=event: self._show_context_menu(e))
        self._popup_guard_depth += 1
        try:
            menu.tk_popup(event.x_root, event.y_root)
        finally:
            self._popup_guard_depth = max(0, self._popup_guard_depth - 1)
            try:
                menu.grab_release()
            except tk.TclError:
                pass
            if self._effective_topmost and not self._closing:
                self._ensure_topmost_zorder(force=False)
            try:
                self.root.after(500, lambda m=menu: m.destroy() if m.winfo_exists() else None)
            except tk.TclError:
                pass

    def set_pinned_conversation(self, conv_id: Optional[str]) -> None:
        self._pinned_conv_id = conv_id or None
        if self._latest_snapshot is not None:
            self.render_snapshot(self._latest_snapshot)

    def _toggle_pin_conversation(self, conv_id: str) -> None:
        if self._pinned_conv_id == conv_id:
            self.set_pinned_conversation(None)
        else:
            self.set_pinned_conversation(conv_id)

    def open_conversation_detail(self, conv_id: str) -> None:
        if self._closing or not conv_id:
            return
        if self._detail_win is None or self._detail_win._closed:
            def _on_closed() -> None:
                self._detail_win = None
                self._flush_aux_drag_deferred_updates()

            # Single-conversation detail modal ALWAYS displays the conversation's full own trajectory
            # (never sliced or fragmented by the dashboard's account/history filter).
            dw_kwargs: Dict[str, Any] = {
                "parent": self.root,
                "theme": self.theme,
                "load_report": self.engine.read_conversation_detail,
                "on_toggle_pin": self._toggle_pin_conversation,
                "is_pinned_fn": lambda cid: self._pinned_conv_id == cid,
                "on_closed": _on_closed,
                "on_drag_state_changed": self._on_aux_window_drag_state,
                "apply_rounding_fn": facade_attr("_apply_win11_rounded_corners", _apply_win11_rounded_corners),
                "screen_bounds_fn": facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds),
                "slow_tps_threshold": float(self.config.get("slow_tps_threshold", 40.0)),
                "async_load": True,
                "topmost": bool(self._effective_topmost),
            }
            try:
                self._detail_win = facade_attr("ConversationDetailWindow", ConversationDetailWindow)(**dw_kwargs)
            except TypeError:
                dw_kwargs.pop("topmost", None)
                dw_kwargs.pop("on_drag_state_changed", None)
                dw_kwargs.pop("async_load", None)
                self._detail_win = facade_attr("ConversationDetailWindow", ConversationDetailWindow)(**dw_kwargs)
            self._detail_win.show_conversation(conv_id, place_near_parent=True, initial_snap=self._latest_snapshot)
        else:
            self._detail_win.show_conversation(conv_id, place_near_parent=False, initial_snap=self._latest_snapshot)

    def _hide_conv_tooltip(self) -> None:
        win = self._tooltip_win or getattr(self, "_tooltip_pool_win", None)
        if win is not None:
            try:
                if win.winfo_exists():
                    win.withdraw()
            except tk.TclError:
                pass
        self._tooltip_win = None

    def _destroy_tooltip_pool(self) -> None:
        self._tooltip_win = None
        win = getattr(self, "_tooltip_pool_win", None)
        self._tooltip_pool_win = None
        self._tooltip_pool_inner = None
        self._tooltip_pool_lbl = None
        if win is not None:
            try:
                if win.winfo_exists():
                    win.destroy()
            except tk.TclError:
                pass
