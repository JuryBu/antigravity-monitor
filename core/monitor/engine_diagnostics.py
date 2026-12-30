"""Health diagnostics, T0-T3 evaluation, speed/cache scoring, alert generation, and slot maintenance mixin."""

from __future__ import annotations

import datetime
import math
import re
import threading
import time
from dataclasses import replace
from typing import Any, Callable, Dict, List, Optional, Tuple

from core.account_ledger import _merge_deg_src
from core.monitor.constants import T1_CONSEC_MISS_THRESHOLD
from core.monitor.formatting import (
    _clean_model_hint,
    _compute_freshness_zone,
    _format_freshness_invalid_reason,
    _is_light_immune_model,
    classify_speed_model_family,
    compute_cacheable_hit_avg,
    compute_large_ctx_ttft_allowance,
    compute_robust_avg_tps,
    compute_scope_avg_tps,
    compute_weighted_avg_tps,
    format_countdown,
    format_media_size,
    format_model_name,
    is_severe_freshness_invalid,
    normalize_model_compare_key,
    resolve_gen_clean_tps,
    resolve_model_freshness_window_sec,
    resolve_model_label,
    resolve_model_speed_thresholds,
    truncate_display_width,
)
from core.monitor.models import (
    AccountQuotaInfo,
    ConversationSummary,
    LogEvent,
    ModelPerfStats,
    MonitorSnapshot,
    StepRecord,
    _RawStepSlot,
)
from core.monitor.step_classifier import (
    _pick_more_severe_deg_kind,
    _pick_preferred_deg_at,
    _tier_deg_min,
    classify_steps,
    compute_settled_rolling_24h_records,
)
from core.slot_manager import (
    MIN_PROTECT_AGE_MIN,
    SlotCleanupResult,
    SlotInventorySnapshot,
    format_bytes_human,
)


def _zone_with_rescue(remaining_sec: Optional[int], invalid_reason: str, rescue_sec: int) -> str:
    """Freshness zone honoring a per-conversation dynamic rescue window (same thresholds as _compute_freshness_zone)."""
    if invalid_reason:
        return "invalid"
    if remaining_sec is None:
        return ""
    rw = max(1, int(rescue_sec or 0))
    if remaining_sec > 60:
        return "safe"
    if remaining_sec > 0:
        return "warn"
    if remaining_sec >= -rw:
        return "rescue"
    return "expired"


