"""Snapshot rendering, progress gauges, conversation micro-bars, scrolling, and resize grip."""

from __future__ import annotations

import datetime
import threading
import time
import tkinter as tk
from typing import Any, List, Optional, Tuple

from core.log_monitor import (
    COLD_SHORT_BADGE_MAP,
    HISTORY_RANGE_SPECS,
    T1_CONSEC_MISS_THRESHOLD,
    MonitorSnapshot,
    format_relative_age,
    format_tokens,
    is_severe_freshness_invalid,
    truncate_display_width,
)
from core.slot_manager import format_bytes_human
from ui.capsule._compat import facade_attr
from ui.capsule.formatters import (
    UI_FONT,
    _COLD_SHORT_BADGE_FALLBACK,
    _format_duration_short,
    _resolve_reset_remaining_sec,
    compute_steps_color,
    format_freshness_status,
    resolve_cache_visual_tier,
    resolve_tier_display,
)
from ui.themes import is_light_theme
from ui.win32_topmost import _get_virtual_screen_bounds


class CapsuleRenderingMixin:
    """Renders monitor snapshots into the collapsed bar, expanded cards, and conversation list."""

    def _resolve_account_tier(self, snap: MonitorSnapshot) -> Tuple[str, str]:
        acc = snap.account
        lbl = str(getattr(acc, "tier_label", "") or "").strip()
        short = str(getattr(acc, "tier_short", "") or "").strip()
        if lbl or short:
            return (lbl, short)
        raw_tier = str(getattr(acc, "tier", "") or "").strip()
        if raw_tier:
            return resolve_tier_display(raw_tier)
        norm = str(getattr(snap, "account_tier_norm", "") or "").strip()
        if norm:
            return resolve_tier_display(norm)
        return ("", "")

    # ------------------------------------------------------------------ Rendering
    def render_snapshot(self, snap: MonitorSnapshot) -> None:
        if self._closing:
            return
        if self._is_any_window_dragging():
            self._pending_drag_snapshot = snap
            return
        try:
            if not self.root.winfo_exists():
                return
        except tk.TclError:
            return
        self._latest_snapshot = snap
        self._status_hover_override = None
        self._cache_hover_override = None
        self._acc_hover_override = None
        self._fresh_hover_override = None
        self._speed_hover_override = None
        self._steps_hover_override = None
        self._slots_hover_override = None
        t = self.theme
        if snap.grade in ("IDLE", "WAIT") or snap.level == "cyan":
            level_color = t["cyan"]
        elif snap.level == "green":
            level_color = t["green"]
        elif snap.level == "orange":
            level_color = t["orange"]
        else:
            level_color = t["red"]

        # Collapsed capsule bar
        self._dot_canvas.itemconfig(self._dot_oval, fill=level_color)
        short_grade = {
            "IDLE": "离线待机",
            "WAIT": "待采样",
            "T0": "T0 健康",
            "WARN": "留意预警",
            "T1": "T1 掉缓存",
            "T2": "T2 限流",
            "T3": "T3 核验" if "账号核验" in (snap.headline or "") else "T3 封禁",
        }.get(snap.grade, snap.grade)
        if snap.is_historical_rating and snap.grade in ("T0", "WARN", "T1", "T2", "T3"):
            short_grade += "(历)"
        self._lbl_bar_status.configure(text=short_grade, fg=level_color)

        # Resolve pinned conversation focus (for multi-main-conversation workflows)
        pinned_conv = None
        if self._pinned_conv_id:
            pinned_conv = next(
                (c for c in snap.active_conversations if c.conversation_id == self._pinned_conv_id),
                None,
            )
            if pinned_conv is None:
                self._pinned_conv_id = None

        disp_hit = pinned_conv.latest_hit_rate if pinned_conv is not None else snap.primary_hit_rate
        pinned_last_step = (
            pinned_conv.recent_steps[-1]
            if (pinned_conv is not None and pinned_conv.recent_steps)
            else None
        )
        if pinned_conv is not None:
            disp_hit_cls = pinned_last_step.classification if pinned_last_step is not None else ""
            disp_hit_reason = pinned_conv.latest_cache_reason or (
                pinned_last_step.reason if pinned_last_step is not None else ""
            )
            disp_hit_is_compact = (
                bool(getattr(pinned_last_step, "is_compact", False))
                if pinned_last_step is not None
                else False
            )
            disp_hit_is_revert = (
                bool(getattr(pinned_last_step, "is_revert", False))
                if pinned_last_step is not None
                else False
            )
        else:
            disp_hit_cls = snap.primary_hit_classification
            disp_hit_reason = (
                getattr(snap, "primary_hit_reason", "")
                or (
                    next((c.recent_steps[-1].reason for c in snap.active_conversations if not c.is_subagent and c.recent_steps), "")
                    if snap.active_conversations
                    else ""
                )
            )
            disp_hit_is_compact = bool(getattr(snap, "primary_hit_is_compact", False))
            disp_hit_is_revert = bool(getattr(snap, "primary_hit_is_revert", False))
        disp_tps = pinned_conv.tps if pinned_conv is not None else snap.primary_tps
        disp_ttft = pinned_conv.ttft_sec if pinned_conv is not None else snap.primary_ttft
        disp_ttft_avg = pinned_conv.ttft_avg_sec if pinned_conv is not None else snap.primary_ttft_avg
        disp_ttft_max = pinned_conv.ttft_max_sec if pinned_conv is not None else snap.primary_ttft_max
        disp_speed = pinned_conv.speed_status if pinned_conv is not None else snap.primary_speed_status

        if disp_hit is not None:
            eff_is_rev = bool(disp_hit_is_revert or disp_hit_reason == "revert_reset")
            eff_is_cmp = bool((disp_hit_is_compact or disp_hit_reason == "compact_reset") and not eff_is_rev)
            hit_tier = resolve_cache_visual_tier(
                disp_hit_cls,
                disp_hit_reason,
                is_compact=eff_is_cmp,
                is_revert=eff_is_rev,
            )
            hit_color = t[hit_tier]
            if hit_tier == "purple":
                if disp_hit < 0.05:
                    hit_disp_txt = COLD_SHORT_BADGE_MAP.get(
                        disp_hit_reason,
                        _COLD_SHORT_BADGE_FALLBACK.get(disp_hit_reason, "压缩冷"),
                    )
                else:
                    hit_disp_txt = f"压缩{disp_hit:.0f}%"
            elif hit_tier == "orange":
                if disp_hit < 0.05:
                    hit_disp_txt = COLD_SHORT_BADGE_MAP.get(
                        disp_hit_reason,
                        _COLD_SHORT_BADGE_FALLBACK.get(disp_hit_reason, "回溯冷" if eff_is_rev else "冷启"),
                    )
                else:
                    hit_disp_txt = f"{disp_hit:.1f}%"
            else:
                hit_disp_txt = f"{disp_hit:.1f}%"
            self._lbl_bar_cache_v.configure(text=hit_disp_txt, fg=hit_color)
        else:
            self._lbl_bar_cache_v.configure(text="—", fg=t["text_secondary"])

        if disp_tps is not None:
            tps_color = t["orange"] if disp_speed == "slow" else t["cyan"]
            self._lbl_bar_tps.configure(text=f"{disp_tps:.0f} t/s", fg=tps_color)
        else:
            self._lbl_bar_tps.configure(text="— t/s", fg=t["text_muted"])

        # Resolve freshness target (pinned large conv takes priority, otherwise snap's prioritized main conv)
        if pinned_conv is not None and (pinned_conv.freshness_remaining_sec is not None or pinned_conv.freshness_invalid_reason):
            disp_fresh_sec = pinned_conv.freshness_remaining_sec
            disp_fresh_conv = pinned_conv.short_id
            disp_fresh_title = pinned_conv.title
            disp_fresh_ctx = pinned_conv.context_tokens
            disp_fresh_invalid = pinned_conv.freshness_invalid_reason
            disp_fresh_consec = pinned_conv.consec_miss
            disp_fresh_window = int(
                getattr(pinned_conv, "freshness_window_sec", snap.freshness_window_sec) or snap.freshness_window_sec
            )
        else:
            disp_fresh_sec = snap.min_freshness_sec
            disp_fresh_conv = snap.min_freshness_conv
            disp_fresh_title = snap.min_freshness_title
            disp_fresh_ctx = snap.min_freshness_ctx
            disp_fresh_invalid = snap.min_freshness_invalid_reason
            disp_fresh_consec = snap.large_freshness_list[0].consec_miss if snap.large_freshness_list else 0
            disp_fresh_window = int(
                getattr(snap, "min_freshness_window_sec", snap.freshness_window_sec) or snap.freshness_window_sec
            )

        # Freshness indicator must never look green when the active large conversation just dropped cache (cr=0)
        is_nonlive_freshness_view = bool(
            snap.is_custom_account_view
            or snap.grade == "IDLE"
            or (snap.history_range != "30m" and not snap.account.online)
        )
        fresh_col_map = {
            "green": t["green"],
            "orange": t["orange"],
            "red": t["red"],
            "muted": t["text_secondary"],
        }
        if disp_fresh_invalid:
            is_severe_fresh = is_severe_freshness_invalid(disp_fresh_invalid, disp_fresh_consec)
            fresh_color = t["red"] if is_severe_fresh else t["orange"]
            self._lbl_bar_fresh.configure(text="保鲜 失效", fg=fresh_color)
        elif disp_fresh_sec is None and is_nonlive_freshness_view:
            self._lbl_bar_fresh.configure(text="保鲜 —", fg=t["text_secondary"])
        else:
            fresh_short, fresh_col_key = facade_attr("format_freshness_status", format_freshness_status)(disp_fresh_sec, invalid_reason="", compact=True)
            fresh_color = fresh_col_map.get(fresh_col_key, t["text_secondary"])
            self._lbl_bar_fresh.configure(text=f"保鲜 {fresh_short}", fg=fresh_color)

        tier_label, tier_short = self._resolve_account_tier(snap)
        range_short = HISTORY_RANGE_SPECS.get(snap.history_range, ("", ""))[0]
        bar_acc_fg = t["text_secondary"]
        if snap.is_custom_account_view:
            view_lbl = snap.resolved_account or "全机"
            acc_txt = f"回看 {view_lbl}"
            if snap.history_range != "30m" and range_short:
                acc_txt += f"·{range_short}"
        else:
            if not snap.account.online and getattr(snap, "hub_pid_alive", False):
                acc_txt = "连接中"
            else:
                base_acc = snap.account.short_label or "离线"
                acc_txt = f"{base_acc}{tier_short}" if (snap.account.online and tier_short) else base_acc
            q_fam = str(getattr(snap.account, "quota_family", "gemini") or "gemini").strip().lower()
            pool_prefix = "3P:" if q_fam == "3p" else "G:"
            if snap.account.five_hour_pct is not None and snap.account.weekly_pct is not None:
                acc_txt += f" {pool_prefix}{snap.account.five_hour_pct:.0f}%/周{snap.account.weekly_pct:.0f}%"
            elif snap.account.five_hour_pct is not None:
                acc_txt += f" {pool_prefix}{snap.account.five_hour_pct:.0f}%"
            elif snap.account.weekly_pct is not None:
                acc_txt += f" {pool_prefix}周{snap.account.weekly_pct:.0f}%"
            if snap.history_range != "30m" and range_short:
                acc_txt += f"·{range_short}"
            if snap.account.online:
                fh_p = snap.account.five_hour_pct
                wk_p = snap.account.weekly_pct
                wk_pr = getattr(snap.account, "weekly_pace_ratio", None)
                if (fh_p is not None and float(fh_p) <= 0.0) or (wk_p is not None and float(wk_p) <= 0.0):
                    bar_acc_fg = t["red"]
                elif (
                    bool(getattr(snap.account, "will_exhaust_before_reset", False))
                    or (fh_p is not None and float(fh_p) < 35.0)
                    or (wk_p is not None and float(wk_p) < 20.0)
                    or (wk_pr is not None and float(wk_pr) >= 1.5)
                ):
                    bar_acc_fg = t["orange"]
        self._lbl_bar_acc.configure(text=acc_txt, fg=bar_acc_fg)

        has_24h = getattr(snap, "rolling_24h_steps", None) is not None
        eff_steps = int(snap.rolling_24h_steps or 0) if has_24h else int(snap.today_steps)
        eff_total_steps = (
            int(snap.total_24h_steps)
            if (has_24h and getattr(snap, "total_24h_steps", None) is not None)
            else int(snap.total_today_steps)
        )
        step_bar_color = facade_attr("compute_steps_color", compute_steps_color)(
            eff_steps, snap.daily_steps_warn, snap.daily_steps_alert, t["green"], t["red"], light_theme=is_light_theme(t)
        )
        step_text_color = step_bar_color if eff_steps >= snap.daily_steps_warn else t["text_secondary"]
        self._lbl_bar_steps.configure(text=f"{eff_steps}/{snap.daily_steps_alert}", fg=step_text_color)

        inv = snap.slot_inventory
        bar_slots_was_visible = bool(self._lbl_bar_slots.winfo_manager())
        bar_slots_now_visible = False
        if inv is not None and inv.cap > 0 and (inv.main_at_risk or inv.status in ("warn", "danger")):
            bar_slots_now_visible = True
            if inv.main_at_risk:
                bar_slot_txt = f"槽位危 {inv.total_db}/{inv.cap}!"
                bar_slot_col = t["red"]
            elif inv.status == "danger":
                bar_slot_txt = f"槽位 {inv.total_db}/{inv.cap}"
                bar_slot_col = t["red"]
            else:
                bar_slot_txt = f"槽位 {inv.total_db}/{inv.cap}"
                bar_slot_col = t["orange"]
            self._lbl_bar_slots.configure(text=bar_slot_txt, fg=bar_slot_col)
            if not self._sep5.winfo_manager():
                self._sep5.pack(side="left", after=self._collapsed_bar_left_anchor())
            if not self._lbl_bar_slots.winfo_manager():
                self._lbl_bar_slots.pack(side="left", padx=(0, 6), after=self._sep5)
        else:
            if self._lbl_bar_slots.winfo_manager():
                self._lbl_bar_slots.pack_forget()
            if self._sep5.winfo_manager():
                self._sep5.pack_forget()
        need_geom_sync = bool(bar_slots_now_visible != bar_slots_was_visible)

        # High-priority main-conversation eviction risk guard: proactively surface HUD once even if muted/minimized!
        if inv is not None and inv.cap > 0 and inv.main_at_risk:
            if not self._last_main_risk_alerted:
                self._last_main_risk_alerted = True
                if not self._visible:
                    self.show_window()
                if not self._expanded:
                    self.set_expanded(True)
        else:
            self._last_main_risk_alerted = False

        if self.tray is not None:
            if snap.primary_hit_rate is not None:
                p_reason = getattr(snap, "primary_hit_reason", "")
                p_is_rev = bool(getattr(snap, "primary_hit_is_revert", False) or p_reason == "revert_reset")
                p_is_cmp = bool((getattr(snap, "primary_hit_is_compact", False) or p_reason == "compact_reset") and not p_is_rev)
                p_tier = resolve_cache_visual_tier(
                    snap.primary_hit_classification,
                    p_reason,
                    is_compact=p_is_cmp,
                    is_revert=p_is_rev,
                )
                if p_tier == "purple":
                    hit_s = (
                        COLD_SHORT_BADGE_MAP.get(p_reason, _COLD_SHORT_BADGE_FALLBACK.get(p_reason, "压缩冷"))
                        if snap.primary_hit_rate < 0.05
                        else f"压缩{snap.primary_hit_rate:.0f}%"
                    )
                elif p_tier == "orange" and snap.primary_hit_rate < 0.05:
                    hit_s = COLD_SHORT_BADGE_MAP.get(
                        p_reason,
                        _COLD_SHORT_BADGE_FALLBACK.get(p_reason, "回溯冷" if p_is_rev else "冷启"),
                    )
                else:
                    hit_s = f"{snap.primary_hit_rate:.1f}%"
            else:
                hit_s = "—"
            tps_s = f"{snap.primary_tps:.0f}t/s" if snap.primary_tps is not None else "—"
            slot_tip = (
                f" | 会话 {inv.total_db}条"
                if (inv is not None and inv.cap <= 0)
                else (f" | 槽位 {inv.total_db}/{inv.cap}" if inv is not None else "")
            )
            step_lbl = f"近24h {eff_steps}步" if has_24h else f"{eff_steps}步"
            tip = f"反重力监控 {short_grade} | 缓存 {hit_s} | {tps_s} | {acc_txt} | {step_lbl}{slot_tip}"
            tray_lvl = "red" if (inv is not None and inv.cap > 0 and inv.main_at_risk) else (snap.level if snap.level in ("green", "orange", "red") else "green")
            self.tray.update_status(tray_lvl, tip)

            if snap.alerts:
                for key, title, msg in snap.alerts:
                    if self.config["notifications_enabled"] or key.startswith("slot:main_risk:"):
                        self.tray.notify(title, msg)

        if not self._expanded or not self._expanded_built:
            if self._visible and not self._is_any_window_dragging() and not self._suppress_render_clamp:
                try:
                    self.root.update_idletasks()
                    vx, _vy, vr, _vb = facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds)(self.root)
                    req_w = max(1, int(self.root.winfo_reqwidth()))
                    cur_x = int(self.root.winfo_x())
                    if need_geom_sync or (cur_x + req_w > vr - 4) or (cur_x < vx + 4):
                        self._clamp_window_to_screen()
                except tk.TclError:
                    pass
            if self._detail_win is not None and not self._detail_win._closed:
                self._detail_win.sync_from_snapshot(snap)
            if self._slots_win is not None and not self._slots_win._closed:
                self._slots_win.sync_from_summary(snap.slot_inventory)
            return

        # Expanded Panel: Module 1
        self._lbl_headline.configure(text=snap.headline, fg=level_color)
        self._lbl_clock.configure(text=datetime.datetime.fromtimestamp(snap.generated_at).strftime("%H:%M:%S"))

        if snap.is_custom_account_view:
            pill_txt = f"{snap.resolved_account or '全机'} ▾"
            self._lbl_acc_pill.configure(text=pill_txt, bg=t["btn_hover"], fg=t["cyan"])
        else:
            if not snap.account.online and getattr(snap, "hub_pid_alive", False):
                pill_txt = "连接中 ▾"
            else:
                pill_txt = f"{snap.account.short_label or '离线'} ▾"
            self._lbl_acc_pill.configure(text=pill_txt, bg=t["card_alt_bg"], fg=t["text_primary"])

        show_tier_badge = bool((not snap.is_custom_account_view) and snap.account.online and tier_label)
        if show_tier_badge:
            if tier_label == "Ultra":
                tb_bg, tb_fg = t["purple_bg"], t["purple"]
            elif tier_label == "Pro":
                tb_bg, tb_fg = t["btn_hover"], t["cyan"]
            else:
                tb_bg, tb_fg = t["card_alt_bg"], t["text_secondary"]
            self._lbl_tier_badge.configure(text=tier_label, bg=tb_bg, fg=tb_fg)
            if not self._lbl_tier_badge.winfo_manager():
                self._lbl_tier_badge.pack(side="left", padx=(0, 6), after=self._lbl_acc_pill)
        else:
            if self._lbl_tier_badge.winfo_manager():
                self._lbl_tier_badge.pack_forget()

        show_back_live = bool(snap.is_custom_account_view or snap.history_range != "30m")
        if show_back_live:
            back_anchor = self._lbl_tier_badge if self._lbl_tier_badge.winfo_manager() else self._lbl_acc_pill
            self._lbl_back_live.pack(side="left", padx=(0, 6), after=back_anchor)
        else:
            self._lbl_back_live.pack_forget()

        now_ts = float(snap.generated_at or time.time())
        pools = getattr(snap.account, "pools", None) or {}
        pool_row_was_vis = bool(self._head_row_pools.winfo_manager())
        if snap.is_custom_account_view:
            if snap.account.online and snap.account.short_label:
                self._lbl_acc_5h.configure(
                    text=f"在线 {snap.account.short_label}{tier_short} · 正回看历史",
                    fg=t["text_secondary"],
                )
                self._lbl_acc_wk.configure(
                    text=f"共 {len(snap.available_accounts)} 号" if snap.available_accounts else "",
                    fg=t["text_muted"],
                )
            else:
                self._lbl_acc_5h.configure(text="历史独立视角", fg=t["cyan"])
                self._lbl_acc_wk.configure(
                    text=f"共 {len(snap.available_accounts)} 号可选" if snap.available_accounts else "",
                    fg=t["text_muted"],
                )
            if pool_row_was_vis:
                self._head_row_pools.pack_forget()
                need_geom_sync = True
        else:
            active_fam = (
                "3p"
                if str(getattr(snap.account, "quota_family", "gemini") or "gemini").strip().lower() == "3p"
                else "gemini"
            )
            other_fam = "gemini" if active_fam == "3p" else "3p"
            active_pool = pools.get(active_fam) if isinstance(pools, dict) else None
            other_pool = pools.get(other_fam) if isinstance(pools, dict) else None
            p5h = (
                active_pool.five_hour_pct
                if (active_pool is not None and active_pool.five_hour_pct is not None)
                else snap.account.five_hour_pct
            )
            pwk = (
                active_pool.weekly_pct
                if (active_pool is not None and active_pool.weekly_pct is not None)
                else snap.account.weekly_pct
            )
            p5h_rst_in = getattr(active_pool, "five_hour_reset_in_sec", None) if active_pool is not None else None
            if p5h_rst_in is None:
                p5h_rst_in = getattr(snap.account, "five_hour_reset_in_sec", None)
            p5h_rst_iso = getattr(active_pool, "five_hour_reset_at", None) if active_pool is not None else None
            if not p5h_rst_iso:
                p5h_rst_iso = getattr(snap.account, "five_hour_reset_at", None)
            p5h_rem_s = _format_duration_short(_resolve_reset_remaining_sec(p5h_rst_in, p5h_rst_iso, now_ts))
            will_exh = bool(
                (active_pool is not None and getattr(active_pool, "will_exhaust_before_reset", False))
                or getattr(snap.account, "will_exhaust_before_reset", False)
            )
            wk_pace = getattr(active_pool, "weekly_pace_ratio", None) if active_pool is not None else None
            if wk_pace is None:
                wk_pace = getattr(snap.account, "weekly_pace_ratio", None)
            active_pool_name = "Claude/GPT" if active_fam == "3p" else "Gemini"
            if p5h is not None:
                txt_5h = f"{active_pool_name} 5h {p5h:.0f}%"
                if p5h_rem_s:
                    txt_5h += f" ({p5h_rem_s}重置)"
                if will_exh:
                    txt_5h += " ⚡耗快"
                fg_5h = t["orange"] if (will_exh or p5h < 35) else t["green"]
            else:
                txt_5h = "5h —"
                fg_5h = t["text_muted"]
            self._lbl_acc_5h.configure(text=txt_5h, fg=fg_5h)

            if pwk is not None:
                wk_fast = wk_pace is not None and float(wk_pace) >= 1.5
                txt_wk = f"· 周 {pwk:.0f}% · 周耗偏快" if wk_fast else f"· 周 {pwk:.0f}%"
                fg_wk = t["orange"] if (wk_fast or pwk < 20) else t["text_secondary"]
            else:
                txt_wk = "· 周 —"
                fg_wk = t["text_secondary"]
            self._lbl_acc_wk.configure(text=txt_wk, fg=fg_wk)

            has_other_pool = bool(
                snap.account.online
                and other_pool is not None
                and (other_pool.five_hour_pct is not None or other_pool.weekly_pct is not None)
            )
            if has_other_pool:
                o_name = "Claude/GPT" if other_fam == "3p" else "Gemini"
                o_parts: List[str] = []
                if other_pool.five_hour_pct is not None:
                    o_rem = _format_duration_short(
                        _resolve_reset_remaining_sec(
                            getattr(other_pool, "five_hour_reset_in_sec", None),
                            getattr(other_pool, "five_hour_reset_at", None),
                            now_ts,
                        )
                    )
                    o_5h = f"5h {other_pool.five_hour_pct:.0f}%" + (f" ({o_rem}重置)" if o_rem else "")
                    if bool(getattr(other_pool, "will_exhaust_before_reset", False)):
                        o_5h += " ⚡耗快"
                    o_parts.append(o_5h)
                if other_pool.weekly_pct is not None:
                    o_wk_pace = getattr(other_pool, "weekly_pace_ratio", None)
                    o_wk = f"周 {other_pool.weekly_pct:.0f}%"
                    if o_wk_pace is not None and float(o_wk_pace) >= 1.5:
                        o_wk += " · 周耗偏快"
                    o_parts.append(o_wk)
                o_warn = (
                    bool(getattr(other_pool, "will_exhaust_before_reset", False))
                    or (
                        getattr(other_pool, "weekly_pace_ratio", None) is not None
                        and float(getattr(other_pool, "weekly_pace_ratio", 0.0)) >= 1.5
                    )
                    or (other_pool.weekly_pct is not None and float(other_pool.weekly_pct) < 20.0)
                    or (other_pool.five_hour_pct is not None and float(other_pool.five_hour_pct) < 35.0)
                )
                self._lbl_pool_secondary.configure(
                    text=f"{o_name} {' · '.join(o_parts)}",
                    fg=t["orange"] if o_warn else t["text_muted"],
                )
                if not pool_row_was_vis:
                    self._head_row_pools.pack(fill="x", pady=(0, 4), before=self._head_row_scope)
                    need_geom_sync = True
            else:
                if pool_row_was_vis:
                    self._head_row_pools.pack_forget()
                    need_geom_sync = True

        self._refresh_range_buttons()
        if snap.is_custom_account_view:
            if snap.history_range != "30m":
                scope_txt = f"回看 {snap.resolved_account or '全机'} · {snap.history_range_label} · {snap.range_steps} 步"
            else:
                scope_txt = f"回看 {snap.resolved_account or '全机'} · {snap.history_range_label}"
            self._lbl_scope_hint.configure(text=scope_txt, fg=t["cyan"])
        elif snap.history_range != "30m":
            if snap.grade == "IDLE":
                self._lbl_scope_hint.configure(
                    text=f"离线 · 选账号可回看{snap.history_range_label}",
                    fg=t["text_secondary"],
                )
            else:
                self._lbl_scope_hint.configure(
                    text=f"{snap.steps_scope_label} · {snap.history_range_label} · {snap.range_steps} 步",
                    fg=t["cyan"],
                )
        elif snap.is_historical_rating and snap.rating_anchor_ts > 0:
            self._lbl_scope_hint.configure(
                text=f"历史参考 · 上次活跃 {format_relative_age(snap.generated_at - snap.rating_anchor_ts)}",
                fg=t["orange"] if snap.grade in ("T1", "T2", "T3", "WARN") else t["text_secondary"],
            )
        else:
            self._lbl_scope_hint.configure(text="自动跟随当前", fg=t["text_muted"])

        pct = min(100, int(round((eff_steps / max(1, snap.daily_steps_alert)) * 100)))
        adapt_tag = " · 自适应" if getattr(snap, "daily_steps_limit_mode", "default") != "default" else ""
        self._lbl_steps_title.configure(text=f"近24h请求步数保护线 ({snap.steps_scope_label}{adapt_tag})")
        if eff_total_steps > eff_steps:
            steps_val_txt = f"{eff_steps} / {snap.daily_steps_alert} ({pct}%) · 全机 {eff_total_steps}"
        else:
            steps_val_txt = f"{eff_steps} / {snap.daily_steps_alert} ({pct}%)"
        self._lbl_steps_val.configure(text=steps_val_txt, fg=step_text_color)
        self._last_steps_pct = pct
        self._last_steps_color = step_bar_color
        self._draw_steps_progress(self._last_steps_pct, self._last_steps_color)

        # Module 1B: Local conversation storage & optional legacy slot-cap guard
        self._sync_slots_auto_button()
        slots_bar_was_vis = bool(self._slots_canvas.winfo_manager())
        if inv is not None:
            if inv.cap <= 0:
                self._lbl_slots_title.configure(text="本地会话 (详情 ▾)")
                slot_val_txt = (
                    f"共 {inv.total_db} 条 · 主 {inv.main_count} / 可清 {inv.cleanable_sub_count}"
                    f" · {format_bytes_human(inv.total_bytes)}"
                )
                self._lbl_slots_val.configure(text=slot_val_txt, fg=t["text_primary"])
                if not self._slots_cleaning_busy:
                    if inv.cleanable_sub_count > 0:
                        self._btn_slots_clean.configure(text=f"清理({inv.cleanable_sub_count})", bg=t["btn_hover"], fg=t["cyan"])
                    else:
                        self._btn_slots_clean.configure(text="清理", bg=t["btn_bg"], fg=t["text_muted"])
                if slots_bar_was_vis:
                    self._slots_canvas.pack_forget()
                    need_geom_sync = True
                if self._slot_risk_frame.winfo_manager():
                    self._slot_risk_frame.pack_forget()
                    need_geom_sync = True
            else:
                self._lbl_slots_title.configure(text="本地会话槽位 (详情 ▾)")
                slot_pct = min(100, int(round((inv.total_db / max(1, inv.cap)) * 100.0)))
                slot_bar_col = facade_attr("compute_steps_color", compute_steps_color)(
                    inv.total_db,
                    int(self.config.get("slot_warn_threshold", 380)),
                    int(self.config.get("slot_alert_threshold", 450)),
                    t["green"],
                    t["red"],
                    light_theme=is_light_theme(t),
                )
                if inv.main_at_risk:
                    slot_bar_col = t["red"]
                slot_txt_col = slot_bar_col if (inv.main_at_risk or inv.status != "ok") else t["text_primary"]
                slot_val_txt = f"{inv.total_db} / {inv.cap} ({slot_pct}%) · 主 {inv.main_count} / 可清 {inv.cleanable_sub_count}"
                self._lbl_slots_val.configure(text=slot_val_txt, fg=slot_txt_col)
                if not self._slots_cleaning_busy:
                    if inv.cleanable_sub_count > 0:
                        self._btn_slots_clean.configure(text=f"清理({inv.cleanable_sub_count})", bg=t["btn_hover"], fg=t["cyan"])
                    else:
                        self._btn_slots_clean.configure(text="清理", bg=t["btn_bg"], fg=t["text_muted"])
                if not slots_bar_was_vis:
                    self._slots_canvas.pack(fill="x", after=self._head_row_slots)
                    need_geom_sync = True
                self._last_slots_pct = slot_pct
                self._last_slots_color = slot_bar_col
                self._draw_slots_progress(self._last_slots_pct, self._last_slots_color)

                risk_was_visible = bool(self._slot_risk_frame.winfo_manager())
                if inv.main_at_risk:
                    risk_msg = inv.risk_headline or f"槽位 {inv.total_db}/{inv.cap} 已撞 30 分钟下限，重启可能删主对话！点此查看"
                    self._lbl_slot_risk.configure(text=f"⚠ {risk_msg}（点此展开详情）", bg=t["red_bg"], fg=t["red"])
                    self._slot_risk_frame.configure(bg=t["red_bg"], highlightbackground=t["red"], highlightcolor=t["red"])
                    if not risk_was_visible:
                        self._slot_risk_frame.pack(fill="x", pady=(5, 0), after=self._slots_canvas)
                        need_geom_sync = True
                else:
                    if risk_was_visible:
                        self._slot_risk_frame.pack_forget()
                        need_geom_sync = True
        else:
            cfg_cap = int(self.config.get("slot_cap", 0) or 0)
            if cfg_cap <= 0:
                self._lbl_slots_title.configure(text="本地会话 (详情 ▾)")
                self._lbl_slots_val.configure(text="—", fg=t["text_muted"])
                if slots_bar_was_vis:
                    self._slots_canvas.pack_forget()
                    need_geom_sync = True
            else:
                self._lbl_slots_title.configure(text="本地会话槽位 (详情 ▾)")
                self._lbl_slots_val.configure(text=f"— / {cfg_cap}", fg=t["text_muted"])
                if not slots_bar_was_vis:
                    self._slots_canvas.pack(fill="x", after=self._head_row_slots)
                    need_geom_sync = True
                self._last_slots_pct = 0
                self._last_slots_color = t["green"]
                self._draw_slots_progress(0, t["green"])
            if self._slot_risk_frame.winfo_manager():
                self._slot_risk_frame.pack_forget()
                need_geom_sync = True

        # Module 2: Speed & Freshness (reflects pinned conversation when active)
        if snap.is_custom_account_view or snap.history_range != "30m":
            self._lbl_speed_title.configure(text=f"吞吐诊断 ({snap.history_range_label})")
        else:
            self._lbl_speed_title.configure(text="实时吞吐诊断")
        if pinned_conv is not None:
            self._lbl_pin_badge.configure(text=f"📌{pinned_conv.short_id} ×")
            self._lbl_pin_badge.pack(side="left", padx=(6, 0))
        else:
            self._lbl_pin_badge.pack_forget()

        if len(snap.model_stats) >= 2:
            self._lbl_models_badge.configure(text=f"{len(snap.model_stats)}模 ▾")
            self._lbl_models_badge.pack(side="left", padx=(5, 0))
        else:
            self._lbl_models_badge.pack_forget()

        ttft_txt = f"TTFT {disp_ttft:.1f}s" if disp_ttft is not None else "TTFT —"
        self._lbl_ttft.configure(text=ttft_txt, fg=self._ttft_color(disp_ttft))
        if disp_tps is not None:
            self._lbl_tps_big.configure(text=f"{disp_tps:.1f} tok/s", fg=t["orange"] if disp_speed == "slow" else t["text_primary"])
        else:
            self._lbl_tps_big.configure(text="— tok/s", fg=t["text_muted"])

        if disp_speed == "slow":
            self._lbl_speed_badge.configure(text="响应偏慢", bg=t["orange_bg"], fg=t["orange"])
        elif disp_speed == "ok":
            self._lbl_speed_badge.configure(text="速度正常", bg=t["green_bg"], fg=t["green"])
        else:
            self._lbl_speed_badge.configure(text="待采样", bg=t["card_alt_bg"], fg=t["text_muted"])

        if disp_ttft_avg is not None and disp_ttft_max is not None:
            stat_col = (
                t["red"]
                if disp_ttft_avg >= 90
                else (t["orange"] if (disp_ttft_avg >= 45 or disp_ttft_max >= 90) else t["text_secondary"])
            )
            self._lbl_ttft_stats.configure(
                text=f"近10步 TTFT 均 {disp_ttft_avg:.1f}s · 峰 {disp_ttft_max:.1f}s",
                fg=stat_col,
            )
        else:
            self._lbl_ttft_stats.configure(text="近10步 TTFT 待采样", fg=t["text_muted"])

        # Multi-main-conversation freshness badge + hover summary (lazy on <Enter>)
        fresh_list = snap.large_freshness_list
        if len(fresh_list) >= 2:
            self._lbl_fresh_count.configure(text=f"共 {len(fresh_list)} 个 ▾")
            self._lbl_fresh_count.pack(side="right")
        else:
            self._lbl_fresh_count.pack_forget()

        fresh_label = (
            f"{disp_fresh_conv} {truncate_display_width(disp_fresh_title, 12)}"
            if disp_fresh_title
            else disp_fresh_conv
        )
        if disp_fresh_invalid:
            self._lbl_fresh_sub.configure(text=f"{fresh_label} · {format_tokens(disp_fresh_ctx)}")
            inv_col = t["red"] if is_severe_freshness_invalid(disp_fresh_invalid, disp_fresh_consec) else t["orange"]
            self._lbl_fresh_big.configure(text=disp_fresh_invalid, fg=inv_col)
        elif disp_fresh_sec is not None:
            self._lbl_fresh_sub.configure(text=f"{fresh_label} · {format_tokens(disp_fresh_ctx)}（{disp_fresh_window}s窗）")
            big_txt, big_col_key = facade_attr("format_freshness_status", format_freshness_status)(disp_fresh_sec, invalid_reason="", compact=False)
            self._lbl_fresh_big.configure(text=big_txt, fg=fresh_col_map.get(big_col_key, t["text_primary"]))
        elif is_nonlive_freshness_view:
            sub_txt = "离线待机" if (snap.grade == "IDLE" and not snap.is_custom_account_view) else "历史回看 (非实时)"
            self._lbl_fresh_sub.configure(text=sub_txt)
            self._lbl_fresh_big.configure(text="—", fg=t["text_muted"])
        else:
            self._lbl_fresh_sub.configure(text=f"参考窗 {snap.freshness_window_sec}s")
            self._lbl_fresh_big.configure(text="无活跃大对话", fg=t["text_muted"])

        # Module 3: 10-step micro bars
        self._draw_conversation_bars(snap)


        # Module 4: Sliding-window / historical-range log stats (per-account isolated; live in custom/history views)
        self._render_log_card(snap)

        # Synchronize detached expanded panel geometry & open modals
        self._sync_expanded_geometry_and_modals(snap, need_geom_sync)

    def _render_log_card(self, snap: MonitorSnapshot) -> None:
        t = self.theme
        # Module 4: Sliding-window / historical-range log stats (per-account isolated; live in custom/history views)
        logs_live = bool(
            snap.account.online
            or getattr(snap, "hub_pid_alive", False)
            or snap.is_custom_account_view
        ) and snap.grade != "IDLE"
        if logs_live:
            win_title = (
                "上次活跃30m"
                if (snap.history_range == "30m" and snap.is_historical_rating and not snap.is_custom_account_view)
                else snap.history_range_label
            )
            log_sess_ts = float(getattr(snap, "log_session_start_ts", 0.0) or 0.0)
            if snap.history_range != "30m" and log_sess_ts > 0.0:
                ref_now = float(snap.generated_at or time.time())
                if snap.history_range == "7d":
                    range_start = ref_now - 7 * 86400.0
                elif snap.history_range == "today":
                    dt_now = datetime.datetime.fromtimestamp(ref_now)
                    range_start = dt_now.replace(hour=0, minute=0, second=0, microsecond=0).timestamp()
                elif snap.history_range == "6h":
                    range_start = ref_now - 6 * 3600.0
                else:
                    range_start = ref_now - max(1, int(snap.sliding_window_min or 30)) * 60.0
                if log_sess_ts > range_start + 300.0:
                    sess_dt = datetime.datetime.fromtimestamp(log_sess_ts)
                    now_dt = datetime.datetime.fromtimestamp(ref_now)
                    hm = (
                        sess_dt.strftime("%H:%M")
                        if sess_dt.date() == now_dt.date()
                        else sess_dt.strftime("%m-%d %H:%M")
                    )
                    win_title = f"自 {hm} 日志起"
            self._lbl_logs_title.configure(
                text=f"底层日志监控（{snap.log_scope_label} · {win_title} / 今日）"
            )
            self._update_log_cell("503", snap.recent_503, snap.today_503, warn_on_recent=1, red_on_recent=2)
            server_timeout_recent = max(
                0,
                snap.recent_timeout
                - getattr(snap, "heavy_media_timeout_recent", 0)
                - getattr(snap, "proxy_outage_timeout_recent", 0),
            )
            self._update_log_cell(
                "timeout",
                snap.recent_timeout,
                snap.today_timeout,
                warn_on_recent=1,
                red_on_recent=2,
                red_metric_override=server_timeout_recent,
            )
            self._update_log_cell("403", snap.recent_403, snap.today_403, warn_on_recent=1, red_on_recent=1)
            proxy_outage_cnt = int(getattr(snap, "proxy_outage_recent", 0) or 0)
            proxy_outage_live = bool(proxy_outage_cnt > 0 and not snap.is_historical_rating)
            retry_override = (
                f"断流{proxy_outage_cnt}/{snap.today_retry}"
                if (proxy_outage_live and snap.recent_retry == 0)
                else ""
            )
            self._update_log_cell(
                "retry",
                snap.recent_retry,
                snap.today_retry,
                warn_on_recent=5,
                red_on_recent=9999,
                force_warn=proxy_outage_live,
                override_text=retry_override,
            )
        else:
            self._lbl_logs_title.configure(text="底层日志监控（客户端未运行 · 已暂停实时告警）")
            self._update_log_cell("503", snap.recent_503, snap.today_503, warn_on_recent=1, red_on_recent=2, offline_muted=True)
            self._update_log_cell("timeout", snap.recent_timeout, snap.today_timeout, warn_on_recent=1, red_on_recent=2, offline_muted=True)
            self._update_log_cell("403", snap.recent_403, snap.today_403, warn_on_recent=1, red_on_recent=1, offline_muted=True)
            self._update_log_cell("retry", snap.recent_retry, snap.today_retry, warn_on_recent=5, red_on_recent=9999, offline_muted=True)

        culprit_summary = str(getattr(snap, "cache_culprit_summary", "") or "").strip()
        is_severe_cold_banner = (
            snap.grade != "IDLE"
            and (snap.grade == "T1" or (not snap.is_historical_rating and snap.history_range == "30m"))
            and snap.wasted_cold_tokens_total >= 150_000
            and (snap.max_consec_miss >= T1_CONSEC_MISS_THRESHOLD or snap.max_abnormal_recent10 >= 4)
        )
        if time.monotonic() < self._temp_banner_until and self._temp_banner_text:
            if self._temp_banner_level == "green":
                self._banner_frame.configure(bg=t["green_bg"], highlightbackground=t["green"], highlightcolor=t["green"])
                self._lbl_banner.configure(bg=t["green_bg"], fg=t["green"], text=self._temp_banner_text)
            else:
                self._banner_frame.configure(bg=t["card_alt_bg"], highlightbackground=t["cyan"], highlightcolor=t["cyan"])
                self._lbl_banner.configure(bg=t["card_alt_bg"], fg=t["cyan"], text=self._temp_banner_text)
        elif is_severe_cold_banner:
            if snap.is_historical_rating or snap.history_range != "30m":
                if culprit_summary:
                    cold_txt = (
                        f"{snap.history_range_label}内 {culprit_summary} 异常掉缓存已多耗约 "
                        f"{format_tokens(snap.wasted_cold_tokens_total)} 冷算 Token"
                    )
                else:
                    cold_txt = (
                        f"{snap.history_range_label}内异常掉缓存已多耗约 "
                        f"{format_tokens(snap.wasted_cold_tokens_total)} 冷算 Token"
                    )
            else:
                cold_txt = f"近 10 步异常掉缓存已多耗约 {format_tokens(snap.wasted_cold_tokens_total)} 冷算 Token，建议核查账号"
            self._banner_frame.configure(bg=t["alert_banner_bg"], highlightbackground=t["alert_banner_border"])
            self._lbl_banner.configure(
                bg=t["alert_banner_bg"],
                fg=t["alert_banner_text"],
                text=cold_txt,
            )
        elif logs_live and snap.grade in ("T2", "T3") and (snap.recent_events or getattr(snap, "recent_events_by_cat", None)):
            by_cat = getattr(snap, "recent_events_by_cat", None) or {}
            if snap.grade == "T3":
                key_evs = list(by_cat.get("403") or []) or [e for e in snap.recent_events if e.category == "403"] or snap.recent_events
            else:
                cat_t2 = list(by_cat.get("503") or []) + [
                    e
                    for e in (by_cat.get("timeout") or [])
                    if not getattr(e, "is_heavy_media_timeout", False)
                    and not getattr(e, "is_proxy_outage_timeout", False)
                ]
                if cat_t2:
                    cat_t2.sort(key=lambda e: float(getattr(e, "timestamp", 0.0) or 0.0))
                    key_evs = cat_t2
                else:
                    key_evs = [
                        e
                        for e in snap.recent_events
                        if e.category == "503"
                        or (
                            e.category == "timeout"
                            and not getattr(e, "is_heavy_media_timeout", False)
                            and not getattr(e, "is_proxy_outage_timeout", False)
                        )
                    ] or snap.recent_events
            ev_txt = "\n".join(e.summary for e in key_evs[-2:])
            self._banner_frame.configure(bg=t["red_bg"], highlightbackground=t["red"])
            self._lbl_banner.configure(bg=t["red_bg"], fg=t["red"], text=ev_txt)
        elif logs_live and snap.grade == "WARN" and (
            snap.t2_recovery_note
            or snap.max_consec_miss >= 2
            or snap.max_abnormal_recent10 >= 4
            or bool(culprit_summary)
            or snap.recent_timeout > 0
            or snap.recent_503 > 0
            or getattr(snap, "proxy_outage_recent", 0) > 0
            or getattr(snap, "heavy_media_timeout_recent", 0) > 0
            or getattr(snap, "proxy_outage_timeout_recent", 0) > 0
        ):
            self._banner_frame.configure(bg=t["orange_bg"], highlightbackground=t["orange"])
            self._lbl_banner.configure(bg=t["orange_bg"], fg=t["orange"], text=snap.sub_headline)
        else:
            self._banner_frame.configure(bg=t["card_alt_bg"], highlightbackground=t["border_soft"])
            self._lbl_banner.configure(bg=t["card_alt_bg"], fg=t["text_secondary"], text=snap.sub_headline)


    def _sync_expanded_geometry_and_modals(self, snap: MonitorSnapshot, need_geom_sync: bool) -> None:
        # Synchronize detached expanded panel geometry only when mismatch/overflow is detected
        dwin = self._details_win
        if (
            self._visible
            and dwin is not None
            and not self._is_any_window_dragging()
            and not self._suppress_render_clamp
        ):
            try:
                if dwin.state() != "withdrawn":
                    self.root.update_idletasks()
                    dwin.update_idletasks()
                    vx, vy, vr, vb = facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds)(self.root)
                    bar_req_w = max(1, int(self.root.winfo_reqwidth()))
                    bar_req_h = max(1, int(self.root.winfo_reqheight()))
                    det_req_w = max(1, int(dwin.winfo_reqwidth()))
                    det_req_h = max(1, int(dwin.winfo_reqheight()))
                    target_w = min(max(bar_req_w, det_req_w), max(320, vr - vx - 8))
                    root_w = int(self.root.winfo_width())
                    dwin_w = int(dwin.winfo_width())
                    root_x = int(self.root.winfo_x())
                    root_y = int(self.root.winfo_y())
                    dwin_x = int(dwin.winfo_x())
                    dwin_y = int(dwin.winfo_y())
                    det_overflow = (
                        (root_x + target_w > vr - 4)
                        or (root_x < vx + 4)
                        or (root_y + bar_req_h + det_req_h - 1 > vb - 44)
                        or (root_y < vy + 4)
                        or (abs(dwin_y - (root_y + bar_req_h - 1)) > 1)
                    )
                    geom_mismatch = (
                        need_geom_sync
                        or abs(root_w - dwin_w) > 1
                        or abs(root_w - target_w) > 1
                        or abs(dwin_w - target_w) > 1
                        or abs(root_x - dwin_x) > 1
                        or det_overflow
                    )
                    cur_sig = (
                        bar_req_w,
                        bar_req_h,
                        det_req_w,
                        det_req_h,
                        target_w,
                        root_x,
                        root_y,
                        root_w,
                        dwin_w,
                        dwin_x,
                        dwin_y,
                    )
                    if geom_mismatch and (need_geom_sync or cur_sig != self._last_expanded_geom_sig):
                        self._clamp_window_to_screen()
            except tk.TclError:
                pass

        # Dynamically sync open modals on every poll tick
        if self._detail_win is not None and not self._detail_win._closed:
            self._detail_win.sync_from_snapshot(snap)
        if self._slots_win is not None and not self._slots_win._closed:
            self._slots_win.sync_from_summary(snap.slot_inventory)

    def _update_log_cell(
        self,
        key: str,
        recent: int,
        today: int,
        warn_on_recent: int,
        red_on_recent: int,
        offline_muted: bool = False,
        force_warn: bool = False,
        red_metric_override: Optional[int] = None,
        override_text: str = "",
    ) -> None:
        if not self._expanded_built:
            return
        t = self.theme
        cell = self._log_cells[key]
        if offline_muted:
            cell["val"].configure(text=f"— / {today}", fg=t["text_muted"])
            return
        txt = override_text if override_text else f"{recent} / {today}"
        red_val = recent if red_metric_override is None else red_metric_override
        if red_val >= red_on_recent:
            fg = t["red"]
        elif force_warn or recent >= warn_on_recent:
            fg = t["orange"]
        else:
            fg = t["green"] if key != "retry" else t["text_primary"]
        cell["val"].configure(text=txt, fg=fg)

    def _draw_steps_progress(self, pct: int, fill_color: str) -> None:
        if not self._expanded_built:
            return
        c = self._steps_canvas
        c.delete("all")
        raw_w = c.winfo_width()
        w = raw_w if raw_w > 20 else 380
        h = 7
        c.create_rectangle(0, 1, w, h - 1, fill=self.theme["bar_track"], outline="")
        fill_w = int(round(w * max(0, min(100, pct)) / 100.0))
        if fill_w > 0:
            c.create_rectangle(0, 1, fill_w, h - 1, fill=fill_color, outline="")

    def _draw_slots_progress(self, pct: int, fill_color: str) -> None:
        if not self._expanded_built:
            return
        c = self._slots_canvas
        c.delete("all")
        raw_w = c.winfo_width()
        w = raw_w if raw_w > 20 else 380
        h = 7
        c.create_rectangle(0, 1, w, h - 1, fill=self.theme["bar_track"], outline="")
        fill_w = int(round(w * max(0, min(100, pct)) / 100.0))
        if fill_w > 0:
            c.create_rectangle(0, 1, fill_w, h - 1, fill=fill_color, outline="")

    def set_conv_filter(self, mode: str) -> None:
        if mode not in ("main", "subagent", "all"):
            return
        self._conv_filter = mode
        self._save_config_patch({"conv_filter": mode})
        if not self._expanded_built:
            return
        self._conv_viewport.yview_moveto(0.0)
        self._refresh_filter_buttons()
        if self._latest_snapshot is not None and self._expanded:
            self._draw_conversation_bars(self._latest_snapshot)

    def _refresh_filter_buttons(self, main_cnt: Optional[int] = None, sub_cnt: Optional[int] = None) -> None:
        if not self._expanded_built:
            return
        t = self.theme
        counts = {}
        if main_cnt is not None and sub_cnt is not None:
            counts = {"main": main_cnt, "subagent": sub_cnt, "all": main_cnt + sub_cnt}
        base_labels = {"main": "主对话", "subagent": "子代理", "all": "全部"}
        for key, btn in self._filter_buttons.items():
            txt = f"{base_labels[key]}({counts[key]})" if key in counts else base_labels[key]
            active = key == self._conv_filter
            btn.configure(
                text=txt,
                bg=t["btn_hover"] if active else t["card_alt_bg"],
                fg=t["cyan"] if active else t["text_muted"],
                font=(UI_FONT, 8, "bold") if active else (UI_FONT, 8),
            )

    def _update_conv_scrollregion(self) -> None:
        if not self._expanded_built:
            return
        try:
            if self._lbl_convs_empty.winfo_manager() or not any(self._conv_row_ids):
                self._conv_scrollbar.delete("all")
                return
            bbox = self._conv_viewport.bbox("all")
            if bbox:
                self._conv_viewport.configure(scrollregion=bbox)
        except tk.TclError:
            pass
        self._sync_custom_scrollbar()

    def _sync_custom_scrollbar(self) -> None:
        if not self._expanded_built:
            return
        sb = self._conv_scrollbar
        t = self.theme
        try:
            sb.delete("all")
            if self._lbl_convs_empty.winfo_manager() or not any(self._conv_row_ids):
                return
            h = max(16, sb.winfo_height())
            w = max(6, sb.winfo_width())
            first, last = self._conv_viewport.yview()
            if last - first >= 0.995:
                return
            sb.create_rectangle(1, 2, w - 1, h - 2, fill=t["bar_track"], outline="")
            y0 = max(2, int(round(first * (h - 4))) + 2)
            y1 = min(h - 2, max(y0 + 18, int(round(last * (h - 4))) + 2))
            sb.create_rectangle(1, y0, w - 1, y1, fill=t["cyan"], outline="")
        except tk.TclError:
            pass

    def _on_conv_mousewheel(self, event: tk.Event) -> None:
        if not self._expanded_built:
            return
        first, last = self._conv_viewport.yview()
        if last - first >= 0.995:
            return
        step = -1 if event.delta > 0 else 1
        self._conv_viewport.yview_scroll(step, "units")
        self._sync_custom_scrollbar()
        self._hide_conv_tooltip()

    def _on_scrollbar_press(self, event: tk.Event) -> None:
        if not self._expanded_built:
            return
        first, last = self._conv_viewport.yview()
        if last - first >= 0.995:
            return
        self._scroll_drag_origin_y = event.y
        self._scroll_drag_origin_top = first
        h = max(16, self._conv_scrollbar.winfo_height())
        thumb_frac = max(0.05, last - first)
        target = max(0.0, min(1.0 - thumb_frac, (event.y / float(h)) - thumb_frac / 2.0))
        self._conv_viewport.yview_moveto(target)
        self._sync_custom_scrollbar()

    def _on_scrollbar_drag(self, event: tk.Event) -> None:
        if not self._expanded_built:
            return
        first, last = self._conv_viewport.yview()
        if last - first >= 0.995:
            return
        h = max(16, self._conv_scrollbar.winfo_height())
        dy = event.y - self._scroll_drag_origin_y
        target = max(0.0, min(1.0 - (last - first), self._scroll_drag_origin_top + dy / float(h)))
        self._conv_viewport.yview_moveto(target)
        self._sync_custom_scrollbar()

    def _draw_resize_grip(self) -> None:
        if not self._expanded_built:
            return
        g = self._resize_grip
        t = self.theme
        try:
            g.delete("all")
            w = max(80, g.winfo_width())
            cx = w // 2
            g.create_rectangle(cx - 22, 3, cx + 22, 6, fill=t["border"], outline="")
        except tk.TclError:
            pass

    def _on_resize_start(self, event: tk.Event) -> None:
        self._resize_origin_y = event.y_root
        self._resize_origin_rows = self._conv_list_rows

    def _on_resize_drag(self, event: tk.Event) -> None:
        if not self._expanded_built:
            return
        dy = event.y_root - self._resize_origin_y
        delta_rows = int(round(dy / float(max(18, self._conv_row_px))))
        new_rows = max(3, min(12, self._resize_origin_rows + delta_rows))
        if new_rows != self._conv_list_rows:
            self._conv_list_rows = new_rows
            if self._latest_snapshot is not None:
                self._draw_conversation_bars(self._latest_snapshot)
            else:
                self._conv_viewport.configure(height=self._conv_list_rows * self._conv_row_px)
                self._sync_custom_scrollbar()

    def _on_resize_end(self, _event: tk.Event) -> None:
        self._save_config_patch({"conv_list_rows": self._conv_list_rows})
        self._clamp_window_to_screen()

    def _draw_conversation_bars(self, snap: MonitorSnapshot) -> None:
        if not self._expanded_built:
            return
        t = self.theme
        all_convs = list(snap.active_conversations)
        main_convs = [c for c in all_convs if not c.is_subagent]
        sub_convs = [c for c in all_convs if c.is_subagent]
        total_matched_main = max(len(main_convs), int(getattr(snap, "total_matched_main", 0) or 0))
        total_matched_sub = max(len(sub_convs), int(getattr(snap, "total_matched_sub", 0) or 0))
        total_matched_all = max(
            len(all_convs),
            int(getattr(snap, "total_matched_conversations", 0) or 0),
            total_matched_main + total_matched_sub,
        )
        self._refresh_filter_buttons(total_matched_main, total_matched_sub)

        if self._conv_filter == "main":
            convs = list(main_convs)
            matched_total = total_matched_main
        elif self._conv_filter == "subagent":
            convs = list(sub_convs)
            matched_total = total_matched_sub
        else:
            convs = list(all_convs)
            matched_total = total_matched_all

        culprit_summary_str = str(getattr(snap, "cache_culprit_summary", "") or "").strip()
        culprit_sid = culprit_summary_str.split(" ", 1)[0].strip().lower() if culprit_summary_str else ""
        if snap.history_range != "30m" and len(convs) > 1:
            def _is_severe_cache_culprit(c: Any) -> bool:
                return bool(
                    int(getattr(c, "consec_miss", 0) or 0) >= 2
                    or int(getattr(c, "abnormal_in_recent10", 0) or 0) >= 4
                    or int(getattr(c, "wasted_cold_tokens", 0) or 0) >= 150_000
                )

            def _hist_sort_priority(c: Any) -> int:
                if culprit_sid and str(getattr(c, "short_id", "") or "").strip().lower() == culprit_sid:
                    return 0
                if _is_severe_cache_culprit(c):
                    return 1
                return 2

            convs.sort(
                key=lambda c: (
                    _hist_sort_priority(c),
                    -float(getattr(c, "latest_timestamp", 0.0) or 0.0),
                )
            )

        if self._conv_filter in ("main", "all"):
            carry_raw = list(getattr(snap, "carryover_conversations", None) or [])
            if carry_raw:
                carry_ids = {c.conversation_id for c in carry_raw}
                convs = carry_raw + [c for c in convs if c.conversation_id not in carry_ids]

        matched_total = max(matched_total, len(convs))
        convs = convs[:len(self._conv_rows)]

        # Build lightweight structural signature so unchanged 2.5s polls skip tearing down & redrawing 48 canvases
        # and avoid rebuilding 24 tooltip strings every tick.
        bar_sig_rows = []
        for conv in convs:
            is_carry = bool(getattr(conv, "is_carryover_preview", False))
            steps_tail = tuple(
                (
                    st.classification,
                    st.reason,
                    int(round(st.hit_rate)),
                    int(getattr(st, "cache_read_tokens", 0) > 0),
                    bool(getattr(st, "is_compact", False)),
                    bool(getattr(st, "is_revert", False)),
                    bool(getattr(st, "is_account_switch", False)),
                    int(round(float(getattr(st, "timestamp", 0.0) or 0.0))),
                    int(getattr(st, "total_tokens", 0) or 0),
                    int(getattr(st, "context_delta", 0) or 0),
                    str(getattr(st, "model", "") or ""),
                    int(getattr(st, "active_media_count", 0) or 0),
                    int(getattr(st, "active_media_bytes", 0) or 0),
                )
                for st in conv.recent_steps[-10:]
            )
            ttfts_tail = tuple(
                None if v is None else int(round(float(v) * 10.0))
                for v in conv.recent_ttfts[-10:]
            )
            tps_tail = tuple(
                None if v is None else int(round(float(v)))
                for v in (getattr(conv, "recent_tps_list", None) or [])[-10:]
            )
            bar_sig_rows.append(
                (
                    conv.conversation_id,
                    is_carry,
                    conv.title,
                    getattr(conv, "parent_title", ""),
                    getattr(conv, "subagent_role", ""),
                    conv.model,
                    conv.is_subagent,
                    conv.context_tokens,
                    conv.latest_context_delta,
                    getattr(conv, "total_step_count", 0),
                    None if conv.ttft_sec is None else round(conv.ttft_sec, 1),
                    None if conv.ttft_avg_sec is None else round(conv.ttft_avg_sec, 1),
                    None if conv.ttft_max_sec is None else round(conv.ttft_max_sec, 1),
                    round(conv.latest_hit_rate, 1),
                    getattr(conv, "latest_cache_reason", ""),
                    None if conv.tps is None else round(conv.tps, 0),
                    conv.speed_status,
                    int(getattr(conv, "active_media_count", 0) or 0),
                    int(getattr(conv, "active_media_bytes", 0) or 0),
                    bool(getattr(conv, "media_ttft_exempted", False)),
                    int(round(float(getattr(conv, "large_ctx_ttft_allowance_sec", 0.0) or 0.0))),
                    steps_tail,
                    ttfts_tail,
                    tps_tail,
                )
            )
        bar_sig = (
            self.config.get("theme"),
            self._conv_filter,
            self._pinned_conv_id,
            self._conv_list_rows,
            snap.history_range,
            snap.is_custom_account_view,
            culprit_summary_str,
            matched_total,
            tuple(bar_sig_rows),
        )
        if bar_sig == self._last_conv_bars_sig:
            return
        self._last_conv_bars_sig = bar_sig

        all_keys = ("id", "title", "model", "ctx", "ttft_canvas", "ttft_val", "canvas", "hit", "speed")
        self._conv_hover_texts = [""] * len(self._conv_rows)
        self._conv_row_ids = [""] * len(self._conv_rows)
        self._conv_row_carryover = [False] * len(self._conv_rows)

        if not convs:
            for row_ui in self._conv_rows:
                for key in all_keys:
                    row_ui[key].grid_remove()
            self._lbl_convs_trunc.grid_remove()
            scope_t = snap.history_range_label if (snap.is_custom_account_view or snap.history_range != "30m") else "近期"
            empty_msg = {
                "main": f"暂无{scope_t}活跃主对话",
                "subagent": f"当前无{scope_t}子代理记录",
                "all": f"暂无{scope_t}活跃对话记录",
            }.get(self._conv_filter, "暂无活跃对话记录")
            self._lbl_convs_empty.configure(text=empty_msg)
            self._lbl_convs_empty.grid(row=0, column=0, columnspan=9, sticky="w", pady=4)
            self._convs_table.update_idletasks()
            empty_h = max(28, int(self._convs_table.winfo_reqheight()))
            empty_w = max(1, int(self._convs_table.winfo_reqwidth()))
            self._conv_viewport.configure(width=360, height=empty_h)
            self._conv_scrollbar.configure(height=empty_h)
            self._conv_viewport.yview_moveto(0.0)
            self._conv_viewport.configure(scrollregion=(0, 0, empty_w, empty_h))
            self._conv_scrollbar.delete("all")
            return

        self._lbl_convs_empty.grid_remove()
        for idx, row_ui in enumerate(self._conv_rows):
            if idx >= len(convs):
                for key in all_keys:
                    row_ui[key].grid_remove()
                continue

            conv = convs[idx]
            is_carry = bool(getattr(conv, "is_carryover_preview", False))
            self._conv_hover_texts[idx] = self._build_conv_tooltip_text(conv)
            self._conv_row_ids[idx] = conv.conversation_id
            self._conv_row_carryover[idx] = is_carry
            is_pinned = (not is_carry) and (self._pinned_conv_id == conv.conversation_id)
            if is_carry:
                id_txt = f"↪{conv.short_id}"
                id_col = t["cyan"]
            elif is_pinned:
                id_txt = f"📌{conv.short_id}"
                id_col = t["cyan"]
            else:
                id_txt = conv.short_id
                id_col = t["text_primary"]
            row_ui["id"].configure(text=id_txt, fg=id_col)

            if conv.title:
                title_txt = truncate_display_width(conv.title, 16)
                title_col = t["text_secondary"] if is_carry else (t["cyan"] if is_pinned else t["text_primary"])
            elif conv.is_subagent:
                p_title = str(getattr(conv, "parent_title", "") or "").strip()
                s_role = str(getattr(conv, "subagent_role", "") or "").strip()
                if p_title:
                    title_txt = truncate_display_width(f"子·{p_title}", 16)
                elif s_role:
                    title_txt = truncate_display_width(f"子代理·{s_role}", 16)
                else:
                    title_txt = "子代理"
                title_col = t["text_muted"]
            else:
                title_txt = "未命名对话"
                title_col = t["text_muted"]
            row_ui["title"].configure(text=title_txt, fg=title_col)

            mod_txt = f"子·{conv.model}" if (self._conv_filter == "all" and conv.is_subagent) else conv.model
            row_ui["model"].configure(text=mod_txt, fg=t["text_muted"] if (conv.is_subagent or is_carry) else t["text_secondary"])

            latest_step = conv.recent_steps[-1] if conv.recent_steps else None
            latest_cls = latest_step.classification if latest_step else ""
            latest_reason = getattr(conv, "latest_cache_reason", "") or (latest_step.reason if latest_step else "")
            latest_is_rev = bool(latest_step and (getattr(latest_step, "is_revert", False) or latest_reason == "revert_reset"))
            latest_is_cmp = bool(
                latest_step
                and (not latest_is_rev)
                and (getattr(latest_step, "is_compact", False) or latest_reason == "compact_reset")
            )

            ctx_txt = format_tokens(conv.context_tokens)
            if is_carry:
                ctx_col = t["text_muted"]
            elif latest_is_rev:
                ctx_txt += "↩"
                ctx_col = t["orange"]
            elif latest_is_cmp:
                ctx_txt += "↓"
                ctx_col = t["purple"]
            else:
                ctx_col = t["text_secondary"]
            row_ui["ctx"].configure(text=ctx_txt, fg=ctx_col)

            if is_carry:
                row_ui["ttft_val"].configure(text="—", fg=t["text_muted"])
                row_ui["hit"].configure(text="待首步", fg=t["cyan"])
                row_ui["speed"].configure(text="—", fg=t["text_muted"])
            else:
                if conv.ttft_sec is not None:
                    ttft_txt = f"{conv.ttft_sec:.0f}s" if conv.ttft_sec >= 100 else f"{conv.ttft_sec:.1f}s"
                else:
                    ttft_txt = "—"
                row_ui["ttft_val"].configure(text=ttft_txt, fg=self._ttft_color(conv.ttft_sec))

                hit_tier = resolve_cache_visual_tier(
                    latest_cls,
                    latest_reason,
                    is_compact=latest_is_cmp,
                    is_revert=latest_is_rev,
                )
                hit_col = t[hit_tier]
                if hit_tier == "purple" and conv.latest_hit_rate < 0.05:
                    hit_txt = COLD_SHORT_BADGE_MAP.get(
                        latest_reason,
                        _COLD_SHORT_BADGE_FALLBACK.get(latest_reason, "压缩冷"),
                    )
                elif hit_tier == "orange" and conv.latest_hit_rate < 0.05:
                    hit_txt = COLD_SHORT_BADGE_MAP.get(
                        latest_reason,
                        _COLD_SHORT_BADGE_FALLBACK.get(latest_reason, "回溯冷" if latest_is_rev else "冷启"),
                    )
                else:
                    hit_txt = f"{conv.latest_hit_rate:.1f}%"
                row_ui["hit"].configure(text=hit_txt, fg=hit_col)

                if conv.tps is not None:
                    sp_txt = f"{conv.tps / 1000.0:.1f}k/s" if conv.tps >= 1000 else f"{conv.tps:.0f} t/s"
                else:
                    sp_txt = "—"
                sp_col = t["text_muted"] if conv.tps is None else (t["orange"] if conv.speed_status == "slow" else t["cyan"])
                row_ui["speed"].configure(text=sp_txt, fg=sp_col)

            row_ui["id"].grid(row=idx, column=0, sticky="w", padx=(0, 6), pady=3)
            row_ui["title"].grid(row=idx, column=1, sticky="w", padx=(0, 10), pady=3)
            row_ui["model"].grid(row=idx, column=2, sticky="w", padx=(0, 6), pady=3)
            row_ui["ctx"].grid(row=idx, column=3, sticky="e", padx=(0, 6), pady=3)
            row_ui["ttft_canvas"].grid(row=idx, column=4, sticky="e", padx=(0, 4), pady=3)
            row_ui["ttft_val"].grid(row=idx, column=5, sticky="e", padx=(0, 6), pady=3)
            row_ui["canvas"].grid(row=idx, column=6, sticky="e", padx=(0, 6), pady=3)
            row_ui["hit"].grid(row=idx, column=7, sticky="e", padx=(0, 5), pady=3)
            row_ui["speed"].grid(row=idx, column=8, sticky="e", pady=3)

            # Draw 10-step TTFT spark-bars (left-to-right oldest -> newest)
            tc = row_ui["ttft_canvas"]
            tc.delete("all")
            tw, tgap = 5, 2
            ttop, tbot = 1, 15
            if is_carry:
                for slot in range(10):
                    x0 = slot * (tw + tgap)
                    tc.create_rectangle(x0, tbot - 3, x0 + tw, tbot, fill=t["bar_dim"], outline="")
            else:
                t_series = conv.recent_ttfts[-10:]
                t_pad = 10 - len(t_series)
                for slot in range(10):
                    x0 = slot * (tw + tgap)
                    x1 = x0 + tw
                    if slot < t_pad or t_series[slot - t_pad] is None:
                        tc.create_rectangle(x0, tbot - 3, x1, tbot, fill=t["bar_dim"], outline="")
                        continue
                    sec = float(t_series[slot - t_pad])
                    col = self._ttft_color(sec)
                    h_ratio = min(1.0, max(0.24, sec / 75.0))
                    top_y = tbot - int(round((tbot - ttop) * h_ratio))
                    tc.create_rectangle(x0, top_y, x1, tbot, fill=col, outline="")

            # Draw 10-step Cache hit-rate micro-bars (Green=hit, Purple=compact_reset, Orange=expected_cold, Red=abnormal_miss)
            c = row_ui["canvas"]
            c.delete("all")
            bar_w = 7
            bar_gap = 3
            bar_top = 1
            bar_bot = 15
            if is_carry:
                for slot in range(10):
                    x0 = slot * (bar_w + bar_gap)
                    x1 = x0 + bar_w
                    if slot == 9:
                        c.create_rectangle(x0, bar_top + 6, x1, bar_bot, fill="", outline=t["cyan"], width=1)
                    else:
                        c.create_rectangle(x0, bar_top + 4, x1, bar_bot, fill=t["bar_dim"], outline="")
            else:
                steps = conv.recent_steps[-10:]
                pad_slots = 10 - len(steps)
                for slot in range(10):
                    x0 = slot * (bar_w + bar_gap)
                    x1 = x0 + bar_w
                    if slot < pad_slots:
                        c.create_rectangle(x0, bar_top + 4, x1, bar_bot, fill=t["bar_dim"], outline="")
                        continue
                    st = steps[slot - pad_slots]
                    st_tier = resolve_cache_visual_tier(
                        st.classification,
                        st.reason,
                        is_compact=bool(getattr(st, "is_compact", False)),
                        is_revert=bool(getattr(st, "is_revert", False)),
                    )
                    col = t[st_tier]
                    has_cache_read = (int(getattr(st, "cache_read_tokens", 0) or 0) > 0) or (st.hit_rate > 0.05)
                    if has_cache_read:
                        h_ratio = max(0.16, min(1.0, st.hit_rate / 100.0))
                    elif st_tier == "red":
                        h_ratio = 1.0
                    elif st_tier == "purple":
                        h_ratio = 0.74
                    elif st_tier == "orange":
                        h_ratio = 0.56
                    else:
                        h_ratio = max(0.16, min(1.0, st.hit_rate / 100.0))
                    top_y = bar_bot - int(round((bar_bot - bar_top) * h_ratio))
                    c.create_rectangle(x0, top_y, x1, bar_bot, fill=col, outline="")

        trunc_visible = bool(matched_total > len(convs))
        if trunc_visible:
            self._lbl_convs_trunc.configure(
                text=f"已显示最新 {len(convs)} / {matched_total} 条对话（可切换筛选分类或缩短时间范围查看其余对话）"
            )
            self._lbl_convs_trunc.grid(row=len(convs), column=0, columnspan=9, sticky="w", pady=(2, 4))
        else:
            self._lbl_convs_trunc.grid_remove()

        self._convs_table.update_idletasks()
        table_h = self._convs_table.winfo_reqheight()
        if convs:
            denom = float(len(convs) + (1 if trunc_visible else 0))
            measured_row = max(20, int(round(table_h / denom)))
            self._conv_row_px = measured_row
        if len(convs) <= self._conv_list_rows and not trunc_visible:
            vp_h = max(28, table_h)
            self._conv_viewport.yview_moveto(0.0)
        else:
            vp_h = max(28, self._conv_list_rows * self._conv_row_px)
        table_w = max(360, min(840, int(self._convs_table.winfo_reqwidth())))
        self._conv_viewport.configure(width=table_w, height=vp_h)
        self._conv_scrollbar.configure(height=vp_h)
        self._update_conv_scrollregion()

    def _spawn_auto_clean_thread(self, snap: MonitorSnapshot) -> None:
        if self._closing or self.engine.read_only:
            return
        if not bool(self.config.get("slot_auto_clean_enabled", False)):
            return
        if self._auto_clean_thread is not None and self._auto_clean_thread.is_alive():
            return

        def _bg_auto_clean() -> None:
            try:
                res = self.engine.maybe_auto_clean_slots(snap, stop_event=self._stop_event)
                if res is not None and (res.removed_count > 0 or res.error):
                    self.request_immediate_poll()
            except Exception:
                pass

        th = threading.Thread(target=_bg_auto_clean, name="AutoSlotCleanupThread", daemon=True)
        self._auto_clean_thread = th
        th.start()