class DiagnosticsAndEvaluationMixin:
    """Handles step cache scoring, speed classification, T0/T1/T2/T3 grading, alert rules, and slot cleanup."""

    def read_slot_inventory(self, include_items: bool = True, force: bool = True, now_ts: Optional[float] = None) -> SlotInventorySnapshot:
        with self._lock:
            cfg = dict(self.config)
            summary_txt = self._last_auto_clean_summary
        inv = self.slot_scanner.scan(
            now_ts=now_ts,
            protect_age_min=int(cfg.get("slot_protect_age_min", 120)),
            slot_cap=int(cfg.get("slot_cap", 0)),
            warn_threshold=int(cfg.get("slot_warn_threshold", 380)),
            alert_threshold=int(cfg.get("slot_alert_threshold", 450)),
            include_items=include_items,
            force=force,
        )
        # Never mutate cached SlotInventorySnapshot in place across threads!
        return replace(inv, last_auto_clean_summary=summary_txt)

    def clean_old_subagents(
        self,
        protect_age_min: Optional[int] = None,
        mode: Optional[str] = None,
        archive_dir: Optional[str] = None,
        trigger: str = "manual",
        dry_run: bool = False,
        now_ts: Optional[float] = None,
        stop_event: Optional[threading.Event] = None,
        update_summary: bool = True,
    ) -> SlotCleanupResult:
        with self._lock:
            cfg = dict(self.config)
        eff_age = max(
            MIN_PROTECT_AGE_MIN,
            int(cfg.get("slot_protect_age_min", 120)) if protect_age_min is None else int(protect_age_min),
        )
        eff_mode = str(cfg.get("slot_clean_mode", "recycle")) if mode is None else str(mode)
        eff_arch = str(cfg.get("slot_archive_dir", "")) if archive_dir is None else str(archive_dir)
        started = float(now_ts if now_ts is not None else time.time())
        if self.read_only and not dry_run:
            return SlotCleanupResult(
                started_at=started,
                finished_at=time.time(),
                trigger=trigger,
                mode=eff_mode,
                protect_age_min=eff_age,
                dry_run=False,
                error="read_only_mode_forbids_cleanup",
            )
        res = self.slot_cleaner.execute_cleanup(
            protect_age_min=eff_age,
            mode=eff_mode,
            archive_dir=eff_arch,
            trigger=trigger,
            dry_run=dry_run,
            now_ts=now_ts,
            slot_cap=int(cfg.get("slot_cap", 0)),
            stop_event=stop_event,
        )
        if not dry_run:
            with self._lock:
                for cid in res.removed_cids:
                    self._transcript_cache.pop(cid, None)
                    self._transcript_inc_state.pop(cid, None)
                    self._transcript_error_ts.pop(cid, None)
                    self._transcript_tail_meta.pop(cid, None)
                    self._classified_cache.pop(cid, None)
                    self._static_conv_agg_cache.pop(cid, None)
                if update_summary:
                    hm = datetime.datetime.fromtimestamp(res.finished_at).strftime("%H:%M")
                    tag = "手动清理" if trigger == "manual" else ("命令行清理" if trigger == "cli" else "自动清理")
                    if res.error:
                        self._last_auto_clean_summary = f"{hm} {tag}失败: {res.error}"
                    elif res.removed_count > 0:
                        self._last_auto_clean_summary = f"{hm} {tag} {res.removed_count} 条子代理 ({format_bytes_human(res.freed_bytes)})"
        return res

    def maybe_auto_clean_slots(
        self,
        snap: MonitorSnapshot,
        now_ts: Optional[float] = None,
        stop_event: Optional[threading.Event] = None,
    ) -> Optional[SlotCleanupResult]:
        """Run safe automatic old-subagent cleanup when Antigravity is offline/closed or slots hit high water."""
        with self._lock:
            cfg = dict(self.config)
            if self.read_only or not bool(cfg.get("slot_auto_clean_enabled", False)):
                return None
            inv = snap.slot_inventory
            if inv is None or not inv.summary_db_ok:
                return None
            now = float(now_ts if now_ts is not None else time.time())
            # Decouple offline detection from UI history view filters (6h/today/7d/custom account),
            # and hard-lock against auto_offline cleanup whenever any live Antigravity Hub PID is present!
            is_offline_idle = bool(
                (not getattr(snap, "hub_pid_alive", False))
                and (not self._any_hub_pid_alive)
                and (snap.is_host_idle_offline or ((not snap.account.online) and (snap.grade == "IDLE")))
            )
            if is_offline_idle:
                if self._offline_since_ts <= 0.0:
                    self._offline_since_ts = now
            else:
                self._offline_since_ts = 0.0

            # Respect 10-minute cooldown between automatic cleanup passes
            if self._last_auto_clean_ts > 0.0 and (now - self._last_auto_clean_ts) < 600.0:
                return None

            base_protect = max(MIN_PROTECT_AGE_MIN, int(cfg.get("slot_protect_age_min", 120)))
            has_slot_cap = inv.cap > 0
            trigger_th = int(cfg.get("slot_auto_trigger_threshold", 420))
            alert_th = int(cfg.get("slot_alert_threshold", 450))

            chosen_trigger = ""
            chosen_age = base_protect
            if is_offline_idle and (now - self._offline_since_ts) >= 15.0:
                # Ideal window: Antigravity is closed/idle (zero LS handle locks)
                if inv.cleanable_sub_count > 0:
                    chosen_trigger = "auto_offline"
                    chosen_age = base_protect
                elif has_slot_cap and inv.total_db >= trigger_th and inv.cleanable_30m_count > 0:
                    chosen_trigger = "auto_offline"
                    chosen_age = MIN_PROTECT_AGE_MIN
            elif has_slot_cap and snap.account.online and inv.total_db >= trigger_th:
                if inv.cleanable_sub_count > 0:
                    chosen_trigger = "auto_high_water"
                    chosen_age = base_protect
                elif inv.total_db >= alert_th and inv.cleanable_30m_count > 0:
                    chosen_trigger = "auto_high_water"
                    chosen_age = MIN_PROTECT_AGE_MIN
            elif (not has_slot_cap) and snap.account.online and inv.cleanable_sub_count > 0:
                # Unlimited history mode (v2.35+): when user manually enables auto-clean, gently clean
                # expired old subagents at most once per 30m using base_protect ONLY (never 30m floor / high_water).
                if self._last_periodic_auto_clean_ts <= 0.0 or (now - self._last_periodic_auto_clean_ts) >= 1800.0:
                    chosen_trigger = "auto_periodic"
                    chosen_age = base_protect

            if not chosen_trigger:
                return None
            self._last_auto_clean_ts = now
            if chosen_trigger == "auto_periodic":
                self._last_periodic_auto_clean_ts = now

        res = self.clean_old_subagents(
            protect_age_min=chosen_age,
            trigger=chosen_trigger,
            dry_run=False,
            now_ts=now,
            stop_event=stop_event,
            update_summary=False,
        )
        # Stepped pass down to the 30m hard floor ONLY in legacy capped mode when pool stays high after 2h pass
        need_step2 = (
            has_slot_cap
            and chosen_age > MIN_PROTECT_AGE_MIN
            and not res.error
            and (stop_event is None or not stop_event.is_set())
            and (
                (chosen_trigger == "auto_offline" and res.remaining_db_count >= trigger_th)
                or (chosen_trigger == "auto_high_water" and res.remaining_db_count >= alert_th)
            )
        )
        if need_step2:
            res2 = self.clean_old_subagents(
                protect_age_min=MIN_PROTECT_AGE_MIN,
                trigger=chosen_trigger,
                dry_run=False,
                now_ts=now,
                stop_event=stop_event,
                update_summary=False,
            )
            if not res2.error and (
                res2.removed_count > 0
                or getattr(res2, "skipped_recycle_unavailable_count", 0) > 0
                or res2.skipped_locked_count > 0
                or res2.skipped_changed_count > 0
            ):
                res.removed_count += res2.removed_count
                res.freed_bytes += res2.freed_bytes
                res.skipped_locked_count += res2.skipped_locked_count
                res.skipped_changed_count += res2.skipped_changed_count
                if hasattr(res, "skipped_recycle_unavailable_count"):
                    res.skipped_recycle_unavailable_count += int(
                        getattr(res2, "skipped_recycle_unavailable_count", 0) or 0
                    )
                if (
                    getattr(res2, "last_skip_reason", "")
                    and hasattr(res, "last_skip_reason")
                    and not getattr(res, "last_skip_reason", "")
                ):
                    res.last_skip_reason = getattr(res2, "last_skip_reason", "")
                res.remaining_db_count = res2.remaining_db_count
                res.removed_cids.extend(res2.removed_cids)
            elif res2.error and not res.error and res.removed_count == 0:
                res.error = res2.error

        hm = datetime.datetime.fromtimestamp(res.finished_at).strftime("%H:%M")
        with self._lock:
            if res.error:
                self._last_auto_clean_summary = f"{hm} 自动清理失败: {res.error}"
            elif res.removed_count > 0:
                self._last_auto_clean_summary = f"{hm} 自动清理 {res.removed_count} 条子代理 ({format_bytes_human(res.freed_bytes)})"
        if res.error:
            self.slot_cleaner._append_journal(
                {
                    "at": datetime.datetime.fromtimestamp(res.finished_at).astimezone().isoformat(timespec="seconds"),
                    "trigger": chosen_trigger,
                    "mode": res.mode,
                    "protect_age_min": res.protect_age_min,
                    "error": res.error,
                }
            )
        return res

    def _observe_and_get_rule_timestamps(self, now: float, since_ts: float = 0.0) -> List[float]:
        """Lightweight O(1) stat() check on global GEMINI.md mtime, merged into ledger rule-change history."""
        if self.global_rules_path is not None:
            try:
                st = self.global_rules_path.stat()
                if st.st_mtime_ns != self._last_observed_rules_mtime_ns:
                    self._ledger.record_rule_change(st.st_mtime, now_ts=now)
                    # Only cache mtime_ns when not rejected as future-relative to a historical now_ts call
                    if st.st_mtime <= now + 300.0:
                        self._last_observed_rules_mtime_ns = st.st_mtime_ns
            except OSError:
                pass
        return self._ledger.get_rule_change_timestamps(since_ts)

    def _classify_steps_cached(
        self,
        conv_id: str,
        raw_steps: List[Any],
        switch_timestamps: List[float],
        rule_change_timestamps: Optional[List[float]] = None,
    ) -> List[StepRecord]:
        t_entry = self._transcript_cache.get(conv_id)
        t_stamp = t_entry[0] if t_entry is not None else (0, len(raw_steps))
        if switch_timestamps and raw_steps:
            inc_meta = self._transcript_inc_state.get(conv_id)
            min_ts: Optional[float] = None
            max_ts: Optional[float] = None
            if (
                inc_meta is not None
                and t_entry is not None
                and len(raw_steps) == len(t_entry[1])
                and inc_meta.get("min_step_ts", 0.0) > 0.0
                and inc_meta.get("max_step_ts", 0.0) > 0.0
            ):
                min_ts = float(inc_meta["min_step_ts"])
                max_ts = float(inc_meta["max_step_ts"])
            else:
                for item in raw_steps:
                    ts_v = float(item.timestamp if isinstance(item, _RawStepSlot) else (item.get("timestamp", 0.0) or 0.0))
                    if ts_v > 0.0:
                        if min_ts is None or ts_v < min_ts:
                            min_ts = ts_v
                        if max_ts is None or ts_v > max_ts:
                            max_ts = ts_v
            if min_ts is not None and max_ts is not None:
                lo_sw = min_ts - 2.0
                hi_sw = max_ts + 2.0
                sw_sig = tuple(round(t, 1) for t in sorted(switch_timestamps) if lo_sw <= t <= hi_sw)
            else:
                sw_sig = ()
        else:
            sw_sig = ()
        rule_ts = rule_change_timestamps or []
        rule_sig = tuple(round(t, 1) for t in rule_ts[-64:])
        idle_sec = int(self.config["idle_rewarm_sec"])
        min_cache_tok = int(self.config.get("min_cacheable_tokens", 32000))
        enum_sig = (self._model_enum_map_version, tuple(sorted(self._model_enum_map.items())))
        fresh_store = getattr(self, "_freshness_store", None)
        fresh_sig = int(getattr(fresh_store, "curve_version", 0) or 0) if fresh_store is not None else -1
        cache_sig = (t_stamp, len(raw_steps), sw_sig, rule_sig, idle_sec, min_cache_tok, enum_sig, fresh_sig)
        cached_slot = self._classified_cache.get(conv_id)
        if cached_slot is not None and cached_slot[0] == cache_sig:
            self._classified_cache.move_to_end(conv_id)
            return cached_slot[1]
        steps = classify_steps(
            raw_steps,
            idle_rewarm_sec=idle_sec,
            min_cacheable_tokens=min_cache_tok,
            account_switches=switch_timestamps,
            rule_change_timestamps=rule_ts,
            enum_map=self._model_enum_map,
            use_model_adaptive_idle=True,
            freshness_store=fresh_store,
        )
        self._classified_cache[conv_id] = (cache_sig, steps)
        self._classified_cache.move_to_end(conv_id)
        while len(self._classified_cache) > 256:
            self._classified_cache.popitem(last=False)
        return steps

    @staticmethod
    def _step_wasted_cold(s: StepRecord) -> int:
        if s.classification != "abnormal_miss":
            return 0
        if s.wasted_cold_tokens > 0:
            return int(s.wasted_cold_tokens)
        est_prev = max(0, int(s.total_tokens) - int(s.context_delta))
        return max(0, min(est_prev, int(s.total_tokens)) - int(s.cache_read_tokens))

    @staticmethod
    def _compute_eval_window_stats(
        eval_steps: List[StepRecord],
        eval_recent10: List[StepRecord],
    ) -> Dict[str, Any]:
        """Single source of truth for miss/hit/recovery counters shared by initial build & eval-floor recompute."""
        consec_miss = 0
        consec_start_step = eval_steps[-1].step_index if eval_steps else 0
        for s in reversed(eval_steps):
            if s.classification == "abnormal_miss":
                consec_miss += 1
                consec_start_step = s.step_index
            else:
                break
        abnormal_steps_r10 = [s for s in eval_recent10 if s.classification == "abnormal_miss"]
        abnormal_r10 = len(abnormal_steps_r10)
        hits_r10 = sum(1 for s in eval_recent10 if s.classification == "hit")
        cacheable_r10 = abnormal_r10 + hits_r10
        hit_ratio_r10 = (hits_r10 / cacheable_r10) if cacheable_r10 > 0 else None
        last_abnormal_ts = max((s.timestamp for s in abnormal_steps_r10), default=0.0)
        # Count recovered hits after the latest abnormal_miss in eval_recent10 (skipping valid expected_cold steps)
        tail_hits_after_abn = 0
        if abnormal_r10 > 0 and consec_miss == 0:
            for s in reversed(eval_recent10):
                if s.classification == "abnormal_miss":
                    break
                if s.classification == "hit":
                    tail_hits_after_abn += 1
        _sw = DiagnosticsAndEvaluationMixin._step_wasted_cold
        hit_avg10, hit_avg10_n = compute_cacheable_hit_avg(eval_recent10)
        return {
            "hit_avg10": hit_avg10,
            "hit_avg10_n": hit_avg10_n,
            "consec_miss": consec_miss,
            "consec_miss_start_step": consec_start_step,
            "single_miss": consec_miss == 1,
            "wasted_cold_tokens": sum(_sw(s) for s in eval_recent10),
            "scoped_wasted_cold_tokens": sum(_sw(s) for s in eval_steps),
            "abnormal_in_recent10": abnormal_r10,
            "cacheable_in_recent10": cacheable_r10,
            "recent10_hit_ratio": hit_ratio_r10,
            "first_abnormal_step_in_recent10": abnormal_steps_r10[0].step_index if abnormal_steps_r10 else 0,
            "tail_consec_hits_after_abnormal": tail_hits_after_abn,
            "last_abnormal_ts": last_abnormal_ts,
        }

    @staticmethod
    def _recompute_conv_eval_stats(c: ConversationSummary, eval_since_ts: float) -> None:
        """Restrict a conversation's miss/hit health counters to steps at or after ``eval_since_ts``."""
        src_steps = c._scoped_steps_all or c.recent_steps
        eval_steps = [s for s in src_steps if s.timestamp >= eval_since_ts - 2.0]
        eval_recent10 = [s for s in c.recent_steps if s.timestamp >= eval_since_ts - 2.0]
        st = DiagnosticsAndEvaluationMixin._compute_eval_window_stats(eval_steps, eval_recent10)
        c.consec_miss = st["consec_miss"]
        c.consec_miss_start_step = st["consec_miss_start_step"]
        c.single_miss = st["single_miss"]
        c.wasted_cold_tokens = st["wasted_cold_tokens"]
        c.scoped_wasted_cold_tokens = st["scoped_wasted_cold_tokens"]
        c.abnormal_in_recent10 = st["abnormal_in_recent10"]
        c.cacheable_in_recent10 = st["cacheable_in_recent10"]
        c.recent10_hit_ratio = st["recent10_hit_ratio"]
        c.first_abnormal_step_in_recent10 = st["first_abnormal_step_in_recent10"]
        c.tail_consec_hits_after_abnormal = st["tail_consec_hits_after_abnormal"]
        c.last_abnormal_ts = st["last_abnormal_ts"]
        c.hit_avg10 = st["hit_avg10"]
        c.hit_avg10_n = int(st["hit_avg10_n"])
        latest_st = c.recent_steps[-1] if c.recent_steps else (c._scoped_steps_all[-1] if c._scoped_steps_all else None)
        if latest_st is not None and latest_st.classification != "abnormal_miss":
            c.freshness_invalid_reason = ""
        elif c.freshness_invalid_reason:
            c.freshness_invalid_reason = _format_freshness_invalid_reason(c.consec_miss, c.latest_cache_reason)
        rescue_w = int(getattr(c, "freshness_rescue_sec", 90) or 90)
        if rescue_w != 90:
            c.freshness_zone = _zone_with_rescue(c.freshness_remaining_sec, c.freshness_invalid_reason, rescue_w)
        else:
            c.freshness_zone = _compute_freshness_zone(c.freshness_remaining_sec, c.freshness_invalid_reason)

    @staticmethod
    def _count_steps_in_window(c: ConversationSummary, lo_ts: float, hi_ts: float) -> Tuple[int, int]:
        """Scan conversation steps within [lo_ts, hi_ts] without early break so tail-appended OOO steps never truncate."""
        src = c._scoped_steps_all or c.recent_steps
        hits = 0
        abns = 0
        for s in src:
            if lo_ts <= s.timestamp <= hi_ts:
                if s.classification == "hit":
                    hits += 1
                elif s.classification == "abnormal_miss":
                    abns += 1
        return hits, abns

    @classmethod
    def _select_cache_health_signals(
        cls,
        recent_active: List[ConversationSummary],
        *,
        now_ts: float,
        eval_cutoff_ts: float,
        eval_end_ts: float,
        is_historical_rating: bool,
        hr_key: str,
        is_custom_account_view: bool,
        is_all_accounts_mixed: bool = False,
    ) -> Tuple[int, bool, Optional[ConversationSummary], Optional[ConversationSummary]]:
        """Derive cache T1/WARN health signals with recovery clearance, 10m aging, and subagent single-step jitter denoising."""
        max_consec_miss = max((c.consec_miss for c in recent_active), default=0)

        anchor_ts = eval_end_ts if eval_end_ts > 0.0 else now_ts
        win10_lo = max(anchor_ts - 600.0, eval_cutoff_ts - 2.0)
        win10_hi = anchor_ts + 2.0
        is_live_aging = (not is_historical_rating) and (hr_key == "30m") and (not is_custom_account_view)

        eval_mains = [c for c in recent_active if not c.is_subagent]
        eval_subs = [c for c in recent_active if c.is_subagent]

        # Inspect ALL severe frequent-miss candidates (never short-circuit on the first downgraded stale conv!)
        can_downgrade_stale_severe = bool(
            is_historical_rating
            and hr_key == "7d"
            and (not is_all_accounts_mixed)
        )
        severe_frequent_miss_conv: Optional[ConversationSummary] = None
        for c in recent_active:
            if not (
                c.abnormal_in_recent10 >= 4
                and c.cacheable_in_recent10 >= 4
                and (c.recent10_hit_ratio is not None and c.recent10_hit_ratio < 0.5)
            ):
                continue
            if (
                can_downgrade_stale_severe
                and c.consec_miss == 0
                and c.last_abnormal_ts > 0.0
                and (anchor_ts - c.last_abnormal_ts) >= 86400.0
                and any(
                    m.conversation_id != c.conversation_id
                    and m.abnormal_in_recent10 == 0
                    and m.cacheable_in_recent10 >= 2
                    and m.latest_timestamp > c.last_abnormal_ts + 3600.0
                    for m in eval_mains
                )
            ):
                # Stale (>24h) historical frequent-miss conv that already recovered and was followed by
                # healthy same-account main conversations degrades to WARN via unstable_candidates below.
                continue
            if severe_frequent_miss_conv is None:
                severe_frequent_miss_conv = c

        win10_stats: Dict[str, Tuple[int, int]] = {
            c.conversation_id: cls._count_steps_in_window(c, win10_lo, win10_hi)
            for c in recent_active
        }

        def _other_pool_health(pool: List[ConversationSummary], exclude_cid: str) -> Tuple[int, int]:
            th, ta = 0, 0
            for other in pool:
                if other.conversation_id == exclude_cid:
                    continue
                oh, oa = win10_stats.get(other.conversation_id, (0, 0))
                th += oh
                ta += oa
            return th, ta

        def _main_has_active_cache_issue(m: ConversationSummary) -> bool:
            if m.consec_miss >= 2:
                return True
            if win10_stats.get(m.conversation_id, (0, 0))[1] > 0:
                return True
            if m.abnormal_in_recent10 >= 2:
                need_h = 3 if m.abnormal_in_recent10 == 2 else 4
                if m.tail_consec_hits_after_abnormal < need_h:
                    return True
            if m.consec_miss == 1 or m.single_miss:
                if not is_live_aging:
                    return True
                if m.last_abnormal_ts <= 0.0 or (anchor_ts - m.last_abnormal_ts) < 600.0:
                    return True
                other_h, other_a = _other_pool_health(eval_mains, m.conversation_id)
                if not (other_h >= 2 and other_a == 0):
                    return True
            return False

        has_verified_healthy_main = False
        for m in eval_mains:
            if _main_has_active_cache_issue(m):
                continue
            if not is_historical_rating:
                if win10_stats.get(m.conversation_id, (0, 0))[0] >= 1:
                    has_verified_healthy_main = True
                    break
            else:
                if m.cacheable_in_recent10 >= 1:
                    has_verified_healthy_main = True
                    break

        all_mains_win10_abn = sum(win10_stats.get(m.conversation_id, (0, 0))[1] for m in eval_mains)
        mains_fully_healthy = (
            has_verified_healthy_main
            and bool(eval_mains)
            and (all_mains_win10_abn == 0)
            and not any(_main_has_active_cache_issue(m) for m in eval_mains)
        )
        allow_sub_single_denoise = mains_fully_healthy and (not is_all_accounts_mixed)

        def _is_single_miss_aged_out(c: ConversationSummary, pool: List[ConversationSummary]) -> bool:
            if not is_live_aging:
                return False
            if c.last_abnormal_ts <= 0.0 or (anchor_ts - c.last_abnormal_ts) < 600.0:
                return False
            other_hits, other_abns = _other_pool_health(pool, c.conversation_id)
            if other_hits >= 2 and other_abns == 0:
                return True
            # For stale (>10m) subagent single_miss, verified fully-healthy mains also prove recovery
            if c.is_subagent and allow_sub_single_denoise:
                main_hits = sum(win10_stats.get(m.conversation_id, (0, 0))[0] for m in eval_mains)
                if main_hits >= 2:
                    return True
            return False

        active_main_single = any(
            c.single_miss and not _is_single_miss_aged_out(c, eval_mains)
            for c in eval_mains
        )
        active_sub_single_convs = [
            c
            for c in eval_subs
            if c.single_miss and not _is_single_miss_aged_out(c, eval_subs)
        ]
        # Concurrent subagent burst check counts distinct subagents with recent (<10m) single_miss
        recent_sub_single_convs = [
            c
            for c in active_sub_single_convs
            if c.last_abnormal_ts <= 0.0 or (anchor_ts - c.last_abnormal_ts) < 600.0
        ]
        recent_sub_single_count = len(recent_sub_single_convs)
        all_recent_sub_light = bool(recent_sub_single_convs) and all(
            _is_light_immune_model(c.model_raw or c.model) for c in recent_sub_single_convs
        )
        if active_main_single:
            any_single_miss = True
        elif recent_sub_single_count >= 2:
            if allow_sub_single_denoise and all_recent_sub_light and len(eval_subs) >= 6:
                any_single_miss = bool(
                    recent_sub_single_count >= 3
                    and (recent_sub_single_count / float(len(eval_subs))) >= 0.25
                )
            else:
                any_single_miss = True
        elif active_sub_single_convs and not allow_sub_single_denoise:
            any_single_miss = True
        else:
            any_single_miss = False

        unstable_candidates: List[ConversationSummary] = []
        for c in recent_active:
            if c.abnormal_in_recent10 < 2:
                continue
            if c.abnormal_in_recent10 >= 4 or c.consec_miss >= 1:
                unstable_candidates.append(c)
                continue
            # Both main and subagent conversations with 2..3 abnormal misses MUST satisfy recovery clearance (never silently bypassed!)
            need_hits = 3 if c.abnormal_in_recent10 == 2 else 4
            if is_historical_rating and hr_key != "30m":
                if c.last_abnormal_ts > 0.0:
                    c_lo = max(c.last_abnormal_ts - 600.0, eval_cutoff_ts - 2.0)
                    c_hi = min(c.last_abnormal_ts + 600.0, anchor_ts + 2.0)
                    other_main_abns = sum(
                        cls._count_steps_in_window(m, c_lo, c_hi)[1]
                        for m in eval_mains
                        if m.conversation_id != c.conversation_id
                    )
                else:
                    other_main_abns = 1
            else:
                _oh_m, other_main_abns = _other_pool_health(eval_mains, c.conversation_id)
            if c.tail_consec_hits_after_abnormal >= need_hits and other_main_abns == 0:
                continue
            if (
                is_live_aging
                and c.last_abnormal_ts > 0.0
                and (anchor_ts - c.last_abnormal_ts) >= 600.0
                and c.tail_consec_hits_after_abnormal >= 1
                and all_mains_win10_abn == 0
            ):
                continue
            unstable_candidates.append(c)

        unstable_recovery_conv: Optional[ConversationSummary] = None
        if unstable_candidates:
            unstable_candidates.sort(
                key=lambda c: (0 if not c.is_subagent else 1, -c.abnormal_in_recent10, -c.latest_timestamp)
            )
            unstable_recovery_conv = unstable_candidates[0]

        return max_consec_miss, any_single_miss, severe_frequent_miss_conv, unstable_recovery_conv

    @staticmethod
    def _compute_smoothed_conv_tps(
        gens: List[Optional[Any]],
        fallback_model: str = "",
        enum_map: Optional[Dict[str, str]] = None,
        max_window: int = 5,
        step_models: Optional[List[str]] = None,
    ) -> Optional[float]:
        """Robust recent-10-step average speed ("平均速度") of the latest model family.

        Delegates to ``_compute_robust_conv_tps_stats`` (``compute_robust_avg_tps``) and falls back to the
        legacy stream-weighted mean only when no sample passes even the weak 30 tok / 0.5s gate.
        """
        stats, fallback = DiagnosticsAndEvaluationMixin._compute_robust_conv_tps_stats(
            gens, fallback_model=fallback_model, enum_map=enum_map, step_models=step_models
        )
        return stats.value if stats.value is not None else fallback

    @staticmethod
    def _compute_robust_conv_tps_stats(
        gens: List[Optional[Any]],
        fallback_model: str = "",
        enum_map: Optional[Dict[str, str]] = None,
        max_window: int = 20,
        step_models: Optional[List[str]] = None,
    ) -> Tuple[Any, Optional[float]]:
        """Collect up to 20 trailing same-family steps (one entry per step) and run the robust estimator.

        Stops scanning backward on model-family switch so Hydrogen/Neon/Carbon never mix decode speeds,
        never projects the latest fallback_model onto unlabeled historical steps of another family,
        and anchors on trailing step_models/fallback_model even when the newest step has no DB row yet.
        Returns ``(RobustTpsStats, legacy_weighted_fallback)``.
        """
        empty = compute_robust_avg_tps([])
        if not gens:
            return empty, None
        limit = max(20, int(max_window))
        has_step_models = bool(step_models is not None and len(step_models) == len(gens))
        fb_clean = _clean_model_hint(fallback_model)

        any_explicit_model = False
        for i, g in enumerate(gens):
            gm = _clean_model_hint(getattr(g, "model_label", "")) if g is not None else ""
            sm = _clean_model_hint(step_models[i]) if has_step_models else ""
            if gm or sm:
                any_explicit_model = True
                break

        last_g = gens[-1]
        last_raw = _clean_model_hint(getattr(last_g, "model_label", "")) if last_g is not None else ""
        if not last_raw and has_step_models:
            last_raw = _clean_model_hint(step_models[-1])
        if last_raw:
            target_fam = classify_speed_model_family(last_raw, enum_map=enum_map)
        elif last_g is None and fb_clean:
            # Newest aligned step is not yet in SQLite; anchor on the current conversation model to avoid stale cross-family leak
            target_fam = classify_speed_model_family(fb_clean, enum_map=enum_map)
        elif (not any_explicit_model) and fb_clean:
            target_fam = classify_speed_model_family(fb_clean, enum_map=enum_map)
        else:
            target_fam = ""

        samples: List[Tuple[Optional[float], Optional[float], int]] = []
        scanned = 0
        for i in range(len(gens) - 1, -1, -1):
            if scanned >= limit:
                break
            scanned += 1
            g = gens[i]
            gm = _clean_model_hint(getattr(g, "model_label", "")) if g is not None else ""
            sm = _clean_model_hint(step_models[i]) if has_step_models else ""
            eff_raw = gm or sm
            if eff_raw:
                g_fam = classify_speed_model_family(eff_raw, enum_map=enum_map)
                if not target_fam:
                    target_fam = g_fam
                elif g_fam != target_fam:
                    break
            elif any_explicit_model:
                # Unlabeled step in a mixed/labeled stream must NOT inherit another model's family
                continue
            if g is None:
                samples.append((None, None, 0))
                continue
            model_for_tps = eff_raw or (fb_clean if not any_explicit_model else "")
            eff_tps = resolve_gen_clean_tps(g, model_for_tps, enum_map=enum_map)
            if eff_tps is not None:
                samples.append(
                    (
                        eff_tps,
                        getattr(g, "streaming_sec", None),
                        int(getattr(g, "output_tokens", 0) or 0),
                    )
                )
            else:
                samples.append((None, None, 0))
        valid = [s for s in samples if s[0] is not None]
        if not valid:
            return empty, None
        stats = compute_robust_avg_tps(list(reversed(samples)), 0.0)
        return stats, compute_weighted_avg_tps(valid)

    def _evaluate_conv_speed_window(
        self,
        c: ConversationSummary,
        pairs: List[Tuple[Optional[StepRecord], Any]],
    ) -> None:
        """Evaluate up to the latest 5 aligned (step, gen) pairs using per-model speed thresholds & sustained_slow."""
        cfg_tps = float(self.config["slow_tps_threshold"])
        cfg_ttft = float(self.config["slow_ttft_threshold_sec"])
        max_ctx = int(c.max_context_tokens or 0) or 512000
        evaluated: List[Dict[str, Any]] = []
        for st, g in pairs[-5:]:
            if g is None:
                continue
            m_str = (
                _clean_model_hint(st.model if st is not None else "")
                or _clean_model_hint(getattr(g, "model_label", ""))
                or _clean_model_hint(c.model_raw or c.model)
            )
            eff_tps = resolve_gen_clean_tps(g, m_str, enum_map=self._model_enum_map)
            ctx_tok = st.total_tokens if st is not None else c.context_tokens
            mc = st.active_media_count if st is not None else c.active_media_count
            mb = st.active_media_bytes if st is not None else c.active_media_bytes
            sp_st, med_ex = self._classify_speed_ex(
                g.output_tokens,
                eff_tps,
                g.ttft_sec,
                ctx_tok,
                streaming_sec=g.streaming_sec,
                active_media_count=mc,
                active_media_bytes=mb,
                model=m_str,
                max_context_tokens=max_ctx,
            )
            th = resolve_model_speed_thresholds(m_str, cfg_tps, cfg_ttft, enum_map=self._model_enum_map)
            is_long_stream = bool(
                g.output_tokens >= 500
                and (g.streaming_sec is None or g.streaming_sec >= 1.5)
            )
            is_low_tps = bool(
                is_long_stream
                and eff_tps is not None
                and eff_tps < th.slow_tps
            )
            is_severe_tps = bool(is_low_tps and eff_tps is not None and eff_tps < th.slow_tps * 0.75)
            ctx_allow = compute_large_ctx_ttft_allowance(ctx_tok, max_ctx)
            media_mb = max(0.0, float(mb)) / (1024.0 * 1024.0)
            media_grace = min(120.0, max(0, int(mc)) * 3.0 + media_mb * 10.0)
            is_extreme_ttft = bool(
                g.ttft_sec is not None
                and g.ttft_sec >= max(120.0, th.slow_ttft * 2.0 + ctx_allow + media_grace)
            )
            evaluated.append(
                {
                    "status": sp_st,
                    "media_ex": med_ex,
                    "th": th,
                    "is_low_tps": is_low_tps,
                    "is_severe_tps": is_severe_tps,
                    "is_extreme_ttft": is_extreme_ttft,
                    "is_long_clean_tps": bool(is_long_stream and eff_tps is not None),
                    "has_retry_err": bool((getattr(g, "retry_error", "") or "").strip()),
                }
            )
        if not evaluated:
            return
        last_ev = evaluated[-1]
        c.speed_status = last_ev["status"]
        c.media_ttft_exempted = last_ev["media_ex"]
        c.effective_slow_tps_th = last_ev["th"].slow_tps
        c.effective_slow_ttft_th = last_ev["th"].slow_ttft

        measured = [r for r in evaluated if r["status"] != "unknown"]
        if not measured:
            c.sustained_slow = False
            return
        # Guard against washing out sustained low-TPS throttling with short burst/tool-call steps:
        # only a verified long-stream clean TPS (>=500 tok, >=1.5s) can clear sustained low-TPS.
        eff_measured = list(measured)
        trailing_unverified_tps = False
        while eff_measured and eff_measured[-1]["status"] == "ok" and not eff_measured[-1]["is_long_clean_tps"]:
            trailing_unverified_tps = True
            eff_measured.pop()
        if trailing_unverified_tps and eff_measured and eff_measured[-1]["status"] == "slow" and eff_measured[-1]["is_low_tps"]:
            lat_prev = eff_measured[-1]
            prev_slow_cnt = sum(1 for r in eff_measured if r["status"] == "slow")
            prev_sustained = bool(
                lat_prev["is_severe_tps"]
                or lat_prev["is_extreme_ttft"]
                or (len(eff_measured) >= 2 and eff_measured[-2]["status"] == "slow")
                or prev_slow_cnt >= 3
                or (len(eff_measured) == 1 and lat_prev["is_low_tps"])
            )
            if prev_sustained:
                c.speed_status = "slow"
                c.sustained_slow = True
                return

        if measured[-1]["status"] != "slow":
            c.sustained_slow = False
            return
        lat = measured[-1]
        slow_cnt = sum(1 for r in measured if r["status"] == "slow")
        c.sustained_slow = bool(
            lat["is_severe_tps"]
            or lat["is_extreme_ttft"]
            or (len(measured) >= 2 and measured[-2]["status"] == "slow")
            or slow_cnt >= 3
            or (len(measured) == 1 and lat["is_low_tps"])
        )

    @staticmethod
    def _format_cache_culprit_summary(conv: Optional[ConversationSummary]) -> str:
        """Format culprit conversation short id + occurrence date, e.g. '1a5df4 (11-20)'."""
        if conv is None:
            return ""
        ts_c = conv.last_abnormal_ts if conv.last_abnormal_ts > 0.0 else conv.latest_timestamp
        if ts_c > 0.0:
            md = datetime.datetime.fromtimestamp(ts_c).strftime("%m-%d")
            return f"{conv.short_id} ({md})"
        return conv.short_id

    @staticmethod
    def _merge_account_hourly_buckets(
        ledger_hourly: Dict[int, Dict[str, Any]],
        scan_hourly: Dict[int, Dict[str, Any]],
        deg_min: int = 400,
    ) -> Dict[int, Dict[str, Any]]:
        """Merge persisted ledger & scanned hourly buckets with self-healing 0-step ghost drop, live-load priority, and full multi-dim passthrough."""
        merged_hourly: Dict[int, Dict[str, Any]] = {}
        dm = max(1, int(deg_min or 400))
        for hk in set(ledger_hourly.keys()) | set(scan_hourly.keys()):
            l_rec = ledger_hourly.get(hk)
            s_rec = scan_hourly.get(hk)
            l_steps = int(l_rec.get("steps", 0) or 0) if l_rec else 0
            s_steps = int(s_rec.get("steps", 0) or 0) if s_rec else 0
            steps_v = max(l_steps, s_steps)
            # Self-heal legacy 0-step phantom degraded buckets written by older versions
            if steps_v <= 0:
                continue
            deg_v = bool((l_rec and l_rec.get("degraded")) or (s_rec and s_rec.get("degraded")))
            l_dk = str((l_rec.get("dk") or l_rec.get("degraded_kind") or "")) if l_rec else ""
            s_dk = str((s_rec.get("dk") or s_rec.get("degraded_kind") or "")) if s_rec else ""
            dk_v = _pick_more_severe_deg_kind(l_dk, s_dk)
            if deg_v and dk_v == "t1_single":
                # Account-wide degradation (d=True) MUST NOT be downgraded/whitewashed by t1_single
                dk_v = ""
            l_at_raw = l_rec.get("degraded_24h_at") if l_rec else None
            s_at_raw = s_rec.get("degraded_24h_at") if s_rec else None
            l_at = (
                int(l_at_raw)
                if (l_at_raw is not None and not isinstance(l_at_raw, bool) and int(l_at_raw) > 0)
                else None
            )
            s_at = (
                int(s_at_raw)
                if (s_at_raw is not None and not isinstance(s_at_raw, bool) and int(s_at_raw) > 0)
                else None
            )
            if not deg_v:
                deg_at: Optional[int] = None
            elif (
                l_rec is not None
                and l_steps > 0
                and l_at is not None
                and s_at is not None
                and l_at >= dm
                and s_at >= dm
            ):
                deg_at = max(l_at, s_at)
            else:
                deg_at = _pick_preferred_deg_at(l_at, s_at, deg_min=dm)

            m_v = max(int(l_rec.get("m", 0) or 0) if l_rec else 0, int(s_rec.get("m", 0) or 0) if s_rec else 0)
            sub_v = max(int(l_rec.get("sub", 0) or 0) if l_rec else 0, int(s_rec.get("sub", 0) or 0) if s_rec else 0)
            lt_v = min(
                steps_v,
                max(int(l_rec.get("lt", 0) or 0) if l_rec else 0, int(s_rec.get("lt", 0) or 0) if s_rec else 0),
            )
            p3_v = min(
                steps_v,
                max(int(l_rec.get("p3", 0) or 0) if l_rec else 0, int(s_rec.get("p3", 0) or 0) if s_rec else 0),
            )
            uc_v = max(int(l_rec.get("uc", 0) or 0) if l_rec else 0, int(s_rec.get("uc", 0) or 0) if s_rec else 0)
            src_v = _merge_deg_src(l_rec.get("src", 0) if l_rec else 0, s_rec.get("src", 0) if s_rec else 0) if deg_v else 0
            merged_hourly[hk] = {
                "steps": steps_v,
                "degraded": deg_v,
                "degraded_24h_at": deg_at,
                "dk": dk_v,
                "m": m_v,
                "sub": sub_v,
                "lt": lt_v,
                "p3": p3_v,
                "uc": uc_v,
                "src": src_v,
            }
        return merged_hourly

    @staticmethod
    def _compute_recent_unsettled_recovery_steps(
        merged_hourly: Dict[int, Dict[str, Any]],
        now_ts: float,
    ) -> int:
        """Return max rolling-24h healthy steps strictly after the latest degradation hour and strictly before current hour.

        Requires >= 3 non-empty purely healthy hours strictly after ``last_deg_h`` and strictly before
        ``int(now_ts // 3600)``; otherwise returns 0. Bounded O(360) horizon.
        """
        if not merged_hourly:
            return 0
        cur_h = int(float(now_ts) // 3600)
        min_horizon_h = cur_h - 360
        last_deg_h: Optional[int] = None
        parsed: Dict[int, Tuple[int, bool]] = {}
        for raw_h, rec in merged_hourly.items():
            try:
                hk = int(raw_h)
            except (TypeError, ValueError):
                continue
            if hk < min_horizon_h or not isinstance(rec, dict):
                continue
            deg_v = bool(rec.get("degraded", False))
            steps_v = max(0, int(rec.get("steps", 0) or 0))
            if deg_v and (last_deg_h is None or hk > last_deg_h):
                last_deg_h = hk
            parsed[hk] = (steps_v, deg_v)

        clean_map: Dict[int, int] = {}
        for hk, (steps_v, deg_v) in parsed.items():
            if hk >= cur_h or deg_v or steps_v <= 0:
                continue
            if last_deg_h is not None and hk <= last_deg_h:
                continue
            clean_map[hk] = steps_v

        if len(clean_map) < 3:
            return 0

        min_c = min(clean_map.keys())
        max_c = max(clean_map.keys())
        best_steps = 0
        win_steps = 0
        win_hours = 0
        for end_h in range(min_c, max_c + 1):
            enter_s = clean_map.get(end_h, 0)
            if enter_s > 0:
                win_steps += enter_s
                win_hours += 1
            leave_h = end_h - 24
            if leave_h >= min_c:
                leave_s = clean_map.get(leave_h, 0)
                if leave_s > 0:
                    win_steps -= leave_s
                    win_hours -= 1
            if win_hours >= 3 and win_steps > best_steps:
                best_steps = win_steps
        return best_steps

    def _get_account_completed_daily_history(
        self,
        account_label: str,
        now: float,
        today_start: float,
        today_str: str,
        timeline: List[Tuple[float, str]],
        fallback_label: str = "",
    ) -> List[Dict[str, Any]]:
        """Merge persisted & scanned hourly buckets into strictly settled rolling-24h peaks + legacy completed daily ledger."""
        acct_low = (account_label or "").strip().lower()
        if not acct_low:
            return []
        self._get_cached_history_daily_profiles(
            now, today_start, today_str, timeline, fallback_label=fallback_label
        )
        # 1. Fuse hourly buckets by hour_epoch BEFORE sliding-window evaluation (preserves cross-midnight windows after cleanup)
        acct_tier_h = self._ledger.get_account_tier(account_label) if hasattr(self._ledger, "get_account_tier") else ""
        acct_deg_min_h = _tier_deg_min(acct_tier_h)
        ledger_hourly = self._ledger.get_account_hourly_buckets(account_label)
        scan_hourly = self._hist_hourly_buckets_cache.get(acct_low, {})
        merged_hourly = self._merge_account_hourly_buckets(ledger_hourly, scan_hourly, deg_min=acct_deg_min_h)

        settled_recs = compute_settled_rolling_24h_records(merged_hourly, now_ts=now)
        settled_by_day: Dict[str, Dict[str, Any]] = {r["date"]: r for r in settled_recs}

        # 2. Legacy daily_step_profiles fallback ONLY for pre-upgrade dates strictly earlier than
        #    both yesterday AND this account's earliest hourly bucket date (prevents calendar-day
        #    profiles written post-upgrade from cross-contaminating rolling-24h settled peaks!).
        yesterday_str = datetime.datetime.fromtimestamp(today_start - 43200.0).strftime("%Y-%m-%d")
        first_hourly_day = (
            datetime.datetime.fromtimestamp((min(merged_hourly.keys()) + 1) * 3600 - 1).strftime("%Y-%m-%d")
            if merged_hourly
            else ""
        )
        ledger_days = self._ledger.get_account_daily_profiles(account_label)
        legacy_days = {
            d: rec
            for d, rec in ledger_days.items()
            if d < yesterday_str
            and d not in settled_by_day
            and (not first_hourly_day or d < first_hourly_day)
        }

        all_dates = sorted(set(settled_by_day.keys()) | set(legacy_days.keys()))
        merged: List[Dict[str, Any]] = []
        for d_str in all_dates:
            r_set = settled_by_day.get(d_str)
            r_leg = legacy_days.get(d_str)
            deg_at = _pick_preferred_deg_at(
                r_set.get("degraded_at") if r_set else None,
                r_leg.get("degraded_at") if r_leg else None,
                deg_min=acct_deg_min_h,
            )
            safe_vals = [int(r.get("safe_steps", 0) or 0) for r in (r_set, r_leg) if r is not None]
            safe_s = max(safe_vals) if safe_vals else 0
            if deg_at is not None:
                safe_s = min(safe_s, max(0, deg_at - 1))
            entry: Dict[str, Any] = {"date": d_str, "safe_steps": safe_s, "degraded_at": deg_at}
            if r_set is not None:
                post_safe = int(r_set.get("post_deg_safe_steps", 0) or 0)
                if post_safe > 0:
                    entry["post_deg_safe_steps"] = post_safe
            merged.append(entry)
        return merged

    @staticmethod
    def _format_timeout_dur_short(dur_sec: Optional[float]) -> str:
        if dur_sec is None or dur_sec <= 0:
            return ""
        total = int(round(dur_sec))
        if total >= 3600 and total % 3600 == 0:
            return f"{total // 3600}h"
        if total >= 60 and total % 60 == 0:
            return f"{total // 60}m"
        if total >= 60:
            return f"{total // 60}m{total % 60}s"
        return f"{dur_sec:.0f}s"

    def _annotate_log_events_with_conversations(
        self,
        events: List[LogEvent],
        known_convs: List[ConversationSummary],
    ) -> List[LogEvent]:
        """Match language_server.log error timestamps against point-in-time ERROR_MESSAGE (±6s) and USER_INPUT snapshots."""
        if not events:
            return events
        conv_map = {c.conversation_id: c for c in known_convs}
        tk_by_key: Dict[str, str] = {}
        tailer = getattr(self, "_log_tailer", None)
        if tailer is not None and hasattr(tailer, "query_window_with_meta"):
            try:
                lo_ts = min(ev.timestamp for ev in events) - 2.0
                hi_ts = max(ev.timestamp for ev in events) + 2.0
                for tev, ttk in tailer.query_window_with_meta(lo_ts, hi_ts):
                    if tev.category == "timeout":
                        tk_by_key[tev.event_key] = ttk
            except Exception:
                tk_by_key = {}
        out: List[LogEvent] = []
        for ev in events:
            if ev.category not in ("timeout", "503", "403"):
                out.append(ev)
                continue
            cur_tk = tk_by_key.get(ev.event_key, getattr(ev, "timeout_kind", "inference_server")) if ev.category == "timeout" else getattr(ev, "timeout_kind", "inference_server")
            best_cid = ""
            best_snap_mc = 0
            best_snap_mb = 0
            best_snap_ctx = 0
            best_key: Optional[Tuple[int, int, float]] = None

            # Stage 1: Exact point-in-time ERROR_MESSAGE match (±6s)
            for cid, err_entries in self._transcript_error_ts.items():
                if not err_entries:
                    continue
                is_sub = 1 if self._is_cached_subagent(cid, conv_map) else 0
                for entry in err_entries:
                    ets = float(entry[0])
                    etxt = str(entry[1])
                    s_mc = int(entry[2]) if len(entry) >= 5 else 0
                    s_mb = int(entry[3]) if len(entry) >= 5 else 0
                    s_ctx = int(entry[4]) if len(entry) >= 5 else 0
                    diff = abs(ets - ev.timestamp)
                    if diff > 6.0:
                        continue
                    if ev.category == "timeout":
                        if "timeout" in etxt or "deadline" in etxt or "timed out" in etxt:
                            rel_rank = 0
                        else:
                            # Empty or unrelated ERROR_MESSAGE must not upgrade an unverified timeout into InferenceServer
                            rel_rank = 2
                    elif ev.category == "503":
                        rel_rank = 0 if ("503" in etxt or "capacity" in etxt or "unavailable" in etxt or "exhausted" in etxt) else 1
                    else:
                        rel_rank = 0 if ("403" in etxt or "permission" in etxt or "tos" in etxt) else 1
                    cand_key = (rel_rank, is_sub, diff)
                    if best_key is None or cand_key < best_key:
                        best_key = cand_key
                        best_cid = cid
                        best_snap_mc = s_mc
                        best_snap_mb = s_mb
                        best_snap_ctx = s_ctx

            stage1_matched = bool(best_cid and best_key is not None and best_key[0] < 2)
            stage2_matched = False
            # Stage 2: Fallback USER_INPUT / /compact snapshot match (ev.timestamp - dur_sec ±20s) for long >=60s timeouts.
            # Also allow Stage 2 to override an unrelated non-timeout Stage 1 error (rel_rank == 2).
            if (
                (not best_cid or (best_key is not None and best_key[0] >= 2))
                and ev.category == "timeout"
                and ev.duration_sec is not None
                and ev.duration_sec >= 60.0
                and self._transcript_tail_meta
            ):
                est_start = ev.timestamp - float(ev.duration_sec)
                best_u_key: Optional[Tuple[int, float]] = None
                for cid, tmeta in self._transcript_tail_meta.items():
                    u_snaps = tmeta[0]
                    if not u_snaps:
                        continue
                    is_sub = 1 if self._is_cached_subagent(cid, conv_map) else 0
                    for u_ts, u_mc, u_mb, u_ctx in u_snaps:
                        diff = abs(est_start - u_ts)
                        if diff > 20.0:
                            continue
                        cand_u = (is_sub, diff)
                        if best_u_key is None or cand_u < best_u_key:
                            best_u_key = cand_u
                            best_cid = cid
                            best_snap_mc = int(u_mc)
                            best_snap_mb = int(u_mb)
                            best_snap_ctx = int(u_ctx)
                            stage2_matched = True

            if best_cid:
                conv_obj = conv_map.get(best_cid)
                title = conv_obj.title if conv_obj is not None else self._resolve_conv_title(best_cid)
                title_part = f" {truncate_display_width(title, 22)}" if title else ""
                tag = f"{best_cid[:6]}{title_part}"

                # Backfill LogEvent.model from culprit conversation's nearest prior non-empty model
                resolved_model = ""
                ev_ts_lim = ev.timestamp + 5.0
                if conv_obj is not None:
                    for src_steps in (conv_obj._scoped_steps_all, conv_obj.recent_steps):
                        if not src_steps:
                            continue
                        for st_m in reversed(src_steps):
                            if st_m.timestamp <= ev_ts_lim and st_m.model:
                                resolved_model = format_model_name(st_m.model, enum_map=self._model_enum_map)
                                break
                        if resolved_model:
                            break
                    if not resolved_model and conv_obj.model and conv_obj.model != "未知模型":
                        resolved_model = conv_obj.model
                if not resolved_model:
                    tc_ent = self._transcript_cache.get(best_cid)
                    if tc_ent is not None and tc_ent[1]:
                        for raw_m_item in reversed(tc_ent[1]):
                            rts = float(
                                raw_m_item.timestamp
                                if isinstance(raw_m_item, _RawStepSlot)
                                else (raw_m_item.get("timestamp", 0.0) or 0.0)
                            )
                            rm = str(
                                raw_m_item.model
                                if isinstance(raw_m_item, _RawStepSlot)
                                else (raw_m_item.get("model", "") or "")
                            ).strip()
                            if rts <= ev_ts_lim and rm:
                                resolved_model = format_model_name(rm, enum_map=self._model_enum_map)
                                break
                if resolved_model == "未知模型":
                    resolved_model = ""

                # Heavy-media upload timeout attribution requires credible binding (Stage 1 keyword match or Stage 2 USER_INPUT start match)
                credible_media_binding = bool(stage1_matched or stage2_matched)
                is_heavy_media_to = False
                if ev.category == "timeout" and credible_media_binding:
                    if (
                        best_snap_mb >= 5 * 1024 * 1024
                        or best_snap_mc >= 10
                        or (best_snap_ctx >= 400_000 and best_snap_mb >= 2 * 1024 * 1024)
                    ):
                        is_heavy_media_to = True

                if is_heavy_media_to:
                    hm_match = re.match(r"^(\[\d{2}:\d{2}:\d{2}\])\s*", ev.summary or "")
                    hm_prefix = f"{hm_match.group(1)} " if hm_match else ""
                    dur_short = self._format_timeout_dur_short(ev.duration_sec)
                    dur_part = f" ({dur_short})" if dur_short else ""
                    media_part = f" [附件{best_snap_mc}项({format_media_size(best_snap_mb)})]"
                    new_summary = f"{hm_prefix}多模态上传超时{dur_part} · {tag}{media_part}"
                else:
                    new_summary = ev.summary if tag in ev.summary else f"{ev.summary} · {tag}"

                if is_heavy_media_to:
                    new_tk = "heavy_media"
                elif (
                    ev.category == "timeout"
                    and cur_tk == "unverified_source"
                    and best_key is not None
                    and best_key[0] <= 1
                ):
                    new_tk = "inference_server"
                else:
                    new_tk = cur_tk
                out.append(
                    LogEvent(
                        timestamp=ev.timestamp,
                        category=ev.category,
                        summary=new_summary,
                        event_key=ev.event_key,
                        model=resolved_model or ev.model,
                        duration_sec=ev.duration_sec,
                        is_heavy_media_timeout=is_heavy_media_to,
                        is_proxy_outage_timeout=ev.is_proxy_outage_timeout,
                        is_verify_challenge_403=ev.is_verify_challenge_403,
                        is_verified_inference_503=getattr(ev, "is_verified_inference_503", False),
                        is_stage1_bound=stage1_matched,
                        media_count=best_snap_mc,
                        media_bytes=best_snap_mb,
                        culprit_cid=best_cid,
                        timeout_kind=new_tk,
                    )
                )
            else:
                if ev.category == "timeout" and cur_tk != getattr(ev, "timeout_kind", "inference_server"):
                    out.append(replace(ev, timeout_kind=cur_tk))
                else:
                    out.append(ev)
        return out

    def _annotate_proxy_outage_timeouts(
        self,
        events: List[LogEvent],
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        account_since_ts: float = 0.0,
    ) -> List[LogEvent]:
        """Mark stream timeouts that coincided with a verified cross-endpoint proxy disconnect / TLS timeout wave."""
        if not events:
            return events
        out: List[LogEvent] = []
        for ev in events:
            if (
                ev.category == "timeout"
                and (not ev.is_heavy_media_timeout)
                and (not ev.is_proxy_outage_timeout)
                and self._log_tailer.has_proxy_outage_near_timeout(
                    ev.timestamp,
                    ev.duration_sec,
                    account_filter_fn=account_filter_fn,
                    account_since_ts=account_since_ts,
                )
            ):
                summ = ev.summary or ""
                if "流超时" in summ:
                    new_summary = summ.replace("流超时", "代理抖动流超时", 1)
                else:
                    hm_match = re.match(r"^(\[\d{2}:\d{2}:\d{2}\])\s*", summ)
                    hm_prefix = f"{hm_match.group(1)} " if hm_match else ""
                    dur_short = self._format_timeout_dur_short(ev.duration_sec)
                    dur_part = f" ({dur_short})" if dur_short else ""
                    new_summary = f"{hm_prefix}代理抖动流超时{dur_part}"
                out.append(replace(ev, summary=new_summary, is_proxy_outage_timeout=True, timeout_kind="proxy_outage"))
            else:
                out.append(ev)
        return out

    @staticmethod
    def _compute_recent_model_stats(
        recent_active: List[ConversationSummary],
        cutoff_ts: float,
        last_t2_error_ts: float = 0.0,
        use_full_scoped: bool = False,
        enum_map: Optional[Dict[str, str]] = None,
        slow_tps_th: float = 40.0,
        slow_ttft_th: float = 45.0,
    ) -> List[ModelPerfStats]:
        """Aggregate per-model TTFT, TPS, cache hits, and post-503 recovery evidence."""
        buckets: Dict[str, Dict[str, Any]] = {}
        full_speed_tps_floor = max(80.0, float(slow_tps_th) * 2.0)
        for c in recent_active:
            if use_full_scoped and c._scoped_steps_all:
                steps = c._scoped_steps_all
                gens = c._scoped_gens_all if len(c._scoped_gens_all) == len(steps) else []
                ttfts = [g.ttft_sec if g is not None else None for g in gens] if gens else c.recent_ttfts
                tpss = [
                    resolve_gen_clean_tps(g, st_x.model or (c.model_raw or c.model), enum_map=enum_map)
                    if g is not None
                    else None
                    for g, st_x in zip(gens, steps)
                ] if gens else c.recent_tps_list
                strms = [g.streaming_sec if g is not None else None for g in gens] if gens else []
                g_outs = [int(getattr(g, "output_tokens", 0) or 0) if g is not None else 0 for g in gens] if gens else []
            else:
                steps = c.recent_steps[-10:]
                gens_r = c._scoped_gens_all[-len(steps):] if c._scoped_gens_all else []
                ttfts = c.recent_ttfts[-len(steps):] if c.recent_ttfts else []
                tpss = c.recent_tps_list[-len(steps):] if c.recent_tps_list else []
                strms = [g.streaming_sec if g is not None else None for g in gens_r] if len(gens_r) == len(steps) else []
                g_outs = (
                    [int(getattr(g, "output_tokens", 0) or 0) if g is not None else 0 for g in gens_r]
                    if len(gens_r) == len(steps)
                    else []
                )
            t_off = len(steps) - len(ttfts)
            p_off = len(steps) - len(tpss)
            s_off = len(steps) - len(strms)
            o_off = len(steps) - len(g_outs)
            max_ctx_cap = int(c.max_context_tokens or 0) or 512_000
            for idx, st in enumerate(steps):
                if st.timestamp < cutoff_ts:
                    continue
                mname = format_model_name(st.model, enum_map=enum_map)
                b = buckets.setdefault(
                    mname,
                    {
                        "steps": 0,
                        "hits": 0,
                        "abn": 0,
                        "ttfts": [],
                        "tps_samples": [],
                        "latest_ts": 0.0,
                        "latest_ttft": None,
                        "post_steps": 0,
                        "post_ttfts": [],
                        "post_latest_ts": 0.0,
                        "post_latest_ttft": None,
                        "main_post_steps": 0,
                        "main_post_pairs": [],       # (timestamp, raw_ttft_sec)
                        "main_adj_post_pairs": [],   # (timestamp, calibrated_ttft_sec)
                        "main_media_exempt": 0,
                        "main_large_ctx_cal": False,
                        "model_key": normalize_model_compare_key(st.model, enum_map=enum_map) if st.model else "",
                        "tps_ts_samples": [],       # (timestamp, tps, streaming_sec, output_tokens)
                        "main_fast_post": 0,
                    },
                )
                b["steps"] += 1
                if st.classification == "hit":
                    b["hits"] += 1
                elif st.classification == "abnormal_miss":
                    b["abn"] += 1
                ti = idx - t_off
                pi = idx - p_off
                si = idx - s_off
                oi = idx - o_off
                t_val = ttfts[ti] if 0 <= ti < len(ttfts) else None
                p_val = tpss[pi] if 0 <= pi < len(tpss) else None
                s_val = strms[si] if 0 <= si < len(strms) else None
                g_out_val = g_outs[oi] if 0 <= oi < len(g_outs) else 0
                if t_val is not None:
                    b["ttfts"].append(float(t_val))
                if p_val is not None:
                    eff_out = g_out_val if g_out_val > 0 else int(st.output_tokens or 0)
                    b["tps_samples"].append((p_val, s_val, eff_out))
                    b["tps_ts_samples"].append((st.timestamp, p_val, s_val, eff_out))
                if not b["model_key"] and st.model:
                    b["model_key"] = normalize_model_compare_key(st.model, enum_map=enum_map)
                if st.timestamp >= b["latest_ts"]:
                    b["latest_ts"] = st.timestamp
                    if t_val is not None:
                        b["latest_ttft"] = float(t_val)
                if last_t2_error_ts > 0.0 and st.timestamp > last_t2_error_ts + 1.0:
                    b["post_steps"] += 1
                    if t_val is not None:
                        b["post_ttfts"].append(float(t_val))
                        if st.timestamp >= b["post_latest_ts"]:
                            b["post_latest_ts"] = st.timestamp
                            b["post_latest_ttft"] = float(t_val)
                    if not c.is_subagent:
                        b["main_post_steps"] += 1
                        if t_val is not None:
                            raw_t = float(t_val)
                            m_th = resolve_model_speed_thresholds(
                                st.model or mname,
                                float(slow_tps_th),
                                float(slow_ttft_th),
                                enum_map=enum_map,
                            )
                            # True low-TPS throttling is NEVER exempted by large-context or media allowance!
                            is_low_tps = bool(
                                st.output_tokens >= 500
                                and (s_val is None or s_val >= 1.5)
                                and p_val is not None
                                and float(p_val) < m_th.slow_tps
                            )
                            ctx_allow = 0.0 if is_low_tps else compute_large_ctx_ttft_allowance(st.total_tokens, max_ctx_cap)
                            if raw_t < 15.0 and (not is_low_tps) and float(st.hit_rate) >= 80.0:
                                b["main_fast_post"] += 1
                            # Module 2: Strict heavy-media sustained full-speed upload exemption
                            is_heavy_media = bool(
                                st.active_media_count >= 3 or st.active_media_bytes >= 1 * 1024 * 1024
                            )
                            is_sustained_full_speed = bool(
                                st.output_tokens >= 500
                                and s_val is not None
                                and float(s_val) >= 1.5
                                and p_val is not None
                                and float(p_val) >= m_th.full_speed_tps
                            )
                            media_mb = max(0.0, float(st.active_media_bytes)) / (1024.0 * 1024.0)
                            media_cap = min(
                                300.0,
                                m_th.slow_ttft + float(st.active_media_count) * 5.0 + media_mb * 15.0 + ctx_allow,
                            )
                            if (
                                is_heavy_media
                                and is_sustained_full_speed
                                and raw_t >= m_th.slow_ttft
                                and raw_t < media_cap
                            ):
                                b["main_media_exempt"] += 1
                            else:
                                adj_t = max(0.0, raw_t - ctx_allow)
                                if ctx_allow >= 5.0:
                                    b["main_large_ctx_cal"] = True
                                b["main_post_pairs"].append((st.timestamp, raw_t))
                                b["main_adj_post_pairs"].append((st.timestamp, adj_t))

        out: List[ModelPerfStats] = []
        for mname, b in buckets.items():
            tl = b["ttfts"]
            recent_tps_30 = [(p, s, o) for _ts, p, s, o in sorted(b["tps_ts_samples"], key=lambda x: x[0])[-30:]]
            tps_avg_val: Optional[float] = compute_scope_avg_tps(recent_tps_30, 0.0).value
            if tps_avg_val is None:
                tps_avg_val = compute_weighted_avg_tps(b["tps_samples"])
            ptl = b["post_ttfts"]
            ptl_median: Optional[float] = None
            if ptl:
                sp = sorted(ptl)
                mid = len(sp) // 2
                ptl_median = sp[mid] if (len(sp) % 2 == 1) else ((sp[mid - 1] + sp[mid]) / 2.0)

            mpairs = sorted(b["main_post_pairs"], key=lambda x: x[0])
            mvals = [v for _, v in mpairs]
            m_median: Optional[float] = None
            if mvals:
                sm = sorted(mvals)
                mm = len(sm) // 2
                m_median = sm[mm] if (len(sm) % 2 == 1) else ((sm[mm - 1] + sm[mm]) / 2.0)
            m_latest = mvals[-1] if mvals else None
            m_rec2_max = max(mvals[-2:]) if len(mvals) >= 2 else m_latest

            apairs = sorted(b["main_adj_post_pairs"], key=lambda x: x[0])
            avals = [v for _, v in apairs]
            a_median: Optional[float] = None
            if avals:
                sa = sorted(avals)
                ma = len(sa) // 2
                a_median = sa[ma] if (len(sa) % 2 == 1) else ((sa[ma - 1] + sa[ma]) / 2.0)
            a_latest = avals[-1] if avals else None
            a_rec2_max = max(avals[-2:]) if len(avals) >= 2 else a_latest

            out.append(
                ModelPerfStats(
                    model=mname,
                    step_count=int(b["steps"]),
                    hit_count=int(b["hits"]),
                    abnormal_miss_count=int(b["abn"]),
                    ttft_avg_sec=(sum(tl) / len(tl)) if tl else None,
                    ttft_max_sec=max(tl) if tl else None,
                    latest_ttft_sec=b["latest_ttft"],
                    tps_avg=tps_avg_val,
                    latest_timestamp=float(b["latest_ts"]),
                    steps_after_last_t2=int(b["post_steps"]),
                    ttft_after_last_t2_avg=(sum(ptl) / len(ptl)) if ptl else None,
                    ttft_after_last_t2_latest=b["post_latest_ttft"],
                    ttft_after_last_t2_median=ptl_median,
                    main_steps_after_last_t2=int(b["main_post_steps"]),
                    main_ttft_after_last_t2_median=m_median,
                    main_ttft_after_last_t2_latest=m_latest,
                    main_ttft_after_last_t2_recent2_max=m_rec2_max,
                    main_adj_ttft_after_last_t2_median=a_median,
                    main_adj_ttft_after_last_t2_latest=a_latest,
                    main_adj_ttft_after_last_t2_recent2_max=a_rec2_max,
                    main_media_exempt_post_steps=int(b["main_media_exempt"]),
                    main_unexempt_ttft_steps_after_last_t2=len(mvals),
                    main_large_ctx_calibrated=bool(b["main_large_ctx_cal"]),
                    model_key=str(b["model_key"] or ""),
                    main_fast_healthy_post_steps=int(b["main_fast_post"]),
                )
            )
        out.sort(key=lambda m: m.latest_timestamp, reverse=True)
        return out

    def _classify_speed_ex(
        self,
        output_tokens: int,
        tps: Optional[float],
        ttft_sec: Optional[float],
        context_tokens: int,
        streaming_sec: Optional[float] = None,
        active_media_count: int = 0,
        active_media_bytes: int = 0,
        model: str = "",
        max_context_tokens: int = 512000,
    ) -> Tuple[str, bool]:
        """Classify step speed into ('ok'|'slow'|'unknown', media_ttft_exempted).

        Uses per-model thresholds, continuous large-context allowance (no >=220K blind cliff),
        verified sustained full-speed exemption (>=500 out & >=1.5s streaming), and multimodal upload grace.
        """
        if tps is None and ttft_sec is None:
            return "unknown", False
        th = resolve_model_speed_thresholds(
            model,
            float(self.config["slow_tps_threshold"]),
            float(self.config["slow_ttft_threshold_sec"]),
            enum_map=self._model_enum_map,
        )
        if (
            output_tokens >= 500
            and (streaming_sec is None or streaming_sec >= 1.5)
            and tps is not None
            and tps < th.slow_tps
        ):
            return "slow", False
        if ttft_sec is not None:
            ctx_allow = compute_large_ctx_ttft_allowance(context_tokens, max_context_tokens)
            media_mb = max(0.0, float(active_media_bytes)) / (1024.0 * 1024.0)
            media_grace = min(120.0, max(0, int(active_media_count)) * 3.0 + media_mb * 10.0)
            eff_ttft_th = th.slow_ttft + ctx_allow + media_grace
            if ttft_sec >= th.slow_ttft:
                is_verified_full_speed = bool(
                    output_tokens >= 500
                    and streaming_sec is not None
                    and streaming_sec >= 1.5
                    and tps is not None
                    and tps >= th.full_speed_tps
                )
                if is_verified_full_speed and ttft_sec < min(120.0 + ctx_allow, 150.0):
                    return "ok", bool(media_grace > 0.0 and ttft_sec >= (th.slow_ttft + ctx_allow))
                if ttft_sec < eff_ttft_th:
                    return "ok", bool(media_grace > 0.0 and ttft_sec >= (th.slow_ttft + ctx_allow))
                return "slow", False
        return "ok", False

    def _classify_speed(
        self,
        output_tokens: int,
        tps: Optional[float],
        ttft_sec: Optional[float],
        context_tokens: int,
        streaming_sec: Optional[float] = None,
        active_media_count: int = 0,
        active_media_bytes: int = 0,
        model: str = "",
        max_context_tokens: int = 512000,
    ) -> str:
        status, _ = self._classify_speed_ex(
            output_tokens=output_tokens,
            tps=tps,
            ttft_sec=ttft_sec,
            context_tokens=context_tokens,
            streaming_sec=streaming_sec,
            active_media_count=active_media_count,
            active_media_bytes=active_media_bytes,
            model=model,
            max_context_tokens=max_context_tokens,
        )
        return status

    def _evaluate_health(
        self,
        active_model: str,
        recent_log: Dict[str, int],
        today_log: Dict[str, int],
        max_consec_miss: int,
        any_single_miss: bool,
        any_slow: bool,
        today_steps: int,
        primary: Optional[ConversationSummary],
        is_online: bool = True,
        has_live_transcript: bool = True,
        severe_frequent_miss_conv: Optional[ConversationSummary] = None,
        unstable_recovery_conv: Optional[ConversationSummary] = None,
        model_stats: Optional[List[ModelPerfStats]] = None,
        last_t2_error_ts: float = 0.0,
        now_ts: float = 0.0,
        switched_acct_label: str = "",
        custom_empty_acct: str = "",
        is_historical: bool = False,
        historical_tag: str = "",
        history_range_label: str = "近 30 分钟",
        prior_hist_warning: str = "",
        latest_timeout_summary: str = "",
        heavy_media_timeout_count: int = 0,
        latest_heavy_timeout_summary: str = "",
        proxy_outage_timeout_count: int = 0,
        proxy_outage_timeout_active_count: Optional[int] = None,
        latest_proxy_timeout_summary: str = "",
        proxy_outage_active: bool = False,
        proxy_outage_note: str = "",
        daily_steps_warn_override: Optional[int] = None,
        daily_steps_alert_override: Optional[int] = None,
        rolling_24h_steps: Optional[int] = None,
        hub_pid_alive: bool = False,
        cache_culprit_summary: str = "",
        downgraded_stale_t1: bool = False,
        t2_affected_model: str = "",
        recent_verify_403: int = 0,
        post_verify_403_main_steps: int = 0,
        non_server_timeout_count: int = 0,
    ) -> Tuple[str, str, str, str, str]:
        win = self.config["log_sliding_window_min"]
        scope_win_txt = history_range_label if is_historical and history_range_label != "近 30 分钟" else f"近 {win} 分钟"
        hist_prefix = f"[{historical_tag}] " if (is_historical and historical_tag) else ""
        hist_head_tag = " (历史)" if is_historical else ""
        eff_steps_warn = int(daily_steps_warn_override) if daily_steps_warn_override is not None else int(self.config["daily_steps_warn"])
        eff_steps_alert = int(daily_steps_alert_override) if daily_steps_alert_override is not None else int(self.config["daily_steps_alert"])

        # When Antigravity desktop client is not running (no live hub) and no very recent (<2m) active steps,
        # stay quietly in standby instead of alerting on stale pre-shutdown log disconnects.
        if not is_online and not has_live_transcript:
            if hub_pid_alive:
                return (
                    "green",
                    "WAIT",
                    "已运行 · 等待账号响应",
                    "检测到 Antigravity 服务运行中，正在等待账号状态响应",
                    "",
                )
            return ("green", "IDLE", "离线待机 · Antigravity 未运行", "客户端未启动，已暂停实时异常告警", "")

        # Only evaluate live language_server.log T2/T3 alerts while online or inspecting history.
        eff_403 = recent_log["403"] if is_online else 0
        eff_timeout = recent_log["timeout"] if is_online else 0
        eff_heavy_timeout = min(eff_timeout, max(0, int(heavy_media_timeout_count))) if is_online else 0
        eff_proxy_timeout = (
            min(max(0, eff_timeout - eff_heavy_timeout), max(0, int(proxy_outage_timeout_count)))
            if is_online
            else 0
        )
        if proxy_outage_timeout_active_count is None:
            eff_proxy_timeout_active = 0 if is_historical else eff_proxy_timeout
        else:
            eff_proxy_timeout_active = (
                0 if is_historical else min(eff_proxy_timeout, max(0, int(proxy_outage_timeout_active_count)))
            )
        eff_non_server_timeout = (
            min(max(0, eff_timeout - eff_heavy_timeout - eff_proxy_timeout), max(0, int(non_server_timeout_count)))
            if is_online
            else 0
        )
        server_timeout_count = max(0, eff_timeout - eff_heavy_timeout - eff_proxy_timeout - eff_non_server_timeout)
        eff_503 = recent_log["503"] if is_online else 0

        eff_verify_403 = min(eff_403, max(0, int(recent_verify_403))) if is_online else 0
        eff_hard_403 = max(0, eff_403 - eff_verify_403)
        verify_403_recovering_warn = ""

        if eff_hard_403 > 0:
            return (
                "red",
                "T3",
                f"T3 封禁告警{hist_head_tag} · {active_model}",
                f"{hist_prefix}检测到 403 TOS/权限拒绝，请立即停止使用该账号",
                "",
            )
        if eff_verify_403 > 0:
            if eff_verify_403 == 1 and int(post_verify_403_main_steps) >= 3:
                verify_403_recovering_warn = (
                    f"偶发 1 次 403 账号核验 (Verify your account)，"
                    f"事后主对话已正常连跑 {int(post_verify_403_main_steps)} 步（疑似边缘风控抖动，请留意账号安全）"
                )
            else:
                return (
                    "red",
                    "T3",
                    f"T3 账号核验{hist_head_tag} · {active_model}",
                    f"{hist_prefix}检测到 {eff_verify_403} 次 403 账号核验挑战 (Verify your account)，请检查客户端验证提示或暂停并发",
                    "",
                )

        # Dynamic T2 evaluation:
        # - Heavy-media upload timeouts are excluded from server_timeout_count so large image uploads never false-alarm red T2.
        # - Single isolated server timeout (or single 503) warns in orange (WARN) instead of hard-alarming T2.
        # - (eff_503 + server_timeout_count) >= 2 enters T2 evaluation using calibrated MAIN-conversation post-error TTFT:
        #   1. Subagents & lightweight immune models (Hydrogen/Flash) NEVER whitewash flagship (Neon/Carbon) T2!
        #   2. True low-TPS steps NEVER receive large-context or media allowance.
        #   3. Heavy-media sustained full-speed steps are exempted from degrading recovery (can soften T2 -> WARN, never directly green T0).
        #   4. Full green T0 recovery requires >= 2 unexempted measured TTFT steps on the active model.
        t2_active = False
        t2_recovering_warn = ""
        t2_recovered_info = ""
        t2_primary_post_steps = -1
        if (server_timeout_count + eff_503) >= 2:
            stats_list = model_stats or []
            cfg_tps = float(self.config["slow_tps_threshold"])
            cfg_ttft = float(self.config["slow_ttft_threshold_sec"])
            target_t2_model = (t2_affected_model or "").strip() or active_model
            target_t2_key = normalize_model_compare_key(target_t2_model, enum_map=self._model_enum_map)
            affected_is_light = _is_light_immune_model(target_t2_model)

            def _eff_rep_ttft(ms: ModelPerfStats) -> Optional[float]:
                """Always display the true unadjusted raw median TTFT (never fabricate calibrated numbers)."""
                if ms.main_steps_after_last_t2 > 0:
                    return ms.main_ttft_after_last_t2_median
                return ms.ttft_after_last_t2_median if ms.ttft_after_last_t2_median is not None else ms.ttft_after_last_t2_avg

            def _eval_rep_ttft(ms: ModelPerfStats) -> Optional[float]:
                if ms.main_adj_ttft_after_last_t2_median is not None:
                    return ms.main_adj_ttft_after_last_t2_median
                return ms.main_ttft_after_last_t2_median

            def _eval_latest_ttft(ms: ModelPerfStats) -> Optional[float]:
                if ms.main_adj_ttft_after_last_t2_latest is not None:
                    return ms.main_adj_ttft_after_last_t2_latest
                return ms.main_ttft_after_last_t2_latest

            def _eval_rec2_ttft(ms: ModelPerfStats) -> Optional[float]:
                if ms.main_adj_ttft_after_last_t2_recent2_max is not None:
                    return ms.main_adj_ttft_after_last_t2_recent2_max
                return ms.main_ttft_after_last_t2_recent2_max

            def _unexempt_ttft_steps(ms: ModelPerfStats) -> int:
                if ms.main_unexempt_ttft_steps_after_last_t2 > 0:
                    return ms.main_unexempt_ttft_steps_after_last_t2
                # Backward-compatible fallback for manually constructed ModelPerfStats in legacy callers/tests
                if ms.main_media_exempt_post_steps == 0 and ms.main_ttft_after_last_t2_median is not None:
                    return ms.main_steps_after_last_t2
                return 0

            def _is_degraded(ms: ModelPerfStats) -> bool:
                steps_n = ms.main_steps_after_last_t2
                if steps_n <= 0:
                    return False
                m_th = resolve_model_speed_thresholds(ms.model, cfg_tps, cfg_ttft)
                rep = _eval_rep_ttft(ms)
                lat = _eval_latest_ttft(ms)
                rec2 = _eval_rec2_ttft(ms)
                if rep is not None and rep >= m_th.t2_deg_median:
                    return True
                if _unexempt_ttft_steps(ms) >= 4 and rep is not None and rep < m_th.t2_healthy_median:
                    if lat is not None and lat >= m_th.t2_extreme_spike:
                        return True
                    return False
                return bool(
                    lat is not None
                    and lat >= m_th.t2_latest_spike
                    and (rec2 is None or rec2 >= m_th.t2_latest_spike)
                )

            def _is_healthy_main_recovery(ms: ModelPerfStats, allow_no_ttft: bool = False) -> bool:
                steps_n = ms.main_steps_after_last_t2
                if steps_n < 2:
                    return False
                m_th = resolve_model_speed_thresholds(ms.model, cfg_tps, cfg_ttft)
                rep = _eval_rep_ttft(ms)
                lat = _eval_latest_ttft(ms)
                if rep is None and not allow_no_ttft:
                    return False
                if rep is not None and rep >= m_th.t2_deg_median:
                    return False
                if _unexempt_ttft_steps(ms) >= 4 and rep is not None and rep < m_th.t2_healthy_median:
                    if lat is not None and lat >= m_th.t2_extreme_spike:
                        return False
                    return True
                if lat is not None and lat >= m_th.t2_latest_spike:
                    return False
                return True

            def _is_same_target_model(ms: ModelPerfStats) -> bool:
                if ms.model == target_t2_model and ms.model != "未知模型":
                    return True
                ms_key = str(getattr(ms, "model_key", "") or "")
                t_bare = target_t2_key[7:] if target_t2_key.startswith("gemini-") else target_t2_key
                if target_t2_key and ms_key:
                    if ms_key == target_t2_key:
                        return True
                    m_bare = ms_key[7:] if ms_key.startswith("gemini-") else ms_key
                    if m_bare and m_bare == t_bare:
                        return True
                if target_t2_key:
                    mk = normalize_model_compare_key(ms.model, enum_map=self._model_enum_map)
                    if mk == target_t2_key:
                        return True
                    m_bare = mk[7:] if mk.startswith("gemini-") else mk
                    return bool(m_bare and m_bare == t_bare)
                return False

            primary_ms = next((m for m in stats_list if _is_same_target_model(m)), None)
            primary_degraded = primary_ms is not None and _is_degraded(primary_ms)
            elapsed_since_err = (now_ts - last_t2_error_ts) if (now_ts > 0 and last_t2_error_ts > 0) else 0.0
            err_parts = []
            if eff_503 > 0:
                err_parts.append(f"{eff_503} 次 503")
            if server_timeout_count > 0:
                err_parts.append(f"{server_timeout_count} 次流超时")
            err_desc = " / ".join(err_parts) if err_parts else "限流事件"
            if primary_ms is not None:
                t2_primary_post_steps = int(primary_ms.main_steps_after_last_t2)
            # Check standard sustained recovery FIRST so 6+ healthy steps / >=600s always clears to green T0
            # (matches Rust diagnostics.rs order; pure-timeout fast recovery is an accelerated fallback).
            pure_timeout_only = eff_503 == 0 and server_timeout_count > 0
            fast_post_n = int(getattr(primary_ms, "main_fast_healthy_post_steps", 0) or 0) if primary_ms is not None else 0
            if primary_ms is not None and _is_healthy_main_recovery(primary_ms, allow_no_ttft=False):
                rep = _eff_rep_ttft(primary_ms)
                cal_tag = "(大上下文校准)" if primary_ms.main_large_ctx_calibrated else ""
                ttft_desc = f"，TTFT 中位 {rep:.1f}s{cal_tag}" if rep is not None else ""
                p_steps = primary_ms.main_steps_after_last_t2
                unexempt_n = _unexempt_ttft_steps(primary_ms)
                if p_steps >= 6 and elapsed_since_err >= 600.0 and unexempt_n >= 2:
                    t2_recovered_info = f"前序 {err_desc} 已平复（{primary_ms.model} 事后连跑 {p_steps} 步正常{ttft_desc}）"
                elif pure_timeout_only and fast_post_n >= 3 and elapsed_since_err >= 180.0:
                    t2_recovered_info = (
                        f"前序 {err_desc} 已平复（{primary_ms.model} 事后 {fast_post_n} 步快速正常响应）"
                    )
                else:
                    t2_recovering_warn = f"前序 {err_desc}，{primary_ms.model} 事后已连跑 {p_steps} 步正常{ttft_desc}"
            elif pure_timeout_only and primary_ms is not None and (not primary_degraded) and fast_post_n >= 1:
                if fast_post_n >= 3 and elapsed_since_err >= 180.0:
                    t2_recovered_info = (
                        f"前序 {err_desc} 已平复（{primary_ms.model} 事后 {fast_post_n} 步快速正常响应）"
                    )
                elif fast_post_n == 1:
                    lat_t = primary_ms.main_ttft_after_last_t2_latest
                    lat_txt = f"（最新 1 步 TTFT {lat_t:.1f}s，待再跑 1 步确认恢复）" if lat_t is not None else "（待再跑 1 步确认恢复）"
                    t2_recovering_warn = f"前序 {err_desc}，{primary_ms.model} 事后已快速响应{lat_txt}"
                else:
                    t2_recovering_warn = f"前序 {err_desc}，{primary_ms.model} 事后已连续 {fast_post_n} 步快速正常响应"
            elif primary_ms is not None and _is_healthy_main_recovery(primary_ms, allow_no_ttft=True):
                # Main steps succeeded via heavy-media full-speed steps or without SQLite TTFT yet -> WARN only, never green T0
                p_steps = primary_ms.main_steps_after_last_t2
                if primary_ms.main_media_exempt_post_steps >= 2:
                    t2_recovering_warn = f"前序 {err_desc}，{primary_ms.model} 事后已连跑 {p_steps} 步多图满速正常（待常规步验真）"
                else:
                    t2_recovering_warn = f"前序 {err_desc}，{primary_ms.model} 事后已连跑 {p_steps} 步（待 TTFT 采样验真）"
            elif not primary_degraded:
                # Only allow a non-lightweight main-conversation peer model to soften T2 -> WARN (never to green T0!)
                peer_candidates = [
                    m for m in stats_list
                    if (not _is_same_target_model(m))
                    and (affected_is_light or not _is_light_immune_model(m.model))
                    and _is_healthy_main_recovery(m, allow_no_ttft=False)
                ]
                if peer_candidates:
                    best_peer = max(peer_candidates, key=lambda m: (m.main_steps_after_last_t2, m.latest_timestamp))
                    rep = _eff_rep_ttft(best_peer)
                    cal_tag = "(大上下文校准)" if best_peer.main_large_ctx_calibrated else ""
                    ttft_desc = f"，TTFT 中位 {rep:.1f}s{cal_tag}" if rep is not None else ""
                    t2_recovering_warn = (
                        f"前序 {err_desc}，另一主模型 {best_peer.model} 已连跑 {best_peer.main_steps_after_last_t2} 步可用{ttft_desc}"
                    )
                else:
                    t2_active = True
            else:
                t2_active = True

        if t2_active:
            extra = ""
            if primary is not None and primary.ttft_sec is not None:
                if 0 <= t2_primary_post_steps < 2:
                    extra = f"（最新 1 步 TTFT {primary.ttft_sec:.1f}s，待再跑 1 步确认恢复）"
                else:
                    extra = f"（TTFT {primary.ttft_sec:.1f}s）"
            tail_txt = "事后样本不足" if (0 <= t2_primary_post_steps < 2) else "事后未恢复稳定响应"
            return (
                "red",
                "T2",
                f"T2 限流黑洞{hist_head_tag} · {active_model}",
                f"{hist_prefix}{scope_win_txt}触发 {eff_503} 次 503 / {server_timeout_count} 次流超时，{tail_txt}{extra}",
                "",
            )
        if max_consec_miss >= T1_CONSEC_MISS_THRESHOLD:
            culprit_s = cache_culprit_summary or ""
            if is_historical and culprit_s:
                sub_t1 = f"{hist_prefix}会话 {culprit_s} 曾连续 {max_consec_miss} 步异常掉缓存，建议检查账号或切回主力号"
            else:
                sub_t1 = f"{hist_prefix}活跃会话已连续 {max_consec_miss} 步异常掉缓存，建议检查账号或切回主力号"
            return (
                "red",
                "T1",
                f"T1 连续掉缓存{hist_head_tag} · {active_model}",
                sub_t1,
                t2_recovering_warn or t2_recovered_info,
            )
        if severe_frequent_miss_conv is not None:
            pct = int(round((severe_frequent_miss_conv.recent10_hit_ratio or 0.0) * 100))
            culprit_s = cache_culprit_summary or self._format_cache_culprit_summary(severe_frequent_miss_conv)
            if is_historical:
                sub_freq = (
                    f"{hist_prefix}{scope_win_txt}内 {culprit_s} 异常掉缓存 "
                    f"{severe_frequent_miss_conv.abnormal_in_recent10}/{severe_frequent_miss_conv.cacheable_in_recent10} 步"
                    f"（有效命中仅 {pct}%），尚未完全恢复健康"
                )
            else:
                sub_freq = (
                    f"{hist_prefix}近 10 步异常掉缓存 "
                    f"{severe_frequent_miss_conv.abnormal_in_recent10}/{severe_frequent_miss_conv.cacheable_in_recent10} 步"
                    f"（有效命中仅 {pct}%），单步命中未恢复健康"
                )
            return (
                "red",
                "T1",
                f"T1 频繁掉缓存{hist_head_tag} · {active_model}",
                sub_freq,
                t2_recovering_warn or t2_recovered_info,
            )
        # Step thresholds are independent volume reminders and MUST NOT override
        # the real health grade (T0/WARN/T1/T2/T3) derived from actual cache, TTFT & logs.
        eff_step_count = int(rolling_24h_steps) if rolling_24h_steps is not None else int(today_steps)
        step_window_lbl = "近24h步数" if rolling_24h_steps is not None else "今日步数"
        step_note = ""
        if eff_step_count >= eff_steps_alert:
            step_note = f" · 提醒：{step_window_lbl} {eff_step_count}/{eff_steps_alert} 已超保护红线"
        elif eff_step_count >= eff_steps_warn:
            step_note = f" · 提醒：{step_window_lbl} {eff_step_count}/{eff_steps_alert} 接近保护线"

        if (
            prior_hist_warning
            or verify_403_recovering_warn
            or t2_recovering_warn
            or max_consec_miss >= 2
            or any_single_miss
            or unstable_recovery_conv is not None
            or eff_503 == 1
            or server_timeout_count == 1
            or eff_heavy_timeout >= 1
            or eff_proxy_timeout_active >= 1
            or (proxy_outage_active and bool(proxy_outage_note))
            or any_slow
        ):
            reasons = []
            if prior_hist_warning:
                reasons.append(prior_hist_warning)
            if verify_403_recovering_warn:
                reasons.append(verify_403_recovering_warn)
            if t2_recovering_warn:
                reasons.append(t2_recovering_warn)
            if proxy_outage_active and proxy_outage_note and eff_proxy_timeout_active >= 1:
                reasons.append(f"{proxy_outage_note}，伴发 {eff_proxy_timeout_active} 次流超时，建议检查代理节点")
            elif proxy_outage_active and proxy_outage_note:
                reasons.append(proxy_outage_note)
            elif eff_proxy_timeout_active >= 1:
                if latest_proxy_timeout_summary:
                    short_p = re.sub(r"^\[\d{2}:\d{2}:\d{2}\]\s*", "", latest_proxy_timeout_summary)
                    cnt_p = f" ({eff_proxy_timeout_active}次)" if eff_proxy_timeout_active > 1 else ""
                    reasons.append(f"{short_p}{cnt_p}，非服务端限流，建议检查代理节点")
                else:
                    reasons.append(f"代理抖动流超时 ({eff_proxy_timeout_active}次)，非服务端限流，建议检查代理节点")
            if eff_heavy_timeout >= 1:
                if latest_heavy_timeout_summary:
                    short_h = re.sub(r"^\[\d{2}:\d{2}:\d{2}\]\s*", "", latest_heavy_timeout_summary)
                    cnt_s = f" ({eff_heavy_timeout}次)" if eff_heavy_timeout > 1 else ""
                    reasons.append(f"{short_h}{cnt_s}，建议压图或/compact")
                else:
                    reasons.append(f"多图大包上传超时 ({eff_heavy_timeout}次)，建议压图或/compact")
            if max_consec_miss >= 2:
                if is_historical and cache_culprit_summary:
                    reasons.append(f"{cache_culprit_summary} 曾连续 {max_consec_miss} 步掉缓存(观察中)")
                else:
                    reasons.append(f"连续 {max_consec_miss} 步掉缓存(观察中)")
                if any_single_miss:
                    reasons.append("另含单步异常掉缓存")
            elif any_single_miss:
                if is_historical and cache_culprit_summary:
                    reasons.append(f"{cache_culprit_summary} 曾单步异常掉缓存")
                else:
                    reasons.append("单步异常掉缓存")
            elif unstable_recovery_conv is not None:
                if is_historical:
                    u_culprit = cache_culprit_summary or self._format_cache_culprit_summary(unstable_recovery_conv)
                    if downgraded_stale_t1:
                        reasons.append(
                            f"{u_culprit} 曾异常掉缓存 "
                            f"{unstable_recovery_conv.abnormal_in_recent10}/{unstable_recovery_conv.cacheable_in_recent10} 步（后续已恢复健康）"
                        )
                    else:
                        reasons.append(
                            f"{u_culprit} 曾异常掉缓存 {unstable_recovery_conv.abnormal_in_recent10} 次（观察恢复中）"
                        )
                else:
                    reasons.append(f"近10步 {unstable_recovery_conv.abnormal_in_recent10} 次掉缓存(观察恢复中)")
            if any_slow:
                reasons.append("疑似暗限速")
            if eff_503 == 1 and not t2_recovering_warn:
                reasons.append("偶发 1 次 503")
            if server_timeout_count == 1 and not t2_recovering_warn:
                reasons.append(f"偶发流超时: {latest_timeout_summary}" if latest_timeout_summary else "偶发 1 次流超时")
            return ("orange", "WARN", f"留意预警{hist_head_tag} · {active_model}", f"{hist_prefix}" + " / ".join(reasons) + step_note, t2_recovering_warn)

        if primary is None:
            if custom_empty_acct:
                return (
                    "cyan",
                    "WAIT",
                    f"历史视角 · {custom_empty_acct} 暂无记录",
                    f"{hist_prefix}{scope_win_txt}该账号无可用对话或日志记录{step_note}",
                    "",
                )
            if switched_acct_label:
                return (
                    "cyan",
                    "WAIT",
                    f"待采样 · 已切入 {switched_acct_label}",
                    f"{hist_prefix}该账号暂无历史与实时采样，前序账号异常已隔离，发出首步后自动定级{step_note}",
                    "",
                )
            return ("cyan", "WAIT", f"待采样{hist_head_tag} · 暂无会话记录", f"{hist_prefix}{scope_win_txt}暂无可用采样记录{step_note}", "")

        if t2_recovered_info:
            return ("green", "T0", f"T0 健康{hist_head_tag} · {active_model}", f"{hist_prefix}{t2_recovered_info}{step_note}", t2_recovered_info)

        hist_503 = today_log["503"]
        if (not is_historical) and proxy_outage_note and (not proxy_outage_active):
            sub = f"{hist_prefix}{proxy_outage_note}{step_note}"
        elif hist_503 > 0 and eff_503 == 0:
            sub = f"{hist_prefix}{scope_win_txt}无新异常（该号今日历史 {hist_503} 条 503 已衰减）{step_note}"
        else:
            sub = f"{hist_prefix}{scope_win_txt}缓存与底层日志均健康{step_note}"
        return ("green", "T0", f"T0 健康{hist_head_tag} · {active_model}", sub, "")

    def _collect_new_alerts(
        self,
        grade: str,
        notable_events: List[LogEvent],
        recent_active: List[ConversationSummary],
        max_consec_miss: int,
        today_steps: int,
        steps_scope_label: str = "全机",
        is_online: bool = True,
        severe_frequent_miss_conv: Optional[ConversationSummary] = None,
        slot_inventory: Optional[SlotInventorySnapshot] = None,
        slots_only: bool = False,
        daily_steps_alert_override: Optional[int] = None,
        rolling_24h_steps: Optional[int] = None,
        now_ts: Optional[float] = None,
    ) -> List[Tuple[str, str, str]]:
        eff_steps_alert = int(daily_steps_alert_override) if daily_steps_alert_override is not None else int(self.config["daily_steps_alert"])
        eff_steps = int(rolling_24h_steps) if rolling_24h_steps is not None else int(today_steps)
        eff_now = float(now_ts) if now_ts is not None else time.time()
        candidates: List[Tuple[str, str, str]] = []
        if slot_inventory is not None and slot_inventory.summary_db_ok and slot_inventory.cap > 0:
            if slot_inventory.main_at_risk:
                candidates.append(
                    (
                        f"slot:main_risk:{slot_inventory.total_db // 5}:{slot_inventory.main_count}",
                        f"Antigravity {slot_inventory.cap} 槽位告急（主对话风险）",
                        slot_inventory.risk_headline
                        or f"本地会话已达 {slot_inventory.total_db}/{slot_inventory.cap}，已撞 30 分钟保护下限，请先备份主对话再重启！",
                    )
                )
            elif slot_inventory.status == "danger":
                candidates.append(
                    (
                        f"slot:danger:{slot_inventory.total_db // 10}",
                        f"Antigravity 本机槽位逼近 {slot_inventory.cap} 上限",
                        f"当前 {slot_inventory.total_db}/{slot_inventory.cap}（主 {slot_inventory.main_count} / 可清子代理 {slot_inventory.cleanable_sub_count}），建议及时清理让位",
                    )
                )

        if not slots_only and grade != "IDLE" and (is_online or recent_active):
            if grade == "T3":
                for ev in notable_events:
                    if ev.category == "403":
                        t3_title = (
                            "Antigravity 账号核验告警 (T3)"
                            if getattr(ev, "is_verify_challenge_403", False)
                            else "Antigravity 封禁告警 (T3)"
                        )
                        candidates.append((ev.event_key, t3_title, ev.summary))
            elif grade == "T2":
                for ev in notable_events:
                    if ev.category == "503" or (
                        ev.category == "timeout"
                        and not ev.is_heavy_media_timeout
                        and not ev.is_proxy_outage_timeout
                    ):
                        candidates.append((ev.event_key, "Antigravity 限流/超时告警 (T2)", ev.summary))
            elif grade == "T1":
                # Deduplicate per contiguous cr=0 streak start or severe 10-step window start
                offending = next((c for c in recent_active if c.consec_miss >= T1_CONSEC_MISS_THRESHOLD), None)
                if offending is not None:
                    key = f"t1:{offending.conversation_id}:{offending.consec_miss_start_step}"
                    candidates.append(
                        (key, "Antigravity 疑似 T1 掉缓存", f"{offending.short_id} ({offending.model}) 已连续 {max_consec_miss} 步异常掉缓存")
                    )
                elif severe_frequent_miss_conv is not None:
                    c = severe_frequent_miss_conv
                    pct = int(round((c.recent10_hit_ratio or 0.0) * 100))
                    key = f"t1freq:{c.conversation_id}:{c.first_abnormal_step_in_recent10}"
                    candidates.append(
                        (key, "Antigravity 频繁掉缓存 (T1)", f"{c.short_id} 近 10 步异常掉缓存 {c.abnormal_in_recent10}/{c.cacheable_in_recent10} 步（有效命中仅 {pct}%）")
                    )
            else:
                # Re-arm rolling-24h step alert only after dropping below 90% of limit or after a 6h cooldown (prevents 00:00 duplicate popups)
                st_key = f"{steps_scope_label}:{eff_steps_alert}"
                prev_st = self._steps_alert_state.get(st_key)
                if eff_steps < int(eff_steps_alert * 0.9):
                    if prev_st is not None and prev_st[1]:
                        self._steps_alert_state[st_key] = (prev_st[0], False, prev_st[2])
                elif eff_steps >= eff_steps_alert:
                    can_emit = (
                        prev_st is None
                        or (not prev_st[1])
                        or (eff_now - prev_st[0]) >= 6.0 * 3600.0
                    )
                    if can_emit:
                        next_seq = (prev_st[2] + 1) if prev_st is not None else 1
                        self._steps_alert_state[st_key] = (eff_now, True, next_seq)
                        win_tag = "近24h" if rolling_24h_steps is not None else "今日"
                        candidates.append(
                            (
                                f"steps:{steps_scope_label}:{eff_steps_alert}:{next_seq}",
                                f"Antigravity {win_tag}步数红线 ({steps_scope_label})",
                                f"{steps_scope_label} {win_tag}已达 {eff_steps}/{eff_steps_alert} 步，注意控频护号",
                            )
                        )

        if not self._baseline_ready:
            immediate_critical: List[Tuple[str, str, str]] = []
            for item in candidates:
                self._emitted_alert_keys.append(item[0])
                # Never silence a main-conversation eviction risk alert on first poll!
                if item[0].startswith("slot:main_risk:"):
                    immediate_critical.append(item)
            self._baseline_ready = True
            return immediate_critical

        fresh: List[Tuple[str, str, str]] = []
        for item in candidates:
            if item[0] not in self._emitted_alert_keys:
                self._emitted_alert_keys.append(item[0])
                fresh.append(item)
        return fresh
