"""Main polling pipeline mixin coordinating transcripts, SQLite enrichment, logs, quota, and snapshots."""

from __future__ import annotations

import bisect
import datetime
import math
import time
from dataclasses import replace
from typing import Any, Callable, Dict, List, Optional, Tuple

from core.account_ledger import _mask_short
from core.config_store import sanitize_config
from core.monitor.constants import FRESHNESS_RESCUE_WINDOW_SEC, HISTORY_RANGE_SPECS, T1_CONSEC_MISS_THRESHOLD
from core.monitor.engine_diagnostics import _zone_with_rescue
from core.monitor.freshness_stats import hash_cid as _fresh_hash_cid, iter_step_observations as _iter_fresh_obs
from core.monitor.formatting import (
    _compute_freshness_zone,
    _format_freshness_invalid_reason,
    _is_light_immune_model,
    _normalize_tier_norm,
    compute_cacheable_hit_avg,
    format_model_name,
    format_relative_age,
    is_severe_freshness_invalid,
    is_step_discount_light_model,
    mask_email,
    resolve_model_freshness_window_sec,
    resolve_model_label,
    resolve_tier_display,
    short_email_label,
)
from core.monitor.models import (
    AccountQuotaInfo,
    ConversationSummary,
    LogEvent,
    ModelPerfStats,
    MonitorSnapshot,
    QuotaPoolInfo,
    StepRecord,
    _RawStepSlot,
)
from core.monitor.step_classifier import (
    _freshness_sort_key,
    _get_compute_adaptive_steps_v2,
    _pick_more_severe_deg_kind,
    _pick_preferred_deg_at,
    _tier_deg_min,
    compute_adaptive_daily_steps_limits,
    compute_pressure,
    compute_settled_rolling_24h_records,
)


class PollPipelineMixin:
    """Orchestrates locked end-to-end poll cycles and snapshot assembly."""

    def set_should_yield_fn(self, fn: Optional[Callable[[], bool]]) -> None:
        """Register an optional predicate (e.g. UI dragging flag) so long scan loops yield the GIL."""
        self._should_yield_fn = fn

    def _maybe_yield_for_ui(self) -> None:
        fn = self._should_yield_fn
        if fn is None or self._poll_yield_budget_remaining <= 0.0:
            return
        try:
            if not fn():
                return
        except Exception:
            return
        step_sleep = min(0.05, self._poll_yield_budget_remaining)
        if step_sleep > 0.0:
            self._poll_yield_budget_remaining -= step_sleep
            time.sleep(step_sleep)

    def update_config(self, config: Dict[str, Any]) -> None:
        with self._lock:
            self.config = sanitize_config(config)

    def poll(
        self,
        now_ts: Optional[float] = None,
        force_account: bool = False,
        target_conversation_id: str = "",
        view_account: str = "",
        history_range: str = "30m",
    ) -> MonitorSnapshot:
        with self._lock:
            return self._poll_locked(
                now_ts=now_ts,
                force_account=force_account,
                target_conversation_id=target_conversation_id,
                view_account=view_account,
                history_range=history_range,
            )

    def _poll_locked(
        self,
        now_ts: Optional[float] = None,
        force_account: bool = False,
        target_conversation_id: str = "",
        view_account: str = "",
        history_range: str = "30m",
    ) -> MonitorSnapshot:
        self._poll_seq += 1
        self._poll_yield_budget_remaining = 2.0
        self._in_poll = True
        try:
            return self._poll_locked_body(
                now_ts=now_ts,
                force_account=force_account,
                target_conversation_id=target_conversation_id,
                view_account=view_account,
                history_range=history_range,
            )
        finally:
            self._in_poll = False

    def _apply_freshness_pipeline(
        self,
        now: float,
        convs_bundle: List[Tuple[ConversationSummary, List[StepRecord], List[int]]],
        top_convs: List[ConversationSummary],
        convs: List[ConversationSummary],
        target_conv: Optional[ConversationSummary],
    ) -> None:
        """Feed survival observations (one-shot 7d backfill, then O(new steps)) and refresh v8.1 per-conv fields."""
        store = getattr(self, "_freshness_store", None)
        min_cache_tok = int(self.config.get("min_cacheable_tokens", 32000))
        if store is not None:
            fed_map = self._fresh_fed_ts
            horizon = now - 7.0 * 86400.0
            if self._freshness_needs_backfill:
                max_ts = 0.0
                n_obs = 0
                for c_b, all_st_b, _sc in convs_bundle:
                    if not all_st_b:
                        continue
                    for fam, ts_o, gap_o, hit_o in _iter_fresh_obs(all_st_b, min_cache_tok, since_ts=horizon):
                        if store.observe_bulk(fam, ts_o, gap_o, hit_o):
                            n_obs += 1
                            if ts_o > max_ts:
                                max_ts = ts_o
                    fed_map[c_b.conversation_id] = max(fed_map.get(c_b.conversation_id, 0.0), all_st_b[-1].timestamp)
                if n_obs > 0:
                    store.finish_backfill(max_ts)
                self._freshness_needs_backfill = False
            else:
                for c_b, all_st_b, _sc in convs_bundle:
                    if not all_st_b:
                        continue
                    cid = c_b.conversation_id
                    last_fed = fed_map.get(cid, 0.0)
                    if all_st_b[-1].timestamp <= last_fed:
                        continue
                    start = len(all_st_b) - 1
                    while start > 0 and all_st_b[start - 1].timestamp > last_fed:
                        start -= 1
                    start = max(0, start - 1)
                    cid_h = _fresh_hash_cid(cid)
                    since_obs = max(last_fed + 1e-6, horizon)
                    for fam, ts_o, gap_o, hit_o in _iter_fresh_obs(all_st_b[start:], min_cache_tok, since_ts=since_obs):
                        store.observe(fam, cid_h, ts_o, gap_o, hit_o)
                    fed_map[cid] = all_st_b[-1].timestamp
                    fed_map.move_to_end(cid)
            while len(fed_map) > 512:
                fed_map.popitem(last=False)

        large_th = max(32000, int(self.config.get("large_context_threshold", 60000)))
        ui_getter = getattr(self, "get_last_user_input_ts", None)
        seen_ids: set = set()
        pool = list(top_convs) + list(convs) + ([target_conv] if target_conv is not None else [])
        for c in pool:
            if id(c) in seen_ids:
                continue
            seen_ids.add(id(c))
            c.hit_avg10, c.hit_avg10_n = compute_cacheable_hit_avg(c.recent_steps)
            if callable(ui_getter):
                try:
                    c.last_user_input_ts = float(ui_getter(c.conversation_id) or 0.0)
                except Exception:
                    c.last_user_input_ts = 0.0
            if store is not None:
                self._apply_dynamic_freshness(c, now, store, large_th)
        for c in top_convs:
            gens = c._scoped_gens_all
            steps = c._scoped_steps_all
            if gens and steps:
                n_pair = min(len(gens), len(steps), 20)
                stats, _fb = self._compute_robust_conv_tps_stats(
                    gens[-n_pair:],
                    fallback_model=c.model_raw or c.model,
                    enum_map=self._model_enum_map,
                    step_models=[s.model for s in steps[-n_pair:]],
                )
                c.tps_avg10_n = int(stats.samples)
                c.tps_spread_pct = stats.spread_pct
                c.tps_regime_shift = bool(stats.regime_shift)
                if stats.value is not None:
                    c.tps = stats.value

    @staticmethod
    def _apply_dynamic_freshness(c: ConversationSummary, now: float, store: Any, large_th: int) -> None:
        """Overlay measured survival boundaries (T_safe / T_exp / hit probability) onto a large-context conversation."""
        if c.is_carryover_preview or c.context_tokens < large_th:
            return
        curve = store.curve_for_model(c.model_raw or c.model)
        elapsed = max(0.0, float(now) - float(c.latest_timestamp))
        c.freshness_hit_prob_pct = curve.hit_prob_pct(elapsed)
        if curve.is_prior:
            # Cold start keeps the legacy static window and 90s rescue exactly
            t_safe_p = int(c.freshness_window_sec or 210)
            c.freshness_basis = "prior"
            c.freshness_rescue_sec = FRESHNESS_RESCUE_WINDOW_SEC
            c.freshness_expire_sec = t_safe_p + FRESHNESS_RESCUE_WINDOW_SEC
            return
        t_safe = int(curve.t_safe)
        t_exp = int(curve.t_exp)
        c.freshness_window_sec = t_safe
        c.freshness_expire_sec = t_exp
        c.freshness_rescue_sec = max(0, t_exp - t_safe)
        c.freshness_basis = "measured"
        latest_st = c.recent_steps[-1] if c.recent_steps else None
        if c.freshness_invalid_reason:
            c.freshness_zone = "invalid"
            return
        if latest_st is not None and latest_st.classification == "abnormal_miss":
            if elapsed <= (t_exp + 300.0):
                c.freshness_invalid_reason = _format_freshness_invalid_reason(c.consec_miss, latest_st.reason)
                c.freshness_remaining_sec = None
                c.freshness_zone = "invalid"
            else:
                c.freshness_remaining_sec = None
                c.freshness_zone = ""
            return
        if elapsed <= (t_exp + 300.0):
            diff = float(t_safe) - elapsed
            c.freshness_remaining_sec = max(1, int(math.ceil(diff))) if diff > 0.0 else int(math.floor(diff))
        else:
            c.freshness_remaining_sec = None
        c.freshness_zone = (
            _zone_with_rescue(c.freshness_remaining_sec, c.freshness_invalid_reason, c.freshness_rescue_sec)
            if c.freshness_remaining_sec is not None
            else ""
        )

    def _select_primary_conversation(
        self,
        pool: List[ConversationSummary],
        now: float,
        fallback: Optional[ConversationSummary],
    ) -> Optional[ConversationSummary]:
        """Pinned focus is resolved in UI; here: latest real user input (<=1800s) among mains active <=600s,
        otherwise the newest step with a 45s anti-flap hold on the previous primary."""
        cands = [c for c in pool if (not c.is_subagent) and (now - c.latest_timestamp) <= 600.0]
        sel: Optional[ConversationSummary]
        if not cands:
            sel = fallback
        else:
            with_input = [
                c for c in cands if c.last_user_input_ts > 0.0 and (now - c.last_user_input_ts) <= 1800.0
            ]
            if with_input:
                sel = max(with_input, key=lambda c: (c.last_user_input_ts, c.latest_timestamp))
            else:
                newest = max(cands, key=lambda c: c.latest_timestamp)
                sel = newest
                prev_cid = getattr(self, "_last_primary_cid", "")
                if prev_cid and newest.conversation_id != prev_cid:
                    prev_c = next((c for c in cands if c.conversation_id == prev_cid), None)
                    if prev_c is not None and (now - prev_c.latest_timestamp) < 45.0:
                        sel = prev_c
        self._last_primary_cid = sel.conversation_id if sel is not None else ""
        return sel

    def _maybe_save_freshness_store(self, now: float) -> None:
        store = getattr(self, "_freshness_store", None)
        path = getattr(self, "freshness_stats_path", None)
        if store is None or path is None or self.read_only or not store.is_dirty():
            return
        if self._fresh_last_save_ts > 0.0 and (now - self._fresh_last_save_ts) < 60.0:
            return
        self._fresh_last_save_ts = now
        try:
            store.save_to_path(str(path))
        except OSError:
            pass

    def _poll_locked_body(
        self,
        now_ts: Optional[float] = None,
        force_account: bool = False,
        target_conversation_id: str = "",
        view_account: str = "",
        history_range: str = "30m",
    ) -> MonitorSnapshot:
        now = now_ts if now_ts is not None else time.time()
        self._log_tailer.poll(now)
        if getattr(self, "_freshness_store", None) is not None:
            self._freshness_store.decay_quiet_families(now)

        hr_key = (history_range or "30m").strip().lower()
        if hr_key not in HISTORY_RANGE_SPECS:
            hr_key = "30m"
        _hr_short, hr_label = HISTORY_RANGE_SPECS[hr_key]

        # Poll account liveness first so switch ledger & per-account step attribution stay up-to-date.
        # Reduce online interval to 5s (preserves all mock-online tests where now - _last_account_poll == 0)
        # and fast-probe cached Hub when Cockpit timeline just recorded a recent switch (<120s).
        prev_acct_label = self._account_cache.short_label if self._account_cache.online else ""
        prev_poll_ts = self._last_account_poll
        hub_dropped = (
            (self._account_cache.online or self._any_hub_pid_alive)
            and self._active_hub_pid > 0
            and not self._is_cached_hub_still_same_process()
        )
        account_interval = 5.0
        need_account_poll = force_account or hub_dropped or (now - self._last_account_poll >= account_interval)
        if not need_account_poll and self._account_cache.online and (now - self._last_account_poll >= 1.0):
            quick_tl = self._ledger.get_timeline(now - 3600.0)
            if quick_tl:
                last_tl_ts, last_tl_lbl = quick_tl[-1]
                if 0.0 <= (now - last_tl_ts) <= 120.0 and last_tl_lbl.lower() != prev_acct_label.lower():
                    fast_lbl = self._probe_active_hub_account_fast()
                    if fast_lbl is None or fast_lbl.lower() != prev_acct_label.lower():
                        need_account_poll = True
        if need_account_poll:
            self._refresh_account_cache(now, self._last_quota_family)
            if self._account_cache.online and self._account_cache.short_label:
                hint_ts = None
                if prev_acct_label and self._account_cache.short_label.lower() != prev_acct_label.lower():
                    hint_ts = self._find_recent_cold_switch_hint(max(prev_poll_ts, now - 60.0), now)
                self._ledger.observe_online(self._account_cache.short_label, now, hint_switch_ts=hint_ts)
                if self._account_cache.tier and hasattr(self._ledger, "observe_account_tier"):
                    self._ledger.observe_account_tier(self._account_cache.short_label, self._account_cache.tier, now)
        elif self._account_cache.online:
            if self._account_cache.pools:
                self._record_and_compute_quota_velocity(self._account_cache, now, record_sample=False)
                self._sync_account_active_pool(self._account_cache, self._account_cache.quota_family or self._last_quota_family)
            else:
                self._account_cache.tier_label, self._account_cache.tier_short = resolve_tier_display(self._account_cache.tier)
            if self._account_cache.short_label and self._account_cache.tier and hasattr(self._ledger, "observe_account_tier"):
                self._ledger.observe_account_tier(self._account_cache.short_label, self._account_cache.tier, now)

        today_start = datetime.datetime.fromtimestamp(now).replace(
            hour=0, minute=0, second=0, microsecond=0
        ).timestamp()
        win_sec = float(max(1, int(self.config["log_sliding_window_min"])) * 60)

        timeline = self._ledger.get_timeline(min(today_start, now - 7 * 86400.0))
        timeline_times = [t for t, _ in timeline]
        cur_acct_label = self._account_cache.short_label if self._account_cache.online else ""
        available_accounts = self._ledger.list_known_accounts(
            now - 7 * 86400.0,
            current_label=cur_acct_label,
            timeline=timeline,
        )

        raw_view = (view_account or "").strip()
        if raw_view == "__all__":
            req_view = "__all__"
            resolved_account = ""
            is_custom_account_view = True
        elif raw_view:
            norm_view = _mask_short(raw_view) or raw_view
            # Match canonical casing from available_accounts when possible
            canon = next((a for a in available_accounts if a.lower() == norm_view.lower()), norm_view)
            req_view = canon
            resolved_account = canon
            is_custom_account_view = (not cur_acct_label) or (canon.lower() != cur_acct_label.lower())
        else:
            req_view = ""
            resolved_account = cur_acct_label
            is_custom_account_view = False

        acct_filter_fn: Optional[Callable[[float], bool]] = None
        if resolved_account and timeline:
            acct_filter_fn = self._ledger.build_account_matcher(
                resolved_account,
                timeline,
                fallback_label=cur_acct_label,
            )
        elif resolved_account and is_custom_account_view:
            acct_filter_fn = lambda _ev_ts: False

        # Determine whether the target account has older (>48h) timeline presence so 30m historical anchor never misses e.g. 52h-old T1 accounts
        acct_has_older_tl = bool(
            resolved_account
            and any(lbl.lower() == resolved_account.lower() and ts < now - 40 * 3600.0 for ts, lbl in timeline)
        )
        if hr_key == "7d":
            range_start_ts = now - 7 * 86400.0
            lookback_cutoff = range_start_ts - 3600.0
            max_older_convs = 160
        elif hr_key == "today":
            range_start_ts = today_start
            lookback_cutoff = min(today_start - 3600.0, now - 48 * 3600.0)
            max_older_convs = 48
        elif hr_key == "6h":
            range_start_ts = now - 6 * 3600.0
            lookback_cutoff = min(today_start - 3600.0, now - 48 * 3600.0)
            max_older_convs = 48
        else:  # "30m"
            if is_custom_account_view:
                range_start_ts = now - win_sec
                lookback_cutoff = min(today_start - 3600.0, now - 48 * 3600.0)
                max_older_convs = 48
            else:
                range_start_ts = 0.0
                if acct_has_older_tl:
                    lookback_cutoff = now - 7 * 86400.0
                    max_older_convs = 160
                else:
                    lookback_cutoff = min(today_start - 3600.0, now - 48 * 3600.0)
                    max_older_convs = 48

        switch_timestamps = self._ledger.get_switch_timestamps(lookback_cutoff, timeline=timeline)
        rule_timestamps = self._observe_and_get_rule_timestamps(now, since_ts=0.0)
        current_acct_since_ts = timeline[-1][0] if (resolved_account and not is_custom_account_view and len(timeline) >= 2) else 0.0

        target_query = (target_conversation_id or "").strip()
        target_query_low = target_query.lower()

        rolling_24h_cutoff = now - 86400.0
        hot_cutoff = min(today_start, rolling_24h_cutoff) - 60.0
        all_recent = self._iter_recent_transcripts(
            lookback_cutoff,
            today_start,
            max_older=max_older_convs,
            hot_cutoff=hot_cutoff,
        )
        convs_bundle: List[Tuple[ConversationSummary, List[StepRecord], List[int]]] = []
        carryover_candidates: List[Tuple[float, str, List[Dict[str, Any]], bool, bool]] = []
        target_bundle: Optional[Tuple[ConversationSummary, List[StepRecord], List[int]]] = None
        collected_main_count = 0
        has_any_live_transcript = False
        latest_host_transcript_ts = 0.0
        want_carryover = bool(
            (not is_custom_account_view)
            and hr_key == "30m"
            and self._account_cache.online
            and acct_filter_fn is not None
        )

        total_today_steps = 0
        total_main_today_steps = 0
        total_subagent_today_steps = 0
        account_today_steps = 0
        account_main_today_steps = 0
        account_subagent_today_steps = 0
        total_24h_steps = 0
        total_main_24h_steps = 0
        total_subagent_24h_steps = 0
        total_p3_24h_steps = 0
        account_24h_steps = 0
        account_main_24h_steps = 0
        account_subagent_24h_steps = 0
        account_p3_24h_steps = 0
        range_steps = 0
        last_1h_steps = 0
        matched_in_eff_range_total = 0
        matched_in_eff_range_main = 0
        matched_in_eff_range_sub = 0
        hourly_counts: Dict[int, int] = {}
        hourly_24h_local_counts: Dict[Tuple[int, int, int, int], int] = {}
        account_24h_utc_buckets: Dict[int, int] = {}
        # Per-hour [m, sub, lt, p3, uc_raw_tokens]
        account_24h_utc_meta: Dict[int, List[int]] = {}
        one_hour_cutoff = now - 3600.0
        step_upper_bound = now + 5.0
        eff_range_step_cutoff = range_start_ts if range_start_ts > 0.0 else (now - win_sec)
        quiet_cutoff_ts = now - max(600.0, float(self.config.get("freshness_window_sec", 210)) + 305.0)
        four_bounds = (today_start, rolling_24h_cutoff, one_hour_cutoff, eff_range_step_cutoff)
        agg_env_sig = (
            resolved_account.lower(),
            bool(is_custom_account_view),
            hr_key,
            len(timeline),
            timeline[-1] if timeline else None,
            cur_acct_label.lower(),
            round(current_acct_since_ts, 1),
            tuple(round(t, 1) for t in switch_timestamps[-24:]),
            tuple(round(t, 1) for t in rule_timestamps[-64:]),
            int(self.config["idle_rewarm_sec"]),
            int(self.config.get("min_cacheable_tokens", 32000)),
            int(self.config.get("large_context_threshold", 60000)),
            self._model_enum_map_version,
            len(self._model_enum_map),
        )

        def _boundary_pos(min_ts_v: float, max_ts_v: float, bound_ts: float) -> int:
            if bound_ts <= min_ts_v:
                return 0
            if bound_ts > max_ts_v:
                return 2
            return 1

        def _clone_summary_tpl(
            tpl: ConversationSummary,
            scoped_tpl: List[StepRecord],
        ) -> ConversationSummary:
            return replace(
                tpl,
                recent_steps=list(tpl.recent_steps),
                recent_ttfts=list(tpl.recent_ttfts),
                recent_tps_list=list(tpl.recent_tps_list),
                _scoped_steps_all=list(scoped_tpl),
                _scoped_gens_all=[],
            )

        for idx_conv, (conv_id, tp, prefetched_stamp) in enumerate(all_recent):
            self._maybe_yield_for_ui()
            try:
                raw_steps, has_user_explicit, has_subagent_marker = self._read_transcript_cached(
                    conv_id,
                    tp,
                    prefetched_stamp=prefetched_stamp,
                    lookback_cutoff=lookback_cutoff,
                )
            except TypeError:
                raw_steps, has_user_explicit, has_subagent_marker = self._read_transcript_cached(
                    conv_id,
                    tp,
                    prefetched_stamp=prefetched_stamp,
                )
            if not raw_steps:
                continue

            last_step_raw = raw_steps[-1]
            last_raw_ts = float(
                last_step_raw.timestamp
                if isinstance(last_step_raw, _RawStepSlot)
                else (last_step_raw.get("timestamp", 0.0) or 0.0)
            )
            inc_meta_ts = self._transcript_inc_state.get(conv_id)
            if inc_meta_ts is not None:
                inc_max_ts = float(inc_meta_ts.get("max_step_ts", 0.0) or 0.0)
                if inc_max_ts > last_raw_ts:
                    last_raw_ts = inc_max_ts
            if last_raw_ts > latest_host_transcript_ts:
                latest_host_transcript_ts = last_raw_ts
            if (now - last_raw_ts) <= 120.0:
                has_any_live_transcript = True

            is_sub_conv = self._is_subagent_conv(conv_id, has_user_explicit, has_subagent_marker)

            matches_target = bool(
                target_query_low
                and (conv_id.lower() == target_query_low or conv_id.lower().startswith(target_query_low))
            )
            scan_limit = 96 if (acct_filter_fn is not None or hr_key != "30m") else 24
            main_collect_cap = 24 if hr_key in ("today", "7d") else 16
            want_summary = (
                idx_conv < scan_limit
                or (not is_sub_conv and collected_main_count < main_collect_cap)
                or matches_target
            )

            is_quiet_static = (not matches_target) and (last_raw_ts > 0.0) and (last_raw_ts < quiet_cutoff_ts)
            agg_key = (prefetched_stamp, is_sub_conv, agg_env_sig)
            cached_slot = self._static_conv_agg_cache.get(conv_id) if is_quiet_static else None
            cached_agg = cached_slot[1] if (cached_slot is not None and cached_slot[0] == agg_key) else None
            agg_hit = False
            if cached_agg is not None:
                c_min_ts = cached_agg["min_ts"]
                c_max_ts = cached_agg["max_ts"]
                if c_min_ts is not None and c_max_ts is not None and c_max_ts <= step_upper_bound:
                    cur_bstate = tuple(_boundary_pos(c_min_ts, c_max_ts, b) for b in four_bounds)
                    if (1 not in cur_bstate) and cur_bstate == cached_agg["bstate"]:
                        agg_hit = True
                elif c_min_ts is None and c_max_ts is None and cached_agg["bstate"] == ():
                    agg_hit = True

            if agg_hit and cached_agg is not None:
                self._static_conv_agg_cache.move_to_end(conv_id)
                total_today_steps += cached_agg["d_total_today"]
                total_main_today_steps += cached_agg["d_total_main_today"]
                total_subagent_today_steps += cached_agg["d_total_sub_today"]
                total_24h_steps += cached_agg["d_total_24h"]
                total_main_24h_steps += cached_agg["d_total_main_24h"]
                total_subagent_24h_steps += cached_agg["d_total_sub_24h"]
                total_p3_24h_steps += int(cached_agg.get("d_total_p3_24h", 0) or 0)
                account_today_steps += cached_agg["d_acct_today"]
                account_main_today_steps += cached_agg["d_acct_main_today"]
                account_subagent_today_steps += cached_agg["d_acct_sub_today"]
                account_24h_steps += cached_agg["d_acct_24h"]
                account_main_24h_steps += cached_agg["d_acct_main_24h"]
                account_subagent_24h_steps += cached_agg["d_acct_sub_24h"]
                account_p3_24h_steps += int(cached_agg.get("d_acct_p3_24h", 0) or 0)
                c_range_s = cached_agg["d_range_steps"]
                range_steps += c_range_s
                if c_range_s > 0:
                    matched_in_eff_range_total += 1
                    if is_sub_conv:
                        matched_in_eff_range_sub += 1
                    else:
                        matched_in_eff_range_main += 1
                last_1h_steps += cached_agg["d_last_1h_steps"]
                for hr_k, cnt_v in cached_agg["d_hourly_counts"]:
                    hourly_counts[hr_k] = hourly_counts.get(hr_k, 0) + cnt_v
                for lkey_k, cnt_v in cached_agg["d_hourly_24h_local"]:
                    hourly_24h_local_counts[lkey_k] = hourly_24h_local_counts.get(lkey_k, 0) + cnt_v
                for hk_k, cnt_v in cached_agg["d_acct_24h_utc"]:
                    account_24h_utc_buckets[hk_k] = account_24h_utc_buckets.get(hk_k, 0) + cnt_v
                for hk_k, m_tup in cached_agg.get("d_acct_24h_utc_meta", ()):
                    dst_m = account_24h_utc_meta.get(hk_k)
                    if dst_m is None:
                        account_24h_utc_meta[hk_k] = [m_tup[0], m_tup[1], m_tup[2], m_tup[3], m_tup[4]]
                    else:
                        dst_m[0] += m_tup[0]
                        dst_m[1] += m_tup[1]
                        dst_m[2] += m_tup[2]
                        dst_m[3] += m_tup[3]
                        dst_m[4] += m_tup[4]

                if not want_summary:
                    continue
                sum_ent = cached_agg["summary_entry"]
                if sum_ent is None:
                    built_now = self._build_conversation_summary(
                        conv_id=conv_id,
                        raw_steps=raw_steps,
                        has_user_explicit=has_user_explicit,
                        has_subagent_marker=has_subagent_marker or is_sub_conv,
                        now=now,
                        switch_timestamps=switch_timestamps,
                        current_acct_since_ts=0.0 if acct_filter_fn is not None else current_acct_since_ts,
                        account_filter_fn=acct_filter_fn,
                        range_start_ts=range_start_ts,
                        rule_change_timestamps=rule_timestamps,
                        resolve_title=False,
                    )
                    if built_now is None:
                        cached_agg["summary_entry"] = ("empty",)
                        continue
                    scoped_tpl = list(built_now[0]._scoped_steps_all)
                    tpl_copy = replace(
                        built_now[0],
                        recent_steps=list(built_now[0].recent_steps),
                        recent_ttfts=list(built_now[0].recent_ttfts),
                        recent_tps_list=list(built_now[0].recent_tps_list),
                        _scoped_steps_all=[],
                        _scoped_gens_all=[],
                    )
                    cached_agg["summary_entry"] = ("built", tpl_copy, built_now[1], built_now[2], scoped_tpl)
                    built = built_now
                elif sum_ent[0] == "empty":
                    continue
                else:
                    _tag, tpl_copy, all_st_c, sc_idx_c, scoped_tpl = sum_ent
                    built = (_clone_summary_tpl(tpl_copy, scoped_tpl), all_st_c, sc_idx_c)
                convs_bundle.append(built)
                if not built[0].is_subagent:
                    collected_main_count += 1
                continue

            d_total_today = 0
            d_total_main_today = 0
            d_total_sub_today = 0
            d_total_24h = 0
            d_total_main_24h = 0
            d_total_sub_24h = 0
            d_total_p3_24h = 0
            d_acct_today = 0
            d_acct_main_today = 0
            d_acct_sub_today = 0
            d_acct_24h = 0
            d_acct_main_24h = 0
            d_acct_sub_24h = 0
            d_acct_p3_24h = 0
            d_range_steps = 0
            d_last_1h_steps = 0
            d_hourly: Dict[int, int] = {}
            d_hourly_24h: Dict[Tuple[int, int, int, int], int] = {}
            d_acct_utc: Dict[int, int] = {}
            d_acct_utc_meta: Dict[int, List[int]] = {}
            c_min_ts: Optional[float] = None
            c_max_ts: Optional[float] = None

            for s in raw_steps:
                is_slot_s = isinstance(s, _RawStepSlot)
                sts = float(s.timestamp if is_slot_s else (s.get("timestamp", 0.0) or 0.0))
                if sts <= 0.0 or sts > step_upper_bound:
                    continue
                if c_min_ts is None or sts < c_min_ts:
                    c_min_ts = sts
                if c_max_ts is None or sts > c_max_ts:
                    c_max_ts = sts
                if sts >= today_start:
                    d_total_today += 1
                    if is_sub_conv:
                        d_total_sub_today += 1
                    else:
                        d_total_main_today += 1
                is_24h = sts >= rolling_24h_cutoff
                is_lt_s = False
                is_p3_s = False
                raw_in_s = 0
                if is_24h:
                    d_total_24h += 1
                    if is_sub_conv:
                        d_total_sub_24h += 1
                    else:
                        d_total_main_24h += 1
                    raw_m_s = str(s.model if is_slot_s else (s.get("model", "") or "")).strip()
                    raw_in_s = max(0, int(s.input_tokens if is_slot_s else (s.get("input_tokens", 0) or 0)))
                    if raw_m_s:
                        res_m_s = resolve_model_label(raw_m_s, enum_map=self._model_enum_map)
                        is_lt_s = is_step_discount_light_model(res_m_s)
                        is_p3_s = self._classify_model_pool(res_m_s, raw_m_s) == "3p"
                        if is_p3_s:
                            d_total_p3_24h += 1

                in_scope = True if acct_filter_fn is None else acct_filter_fn(sts)
                if not in_scope:
                    continue

                if sts >= eff_range_step_cutoff:
                    d_range_steps += 1
                if sts >= one_hour_cutoff:
                    d_last_1h_steps += 1
                if sts >= today_start:
                    if resolved_account:
                        d_acct_today += 1
                        if is_sub_conv:
                            d_acct_sub_today += 1
                        else:
                            d_acct_main_today += 1
                    hr = datetime.datetime.fromtimestamp(sts).hour
                    d_hourly[hr] = d_hourly.get(hr, 0) + 1
                if is_24h:
                    if resolved_account:
                        d_acct_24h += 1
                        if is_sub_conv:
                            d_acct_sub_24h += 1
                        else:
                            d_acct_main_24h += 1
                        if is_p3_s:
                            d_acct_p3_24h += 1
                        hk_utc = int(sts // 3600)
                        d_acct_utc[hk_utc] = d_acct_utc.get(hk_utc, 0) + 1
                        mslot = d_acct_utc_meta.get(hk_utc)
                        if mslot is None:
                            mslot = [0, 0, 0, 0, 0]
                            d_acct_utc_meta[hk_utc] = mslot
                        if is_sub_conv:
                            mslot[1] += 1
                        else:
                            mslot[0] += 1
                        if is_lt_s:
                            mslot[2] += 1
                        if is_p3_s:
                            mslot[3] += 1
                        mslot[4] += raw_in_s
                    dt_s = datetime.datetime.fromtimestamp(sts)
                    lkey = (dt_s.year, dt_s.month, dt_s.day, dt_s.hour)
                    d_hourly_24h[lkey] = d_hourly_24h.get(lkey, 0) + 1

            total_today_steps += d_total_today
            total_main_today_steps += d_total_main_today
            total_subagent_today_steps += d_total_sub_today
            total_24h_steps += d_total_24h
            total_main_24h_steps += d_total_main_24h
            total_subagent_24h_steps += d_total_sub_24h
            total_p3_24h_steps += d_total_p3_24h
            account_today_steps += d_acct_today
            account_main_today_steps += d_acct_main_today
            account_subagent_today_steps += d_acct_sub_today
            account_24h_steps += d_acct_24h
            account_main_24h_steps += d_acct_main_24h
            account_subagent_24h_steps += d_acct_sub_24h
            account_p3_24h_steps += d_acct_p3_24h
            range_steps += d_range_steps
            if d_range_steps > 0:
                matched_in_eff_range_total += 1
                if is_sub_conv:
                    matched_in_eff_range_sub += 1
                else:
                    matched_in_eff_range_main += 1
            last_1h_steps += d_last_1h_steps
            for hr_k, cnt_v in d_hourly.items():
                hourly_counts[hr_k] = hourly_counts.get(hr_k, 0) + cnt_v
            for lkey_k, cnt_v in d_hourly_24h.items():
                hourly_24h_local_counts[lkey_k] = hourly_24h_local_counts.get(lkey_k, 0) + cnt_v
            for hk_k, cnt_v in d_acct_utc.items():
                account_24h_utc_buckets[hk_k] = account_24h_utc_buckets.get(hk_k, 0) + cnt_v
            for hk_k, mslot in d_acct_utc_meta.items():
                dst_m = account_24h_utc_meta.get(hk_k)
                if dst_m is None:
                    account_24h_utc_meta[hk_k] = [mslot[0], mslot[1], mslot[2], mslot[3], mslot[4]]
                else:
                    dst_m[0] += mslot[0]
                    dst_m[1] += mslot[1]
                    dst_m[2] += mslot[2]
                    dst_m[3] += mslot[3]
                    dst_m[4] += mslot[4]

            summary_cache_ent: Any = None
            built = None
            if want_summary:
                built = self._build_conversation_summary(
                    conv_id=conv_id,
                    raw_steps=raw_steps,
                    has_user_explicit=has_user_explicit,
                    has_subagent_marker=has_subagent_marker or is_sub_conv,
                    now=now,
                    switch_timestamps=switch_timestamps,
                    current_acct_since_ts=0.0 if acct_filter_fn is not None else current_acct_since_ts,
                    account_filter_fn=acct_filter_fn,
                    range_start_ts=range_start_ts,
                    rule_change_timestamps=rule_timestamps,
                    resolve_title=False,
                )
                if built is None:
                    summary_cache_ent = ("empty",)
                else:
                    scoped_tpl = list(built[0]._scoped_steps_all)
                    tpl_copy = replace(
                        built[0],
                        recent_steps=list(built[0].recent_steps),
                        recent_ttfts=list(built[0].recent_ttfts),
                        recent_tps_list=list(built[0].recent_tps_list),
                        _scoped_steps_all=[],
                        _scoped_gens_all=[],
                    )
                    summary_cache_ent = ("built", tpl_copy, built[1], built[2], scoped_tpl)

            if is_quiet_static:
                bstate = (
                    tuple(_boundary_pos(c_min_ts, c_max_ts, b) for b in four_bounds)
                    if (c_min_ts is not None and c_max_ts is not None)
                    else ()
                )
                if 1 not in bstate:
                    self._static_conv_agg_cache[conv_id] = (
                        agg_key,
                        {
                            "min_ts": c_min_ts,
                            "max_ts": c_max_ts,
                            "bstate": bstate,
                            "d_total_today": d_total_today,
                            "d_total_main_today": d_total_main_today,
                            "d_total_sub_today": d_total_sub_today,
                            "d_total_24h": d_total_24h,
                            "d_total_main_24h": d_total_main_24h,
                            "d_total_sub_24h": d_total_sub_24h,
                            "d_total_p3_24h": d_total_p3_24h,
                            "d_acct_today": d_acct_today,
                            "d_acct_main_today": d_acct_main_today,
                            "d_acct_sub_today": d_acct_sub_today,
                            "d_acct_24h": d_acct_24h,
                            "d_acct_main_24h": d_acct_main_24h,
                            "d_acct_sub_24h": d_acct_sub_24h,
                            "d_acct_p3_24h": d_acct_p3_24h,
                            "d_range_steps": d_range_steps,
                            "d_last_1h_steps": d_last_1h_steps,
                            "d_hourly_counts": tuple(d_hourly.items()),
                            "d_hourly_24h_local": tuple(d_hourly_24h.items()),
                            "d_acct_24h_utc": tuple(d_acct_utc.items()),
                            "d_acct_24h_utc_meta": tuple((hk, tuple(v)) for hk, v in d_acct_utc_meta.items()),
                            "summary_entry": summary_cache_ent,
                        },
                    )
                    self._static_conv_agg_cache.move_to_end(conv_id)
                    while len(self._static_conv_agg_cache) > 256:
                        self._static_conv_agg_cache.popitem(last=False)

            if not want_summary:
                continue
            if built is None:
                if want_carryover and (not is_sub_conv) and (now - last_raw_ts) <= 600.0:
                    carryover_candidates.append((last_raw_ts, conv_id, raw_steps, has_user_explicit, has_subagent_marker or is_sub_conv))
                continue
            # Also track live carryover preview if this main conv was active in last 10m under another account,
            # while current account has no step in the last 10m (e.g. switched back to an older account).
            if (
                want_carryover
                and (not built[0].is_subagent)
                and (now - last_raw_ts) <= 600.0
                and (now - built[0].latest_timestamp) > 600.0
            ):
                carryover_candidates.append((last_raw_ts, conv_id, raw_steps, has_user_explicit, has_subagent_marker or is_sub_conv))
            convs_bundle.append(built)
            if not built[0].is_subagent:
                collected_main_count += 1
            if matches_target and (target_bundle is None or conv_id.lower() == target_query_low):
                target_bundle = built

        if target_query_low and target_bundle is None:
            resolved_tp = self._resolve_conversation_transcript(target_query)
            if resolved_tp is not None:
                res_id, res_path = resolved_tp
                raw_steps, has_ue, has_sm = self._read_transcript_cached(res_id, res_path)
                if raw_steps:
                    target_bundle = self._build_conversation_summary(
                        conv_id=res_id,
                        raw_steps=raw_steps,
                        has_user_explicit=has_ue,
                        has_subagent_marker=has_sm,
                        now=now,
                        switch_timestamps=switch_timestamps,
                        current_acct_since_ts=0.0,
                        account_filter_fn=None,
                        range_start_ts=0.0,
                        rule_change_timestamps=rule_timestamps,
                        resolve_title=False,
                    )

        convs_bundle.sort(key=lambda b: b[0].latest_timestamp, reverse=True)
        main_protect_cap = 24 if hr_key in ("today", "7d") else 12
        top_bundle_cap = 48 if hr_key in ("today", "7d") else 24
        protected_mains = [b for b in convs_bundle if not b[0].is_subagent][:main_protect_cap]
        seen_ids = {b[0].conversation_id for b in protected_mains}
        top_bundles: List[Tuple[ConversationSummary, List[StepRecord], List[int]]] = list(protected_mains)
        for b in convs_bundle:
            if len(top_bundles) >= top_bundle_cap:
                break
            if b[0].conversation_id not in seen_ids:
                top_bundles.append(b)
                seen_ids.add(b[0].conversation_id)
        top_bundles.sort(key=lambda b: b[0].latest_timestamp, reverse=True)

        is_acct_scoped = acct_filter_fn is not None
        need_wide_gens = hr_key != "30m"
        enrich_eval_since = 0.0 if is_acct_scoped else current_acct_since_ts
        for idx_tb, (c, all_st, sc_idx) in enumerate(top_bundles):
            self._hydrate_conv_title_and_parent(c)
            use_wide_for_c = bool(
                need_wide_gens
                and (idx_tb < 24 or c.abnormal_in_recent10 > 0 or c.consec_miss > 0)
            )
            self._enrich_conv_from_db(
                c,
                all_steps=all_st,
                scoped_indices=sc_idx,
                account_scoped=is_acct_scoped,
                need_full_window_gens=use_wide_for_c,
                eval_since_ts=enrich_eval_since,
                now=now,
            )
        target_conv: Optional[ConversationSummary] = target_bundle[0] if target_bundle is not None else None
        if target_conv is not None:
            self._hydrate_conv_title_and_parent(target_conv)
        if target_bundle is not None and target_bundle[0].conversation_id not in seen_ids:
            self._enrich_conv_from_db(
                target_bundle[0],
                all_steps=target_bundle[1],
                scoped_indices=target_bundle[2],
                account_scoped=False,
                eval_since_ts=0.0,
                now=now,
            )

        top_convs = [b[0] for b in top_bundles]
        convs = [b[0] for b in convs_bundle]
        self._apply_freshness_pipeline(now, convs_bundle, top_convs, convs, target_conv)

        main_convs = [c for c in top_convs if not c.is_subagent]
        primary = main_convs[0] if main_convs else (top_convs[0] if top_convs else None)
        active_family = (
            "3p"
            if (primary and any(k in primary.model_raw.lower() for k in ("claude", "fable", "opus", "sonnet", "gpt")))
            else "gemini"
        )
        if not is_custom_account_view and active_family != self._last_quota_family:
            self._last_quota_family = active_family
            if self._account_cache.pools:
                self._sync_account_active_pool(self._account_cache, active_family)
            else:
                self._refresh_account_cache(now, active_family)
                if self._account_cache.online and self._account_cache.short_label:
                    self._ledger.observe_online(self._account_cache.short_label, now)
                    if self._account_cache.tier and hasattr(self._ledger, "observe_account_tier"):
                        self._ledger.observe_account_tier(self._account_cache.short_label, self._account_cache.tier, now)

        if resolved_account:
            steps_scope_label = resolved_account
            log_scope_label = resolved_account
            today_steps = account_today_steps
            main_today_steps = account_main_today_steps
            subagent_today_steps = account_subagent_today_steps
            rolling_24h_steps = account_24h_steps
            main_24h_steps = account_main_24h_steps
            subagent_24h_steps = account_subagent_24h_steps
            steps_3p_24h_live = account_p3_24h_steps
            steps_gemini_24h_live = max(0, account_24h_steps - account_p3_24h_steps)
        else:
            steps_scope_label = "全机"
            log_scope_label = "全机"
            today_steps = total_today_steps
            main_today_steps = total_main_today_steps
            subagent_today_steps = total_subagent_today_steps
            rolling_24h_steps = total_24h_steps
            main_24h_steps = total_main_24h_steps
            subagent_24h_steps = total_subagent_24h_steps
            steps_3p_24h_live = total_p3_24h_steps
            steps_gemini_24h_live = max(0, total_24h_steps - total_p3_24h_steps)

        peak_hour_steps = 0
        peak_hour_label = ""
        if hourly_counts:
            peak_hr, peak_hour_steps = max(hourly_counts.items(), key=lambda kv: (kv[1], kv[0]))
            peak_hour_label = f"{peak_hr:02d}:00-{(peak_hr + 1) % 24:02d}:00"

        peak_hour_steps_24h = 0
        peak_hour_label_24h = ""
        if hourly_24h_local_counts:
            today_date_tup = datetime.datetime.fromtimestamp(now).timetuple()[:3]
            peak_lk, peak_hour_steps_24h = max(hourly_24h_local_counts.items(), key=lambda kv: (kv[1], kv[0]))
            p_y, p_m, p_d, p_h = peak_lk
            span_txt = f"{p_h:02d}:00-{(p_h + 1) % 24:02d}:00"
            peak_hour_label_24h = f"昨日 {span_txt}" if (p_y, p_m, p_d) < today_date_tup else span_txt

        # Large-context freshness applies to live current-account monitoring (including when online user inspects 6h/today/7d)
        if is_custom_account_view or (
            not self._account_cache.online and (hr_key != "30m" or not has_any_live_transcript)
        ):
            large_freshness: List[ConversationSummary] = []
        else:
            large_freshness = [
                c
                for c in convs
                if (not c.is_subagent) and (c.freshness_remaining_sec is not None or c.freshness_invalid_reason)
            ]
            large_freshness.sort(key=_freshness_sort_key)

        min_fresh_sec: Optional[int] = None
        min_fresh_conv = ""
        min_fresh_title = ""
        min_fresh_ctx = 0
        min_fresh_invalid = ""
        min_fresh_window_sec = int(self.config.get("freshness_window_sec", 210))
        min_fresh_zone = ""
        min_fresh_rescue_sec = FRESHNESS_RESCUE_WINDOW_SEC
        min_fresh_expire_sec = 0
        min_fresh_hit_prob: Optional[int] = None
        min_fresh_basis = ""
        expiring_soon_count = 0
        if large_freshness:
            for _fc in large_freshness[:12]:
                if not _fc.title:
                    _fc.title = self._resolve_conv_title(_fc.conversation_id)
            head_f = large_freshness[0]
            min_fresh_sec = head_f.freshness_remaining_sec
            min_fresh_conv = head_f.short_id
            min_fresh_title = head_f.title
            min_fresh_ctx = head_f.context_tokens
            min_fresh_invalid = head_f.freshness_invalid_reason
            min_fresh_window_sec = head_f.freshness_window_sec
            min_fresh_zone = head_f.freshness_zone
            min_fresh_rescue_sec = int(head_f.freshness_rescue_sec or FRESHNESS_RESCUE_WINDOW_SEC)
            min_fresh_expire_sec = int(head_f.freshness_expire_sec or 0)
            min_fresh_hit_prob = head_f.freshness_hit_prob_pct
            min_fresh_basis = head_f.freshness_basis
            expiring_soon_count = sum(
                1 for fc in large_freshness if fc.freshness_zone in ("invalid", "rescue", "warn")
            )

        machine_today_log = self._log_tailer.get_machine_today_counts(now)

        is_historical_rating = False
        rating_anchor_ts = now
        historical_tag = ""
        prior_hist_warning = ""

        if hr_key == "30m":
            live_win_start = now - win_sec
            live_eval_floor = max(live_win_start, current_acct_since_ts) if current_acct_since_ts > 0.0 else live_win_start
            live_log, today_log, live_notable = self._log_tailer.get_counts(
                now,
                self.config["log_sliding_window_min"],
                account_filter_fn=acct_filter_fn,
                range_start_ts=live_win_start,
                range_end_ts=now,
                max_notable=None,
            )
            live_active = [c for c in top_convs if c.latest_timestamp >= live_win_start]
            has_live_acct_activity = bool(live_active) or (live_log["503"] + live_log["timeout"] + live_log["403"] > 0)
            if (not has_live_acct_activity) and self._account_cache.online and (not is_custom_account_view):
                # Do not fall back to stale historical T0 when the user returns after >30m and hits an immediate proxy outage
                probe_cnt, _probe_s, probe_e, _probe_b = self._log_tailer.get_proxy_outage_info(
                    now,
                    self.config["log_sliding_window_min"],
                    account_filter_fn=acct_filter_fn,
                    range_start_ts=live_win_start,
                    range_end_ts=now,
                )
                if probe_cnt > 0 and probe_e > 0.0 and (now - probe_e) <= 900.0:
                    has_live_acct_activity = True

            if has_live_acct_activity:
                # Recompute miss counters strictly inside current live session floor so yesterday's misses never leak into today's live T1!
                for c in live_active:
                    self._recompute_conv_eval_stats(c, live_eval_floor)
                recent_active = live_active
                recent_log = live_log
                notable_events = live_notable
                eval_cutoff_ts = live_eval_floor
                eval_end_ts = now
                # Guard against 1-step pure expected_cold (0 cacheable verification) washing away an account's prior historical T1/T2!
                live_cacheable = sum(c.cacheable_in_recent10 for c in live_active)
                if live_cacheable == 0 and (live_log["503"] + live_log["timeout"] + live_log["403"] == 0):
                    # Check if this account had prior degraded history before live_eval_floor
                    prior_steps_ts = max(
                        (
                            s.timestamp
                            for c in top_convs
                            for s in c._scoped_steps_all
                            if s.timestamp < live_eval_floor - 2.0
                        ),
                        default=0.0,
                    )
                    prior_err_ts = self._log_tailer.get_latest_account_event_ts(
                        account_filter_fn=acct_filter_fn,
                        since_ts=lookback_cutoff,
                    )
                    if prior_err_ts >= live_eval_floor - 2.0:
                        prior_err_ts = 0.0
                    p_anchor = max(prior_steps_ts, prior_err_ts)
                    if p_anchor > 0.0:
                        p_win_s = p_anchor - win_sec
                        p_log, _, p_notable_raw = self._log_tailer.get_counts(
                            now,
                            self.config["log_sliding_window_min"],
                            account_filter_fn=acct_filter_fn,
                            range_start_ts=p_win_s,
                            range_end_ts=p_anchor,
                            max_notable=None,
                        )
                        p_notable_ann = self._annotate_log_events_with_conversations(p_notable_raw, top_convs)
                        p_notable_ann = self._annotate_proxy_outage_timeouts(p_notable_ann, account_filter_fn=acct_filter_fn)
                        p_heavy_to = sum(
                            1 for ev in p_notable_ann if ev.category == "timeout" and ev.is_heavy_media_timeout
                        )
                        p_proxy_to = sum(
                            1
                            for ev in p_notable_ann
                            if ev.category == "timeout" and ev.is_proxy_outage_timeout and not ev.is_heavy_media_timeout
                        )
                        p_non_srv_to = sum(
                            1
                            for ev in p_notable_ann
                            if ev.category == "timeout"
                            and (not ev.is_heavy_media_timeout)
                            and (not ev.is_proxy_outage_timeout)
                            and getattr(ev, "timeout_kind", "inference_server") != "inference_server"
                        )
                        p_server_to = max(0, p_log["timeout"] - p_heavy_to - p_proxy_to - p_non_srv_to)
                        p_consec = 0
                        p_freq_t1 = False
                        for c in top_convs:
                            p_st = [s for s in c._scoped_steps_all if p_win_s <= s.timestamp <= p_anchor + 2.0]
                            cm = 0
                            for s in reversed(p_st):
                                if s.classification == "abnormal_miss":
                                    cm += 1
                                else:
                                    break
                            p_consec = max(p_consec, cm)
                            p_r10 = p_st[-10:]
                            p_abn = sum(1 for s in p_r10 if s.classification == "abnormal_miss")
                            p_hit = sum(1 for s in p_r10 if s.classification == "hit")
                            p_cach = p_abn + p_hit
                            if p_abn >= 4 and p_cach >= 4 and (p_hit / float(p_cach)) < 0.5:
                                p_freq_t1 = True
                        live_floor_convs = [c for c in live_active if c.latest_timestamp >= live_eval_floor - 2.0]
                        has_live_main_step = any(not c.is_subagent for c in live_floor_convs)
                        if has_live_main_step:
                            p_suffix_403 = "首步冷启尚未验真"
                            p_suffix_std = "首步冷启待次拍验真"
                        elif live_floor_convs:
                            p_suffix_403 = "仅子代理冷启采样，待主对话新步验真"
                            p_suffix_std = "仅子代理冷启采样，待主对话新步验真"
                        else:
                            p_suffix_403 = "尚无新对话采样，待发新步验真"
                            p_suffix_std = "尚无新对话采样，待发新步验真"
                        if p_log["403"] > 0:
                            prior_hist_warning = f"前序历史曾触发 403（{format_relative_age(now - p_anchor)}），{p_suffix_403}"
                        elif (p_server_to + p_log["503"]) >= 2:
                            prior_hist_warning = f"前序历史曾触发 T2 限流（{format_relative_age(now - p_anchor)}），{p_suffix_std}"
                        elif p_consec >= T1_CONSEC_MISS_THRESHOLD:
                            prior_hist_warning = f"前序历史曾连续 {p_consec} 步掉缓存 T1（{format_relative_age(now - p_anchor)}），{p_suffix_std}"
                        elif p_freq_t1:
                            prior_hist_warning = f"前序历史曾频繁掉缓存 T1（{format_relative_age(now - p_anchor)}），{p_suffix_std}"
                if is_custom_account_view:
                    is_historical_rating = True
                    historical_tag = f"历史视角 · {resolved_account or '全机'}"
            else:
                if is_custom_account_view:
                    recent_active = []
                    recent_log = live_log
                    notable_events = []
                    eval_cutoff_ts = live_win_start
                    eval_end_ts = now
                    is_historical_rating = True
                    rating_anchor_ts = now
                    historical_tag = f"{hr_label}汇总"
                    last_t2_error_ts = 0.0
                else:
                    latest_step_ts = top_convs[0].latest_timestamp if top_convs else 0.0
                    latest_err_ts = self._log_tailer.get_latest_account_event_ts(
                        account_filter_fn=acct_filter_fn,
                        since_ts=lookback_cutoff,
                    )
                    anchor_ts = max(latest_step_ts, latest_err_ts)
                    if anchor_ts > 0.0:
                        is_historical_rating = True
                        rating_anchor_ts = anchor_ts
                        eval_cutoff_ts = anchor_ts - win_sec
                        eval_end_ts = anchor_ts
                        recent_active = [c for c in top_convs if c.latest_timestamp >= eval_cutoff_ts]
                        for c in recent_active:
                            self._recompute_conv_eval_stats(c, eval_cutoff_ts)
                        recent_log, today_log, notable_events = self._log_tailer.get_counts(
                            now,
                            self.config["log_sliding_window_min"],
                            account_filter_fn=acct_filter_fn,
                            range_start_ts=eval_cutoff_ts,
                            range_end_ts=eval_end_ts,
                            max_notable=None,
                        )
                        historical_tag = f"历史参考 · {format_relative_age(now - anchor_ts)}"
                    else:
                        recent_active = []
                        recent_log = live_log
                        notable_events = []
                        eval_cutoff_ts = live_win_start
                        eval_end_ts = now
                        last_t2_error_ts = 0.0
        else:
            is_historical_rating = True
            eval_cutoff_ts = range_start_ts
            eval_end_ts = now
            recent_active = list(top_convs)
            recent_log, today_log, notable_events = self._log_tailer.get_counts(
                now,
                self.config["log_sliding_window_min"],
                account_filter_fn=acct_filter_fn,
                range_start_ts=eval_cutoff_ts,
                range_end_ts=eval_end_ts,
                max_notable=None,
            )
            last_t2_error_ts = self._log_tailer.get_latest_error_ts(
                now,
                self.config["log_sliding_window_min"],
                categories=("503", "timeout"),
                account_filter_fn=acct_filter_fn,
                range_start_ts=eval_cutoff_ts,
                range_end_ts=eval_end_ts,
            )
            rating_anchor_ts = max(
                top_convs[0].latest_timestamp if top_convs else 0.0,
                last_t2_error_ts,
            ) or now
            historical_tag = f"{hr_label}汇总"

        # Refresh top-level freshness fields after _recompute_conv_eval_stats so sorting & zone always match consec_miss & grade!
        if large_freshness:
            large_freshness.sort(key=_freshness_sort_key)
            for _fc in large_freshness[:12]:
                if not _fc.title:
                    _fc.title = self._resolve_conv_title(_fc.conversation_id)
            head_f = large_freshness[0]
            min_fresh_sec = head_f.freshness_remaining_sec
            min_fresh_conv = head_f.short_id
            min_fresh_title = head_f.title
            min_fresh_ctx = head_f.context_tokens
            min_fresh_invalid = head_f.freshness_invalid_reason
            min_fresh_window_sec = head_f.freshness_window_sec
            min_fresh_zone = head_f.freshness_zone
            min_fresh_rescue_sec = int(head_f.freshness_rescue_sec or FRESHNESS_RESCUE_WINDOW_SEC)
            min_fresh_expire_sec = int(head_f.freshness_expire_sec or 0)
            min_fresh_hit_prob = head_f.freshness_hit_prob_pct
            min_fresh_basis = head_f.freshness_basis
            expiring_soon_count = sum(
                1 for fc in large_freshness if fc.freshness_zone in ("invalid", "rescue", "warn")
            )

        eval_mains = [c for c in recent_active if not c.is_subagent]
        eval_subs = [c for c in recent_active if c.is_subagent]
        if is_historical_rating and hr_key == "30m" and (not is_custom_account_view):
            matched_anchor_convs = [c for c in convs if c.latest_timestamp >= eval_cutoff_ts]
            total_matched_main = max(len(eval_mains), sum(1 for c in matched_anchor_convs if not c.is_subagent))
            total_matched_sub = max(len(eval_subs), sum(1 for c in matched_anchor_convs if c.is_subagent))
            total_matched_conversations = max(len(matched_anchor_convs), total_matched_main + total_matched_sub)
        else:
            total_matched_main = max(matched_in_eff_range_main, len(eval_mains))
            total_matched_sub = max(matched_in_eff_range_sub, len(eval_subs))
            total_matched_conversations = max(matched_in_eff_range_total, total_matched_main + total_matched_sub)

        fallback_primary = eval_mains[0] if eval_mains else (recent_active[0] if recent_active else None)
        eval_primary = self._select_primary_conversation(recent_active, now, fallback_primary)
        active_model = eval_primary.model if eval_primary else "等待请求"
        primary_hit = eval_primary.latest_hit_rate if eval_primary else None
        primary_last_step = eval_primary.recent_steps[-1] if (eval_primary and eval_primary.recent_steps) else None
        primary_hit_cls = primary_last_step.classification if primary_last_step is not None else ""
        primary_hit_reason = eval_primary.latest_cache_reason if eval_primary else ""
        primary_hit_is_compact = bool(primary_last_step.is_compact) if primary_last_step is not None else False
        primary_hit_is_revert = bool(primary_last_step.is_revert) if primary_last_step is not None else False
        primary_tps = eval_primary.tps if eval_primary else None
        primary_ttft = eval_primary.ttft_sec if eval_primary else None
        primary_speed = eval_primary.speed_status if eval_primary else "unknown"
        primary_sustained_slow = bool(eval_primary.sustained_slow) if eval_primary else False
        primary_eff_tps_th = (
            float(eval_primary.effective_slow_tps_th)
            if eval_primary is not None
            else float(self.config["slow_tps_threshold"])
        )
        primary_eff_ttft_th = (
            float(eval_primary.effective_slow_ttft_th)
            if eval_primary is not None
            else float(self.config["slow_ttft_threshold_sec"])
        )
        primary_media_ttft_exempted = bool(eval_primary.media_ttft_exempted) if eval_primary else False
        primary_large_ctx_allow = float(eval_primary.large_ctx_ttft_allowance_sec) if eval_primary else 0.0
        primary_conversation_id = eval_primary.conversation_id if eval_primary is not None else ""
        primary_hit_avg10 = eval_primary.hit_avg10 if eval_primary is not None else None
        primary_hit_avg10_n = int(eval_primary.hit_avg10_n) if eval_primary is not None else 0
        primary_tps_avg10_n = int(eval_primary.tps_avg10_n) if eval_primary is not None else 0
        primary_tps_spread_pct = eval_primary.tps_spread_pct if eval_primary is not None else None
        primary_tps_regime_shift = bool(eval_primary.tps_regime_shift) if eval_primary is not None else False

        # Build read-only carryover previews for main windows active in the last 10m under a prior account
        # (strictly excluded from active_conversations, health rating, freshness, steps, and model_stats).
        carryover_convs: List[ConversationSummary] = []
        if carryover_candidates:
            carryover_candidates.sort(key=lambda item: item[0], reverse=True)
            seen_co: set[str] = set()
            for _lts, co_cid, co_raw, co_ue, co_sm in carryover_candidates:
                if co_cid in seen_co:
                    continue
                seen_co.add(co_cid)
                co_built = self._build_conversation_summary(
                    conv_id=co_cid,
                    raw_steps=co_raw,
                    has_user_explicit=co_ue,
                    has_subagent_marker=co_sm,
                    now=now,
                    switch_timestamps=switch_timestamps,
                    current_acct_since_ts=0.0,
                    account_filter_fn=None,
                    range_start_ts=0.0,
                    rule_change_timestamps=rule_timestamps,
                )
                if co_built is not None:
                    co_c = co_built[0]
                    self._enrich_conv_from_db(
                        co_c,
                        all_steps=co_built[1],
                        scoped_indices=co_built[2],
                        account_scoped=False,
                        eval_since_ts=0.0,
                        now=now,
                    )
                    co_c.is_carryover_preview = True
                    co_c.freshness_remaining_sec = None
                    co_c.freshness_invalid_reason = ""
                    co_c.freshness_zone = ""
                    carryover_convs.append(co_c)
                    if len(carryover_convs) >= 2:
                        break

        max_consec_miss, any_single_miss, severe_frequent_miss_conv, unstable_recovery_conv = (
            self._select_cache_health_signals(
                recent_active,
                now_ts=now,
                eval_cutoff_ts=eval_cutoff_ts,
                eval_end_ts=eval_end_ts,
                is_historical_rating=is_historical_rating,
                hr_key=hr_key,
                is_custom_account_view=is_custom_account_view,
                is_all_accounts_mixed=(raw_view == "__all__"),
            )
        )
        slow_targets = eval_mains[:2] if eval_mains else recent_active[:2]
        any_slow = any(c.sustained_slow for c in slow_targets)
        wasted_total = (
            sum(c.wasted_cold_tokens for c in recent_active)
            if hr_key == "30m"
            else sum(
                c.scoped_wasted_cold_tokens if c.scoped_wasted_cold_tokens > 0 else c.wasted_cold_tokens
                for c in recent_active
            )
        )
        max_abnormal_r10 = max((c.abnormal_in_recent10 for c in recent_active), default=0)
        ratios = [c.recent10_hit_ratio for c in recent_active if c.cacheable_in_recent10 >= 2 and c.recent10_hit_ratio is not None]
        worst_hit_ratio = min(ratios) if ratios else None

        proxy_acct_since = current_acct_since_ts if (hr_key == "30m" and not is_historical_rating and not is_custom_account_view) else 0.0
        annotated_notable = self._annotate_log_events_with_conversations(notable_events, top_convs)
        annotated_notable = self._annotate_proxy_outage_timeouts(
            annotated_notable,
            account_filter_fn=acct_filter_fn,
            account_since_ts=proxy_acct_since,
        )
        recent_retry_evs = self._log_tailer.get_category_events(
            now,
            self.config["log_sliding_window_min"],
            "retry",
            account_filter_fn=acct_filter_fn,
            range_start_ts=eval_cutoff_ts,
            range_end_ts=eval_end_ts,
            limit=12,
        )
        recent_events_by_cat: Dict[str, List[LogEvent]] = {
            "503": [ev for ev in annotated_notable if ev.category == "503"][-12:],
            "timeout": [ev for ev in annotated_notable if ev.category == "timeout"][-12:],
            "403": [ev for ev in annotated_notable if ev.category == "403"][-12:],
            "retry": list(recent_retry_evs[-12:]),
        }
        heavy_media_timeout_count = sum(
            1 for ev in annotated_notable if ev.category == "timeout" and ev.is_heavy_media_timeout
        )
        proxy_outage_timeout_count = sum(
            1
            for ev in annotated_notable
            if ev.category == "timeout" and ev.is_proxy_outage_timeout and not ev.is_heavy_media_timeout
        )
        non_server_timeout_count = sum(
            1
            for ev in annotated_notable
            if ev.category == "timeout"
            and (not ev.is_heavy_media_timeout)
            and (not ev.is_proxy_outage_timeout)
            and getattr(ev, "timeout_kind", "inference_server") != "inference_server"
        )
        recent_verify_403 = sum(
            1
            for ev in annotated_notable
            if ev.category == "403" and getattr(ev, "is_verify_challenge_403", False)
        )
        last_verify_403_ts = max(
            (
                ev.timestamp
                for ev in annotated_notable
                if ev.category == "403" and getattr(ev, "is_verify_challenge_403", False)
            ),
            default=0.0,
        )
        post_verify_403_main_steps = 0
        if recent_log["403"] > 0 and recent_log["403"] == recent_verify_403 and last_verify_403_ts > 0.0:
            post_verify_403_main_steps = sum(
                1
                for c in recent_active
                if not c.is_subagent
                for s in (c._scoped_steps_all or c.recent_steps)
                if s.timestamp > last_verify_403_ts + 1.0
            )
        def _is_server_inf_timeout(ev: LogEvent) -> bool:
            return bool(
                ev.category == "timeout"
                and (not ev.is_heavy_media_timeout)
                and (not ev.is_proxy_outage_timeout)
                and getattr(ev, "timeout_kind", "inference_server") == "inference_server"
            )

        # Recompute last_t2_error_ts strictly excluding heavy-media, proxy-outage, unverified & network-disconnect timeouts!
        last_t2_error_ts = max(
            (
                ev.timestamp
                for ev in annotated_notable
                if ev.category == "503" or _is_server_inf_timeout(ev)
            ),
            default=0.0,
        )
        t2_affected_model = next(
            (
                ev.model
                for ev in reversed(annotated_notable)
                if (ev.category == "503" or _is_server_inf_timeout(ev)) and ev.model
            ),
            "",
        )
        notable_events = annotated_notable[-3:]
        latest_server_timeout_ev = next(
            (ev for ev in reversed(annotated_notable) if _is_server_inf_timeout(ev)),
            None,
        )
        latest_heavy_timeout_ev = next(
            (ev for ev in reversed(annotated_notable) if ev.category == "timeout" and ev.is_heavy_media_timeout),
            None,
        )
        latest_proxy_timeout_ev = next(
            (
                ev
                for ev in reversed(annotated_notable)
                if ev.category == "timeout" and ev.is_proxy_outage_timeout and not ev.is_heavy_media_timeout
            ),
            None,
        )
        latest_timeout_summary = latest_server_timeout_ev.summary if latest_server_timeout_ev is not None else ""
        latest_heavy_timeout_summary = latest_heavy_timeout_ev.summary if latest_heavy_timeout_ev is not None else ""
        latest_proxy_timeout_summary = latest_proxy_timeout_ev.summary if latest_proxy_timeout_ev is not None else ""

        slot_inv = self.read_slot_inventory(now_ts=now, include_items=False, force=False)

        model_stats = self._compute_recent_model_stats(
            recent_active=recent_active,
            cutoff_ts=eval_cutoff_ts,
            last_t2_error_ts=last_t2_error_ts,
            use_full_scoped=(hr_key != "30m"),
            enum_map=self._model_enum_map,
            slow_tps_th=float(self.config["slow_tps_threshold"]),
            slow_ttft_th=float(self.config["slow_ttft_threshold_sec"]),
        )

        eff_online = bool(self._account_cache.online or is_custom_account_view)
        is_live_30m = bool(
            (not is_historical_rating)
            and (not is_custom_account_view)
            and hr_key == "30m"
            and self._account_cache.online
        )

        # Identify primary cache-miss culprit conversation & whether stale historical T1 was downgraded to WARN
        cache_culprit_conv: Optional[ConversationSummary] = None
        if max_consec_miss >= T1_CONSEC_MISS_THRESHOLD:
            consec_cands = [c for c in recent_active if c.consec_miss == max_consec_miss]
            if consec_cands:
                consec_cands.sort(key=lambda c: (0 if not c.is_subagent else 1, -c.latest_timestamp))
                cache_culprit_conv = consec_cands[0]
        elif severe_frequent_miss_conv is not None:
            cache_culprit_conv = severe_frequent_miss_conv
        elif max_consec_miss >= 2:
            consec_cands = [c for c in recent_active if c.consec_miss == max_consec_miss]
            if consec_cands:
                consec_cands.sort(key=lambda c: (0 if not c.is_subagent else 1, -c.latest_timestamp))
                cache_culprit_conv = consec_cands[0]
        elif any_single_miss:
            sm_cands = [c for c in recent_active if c.single_miss]
            if sm_cands:
                if is_live_30m:
                    fresh_sm = [
                        c for c in sm_cands
                        if c.last_abnormal_ts <= 0.0 or (eval_end_ts - c.last_abnormal_ts) < 600.0
                    ]
                    if fresh_sm:
                        sm_cands = fresh_sm
                sm_cands.sort(key=lambda c: (0 if not c.is_subagent else 1, -c.latest_timestamp))
                cache_culprit_conv = sm_cands[0]
        elif unstable_recovery_conv is not None:
            cache_culprit_conv = unstable_recovery_conv
        cache_culprit_summary = self._format_cache_culprit_summary(cache_culprit_conv)
        downgraded_stale_t1 = bool(
            is_historical_rating
            and hr_key == "7d"
            and (raw_view != "__all__")
            and severe_frequent_miss_conv is None
            and unstable_recovery_conv is not None
            and unstable_recovery_conv.consec_miss == 0
            and unstable_recovery_conv.abnormal_in_recent10 >= 4
            and unstable_recovery_conv.cacheable_in_recent10 >= 4
            and (
                unstable_recovery_conv.recent10_hit_ratio is not None
                and unstable_recovery_conv.recent10_hit_ratio < 0.5
            )
        )

        # Module 3: Account- & range-isolated proxy outage burst detection (strictly silent on IDLE & historical views)
        proxy_outage_recent = 0
        proxy_outage_active = False
        proxy_outage_note = ""
        if eff_online:
            outage_cnt, _outage_s, outage_e, _outage_b, outage_kind = self._log_tailer.get_proxy_outage_detail(
                now,
                self.config["log_sliding_window_min"],
                account_filter_fn=acct_filter_fn,
                range_start_ts=eval_cutoff_ts,
                range_end_ts=eval_end_ts,
            )
            non_light_mains_outage = [
                c for c in recent_active
                if (not c.is_subagent) and (not _is_light_immune_model(c.model_raw or c.model))
            ]
            outage_recov_convs = (
                non_light_mains_outage if non_light_mains_outage else [c for c in recent_active if not c.is_subagent]
            )
            if outage_cnt > 0 and outage_e > 0.0:
                hm_outage = datetime.datetime.fromtimestamp(outage_e).strftime("%H:%M")
                is_tls_kind = outage_kind in ("tls_5m", "tls_60s")
                outage_brief = (
                    f"{outage_cnt}次跨接口TLS超时" if is_tls_kind else f"{outage_cnt}次跨接口断连"
                )
                outage_span = "5m内" if outage_kind == "tls_5m" else "60s内"
                if is_live_30m:
                    age_since_outage = now - outage_e
                    if age_since_outage <= 15.0 * 60.0:
                        post_outage_steps = sum(
                            1
                            for c in outage_recov_convs
                            for s in c._scoped_steps_all
                            if s.timestamp > outage_e + 1.0
                        )
                        if age_since_outage >= 300.0 and post_outage_steps >= 6:
                            proxy_outage_active = False
                            proxy_outage_recent = 0
                            proxy_outage_note = f"前序代理断流 ({hm_outage} {outage_brief}) 已平复"
                        else:
                            proxy_outage_active = True
                            proxy_outage_recent = outage_cnt
                            proxy_outage_note = f"代理线路疑似断流 ({hm_outage} {outage_span} {outage_brief}，非服务端限流)"
                else:
                    # Historical views NEVER escalate WARN for transient proxy blips; keep note read-only
                    proxy_outage_recent = outage_cnt
                    proxy_outage_note = f"{hm_outage} 曾发生 {outage_brief}"

        proxy_outage_timeout_active_count = 0
        if eff_online and proxy_outage_timeout_count > 0 and is_live_30m:
            pto_settled = False
            if (not proxy_outage_active) and latest_proxy_timeout_ev is not None:
                age_since_pto = now - latest_proxy_timeout_ev.timestamp
                if age_since_pto >= 300.0:
                    post_pto_steps = sum(
                        1
                        for c in outage_recov_convs
                        for s in c._scoped_steps_all
                        if s.timestamp > latest_proxy_timeout_ev.timestamp + 1.0
                    )
                    if post_pto_steps >= 6:
                        pto_settled = True
                        if not proxy_outage_note:
                            proxy_outage_note = f"前序代理抖动流超时 ({proxy_outage_timeout_count}次) 已平复"
            if not pto_settled:
                proxy_outage_timeout_active_count = proxy_outage_timeout_count

        # Module 5: Next-generation adaptive sliding-window daily step protection limits (v7.3.0)
        today_str = datetime.datetime.fromtimestamp(now).strftime("%Y-%m-%d")
        base_steps_warn = int(self.config["daily_steps_warn"])
        base_steps_alert = int(self.config["daily_steps_alert"])
        eff_steps_warn = base_steps_warn
        eff_steps_alert = base_steps_alert
        steps_limit_mode = "default"
        steps_limit_note = "初始建议值"
        acct_hist_safe_peak = 0
        steps_detail_lines: Tuple[str, ...] = ()
        steps_peer_prior_peak = 0
        steps_peer_weight_pct = 0
        steps_effective_weighted_24h = rolling_24h_steps
        steps_gemini_24h = steps_gemini_24h_live
        steps_3p_24h = steps_3p_24h_live
        steps_pool_24h = steps_3p_24h if active_family == "3p" else steps_gemini_24h
        steps_quota_headroom: Optional[int] = None
        steps_soft_over_limit = False
        steps_low_quota_tightened = False
        steps_high_deg_capped = False
        steps_high_deg_ref_steps = 0
        account_tier_norm = ""
        steps_capacity_envelope = 0
        steps_adaptive_basis = "default"
        steps_throttle_belief_pct = 0
        steps_ignored_deg_events = 0
        steps_refuted_deg_events = 0
        steps_rate_limited_hold = False
        steps_anchor_alert = 0
        anchor_prev_v3: Optional[Tuple[int, float]] = (
            self._ledger.get_adaptive_anchor(resolved_account)
            if (resolved_account and hasattr(self._ledger, "get_adaptive_anchor"))
            else None
        )

        def _is_isolated_t1_in_convs(culprit_cid: str, t1_ts_val: float) -> bool:
            """Causal window [t1_ts-120s, t1_ts+600s] check: another main conv has >=1 hit >= t1_ts & (>=10 hits or >=80%)."""
            lo_w = t1_ts_val - 120.0
            hi_w = t1_ts_val + 600.0
            other_hits = 0
            other_hits_after = 0
            other_abns = 0
            for c_other in convs:
                if c_other.is_subagent or c_other.conversation_id == culprit_cid:
                    continue
                src_st = c_other._scoped_steps_all or c_other.recent_steps
                for st_o in src_st:
                    if lo_w <= st_o.timestamp <= hi_w:
                        if st_o.classification == "hit":
                            other_hits += 1
                            if st_o.timestamp >= t1_ts_val:
                                other_hits_after += 1
                        elif st_o.classification == "abnormal_miss":
                            other_abns += 1
            if other_hits_after < 1:
                return False
            return bool(other_hits >= 10 or (other_hits / float(other_hits + other_abns)) >= 0.80)

        hist_days: List[Dict[str, Any]] = []
        recent_recov_steps = 0
        own_hourly_v2: Dict[int, Dict[str, Any]] = {}
        peer_hourly_v2: Dict[str, Dict[int, Dict[str, Any]]] = {}
        peer_tiers_v2: Dict[str, str] = {}
        live_quota_for_v2: Tuple[Optional[float], Optional[float], Optional[float], bool] = (None, None, None, False)
        adaptive_v2_fn = _get_compute_adaptive_steps_v2()

        if resolved_account:
            is_live_resolved_acct = bool(
                self._account_cache.online
                and self._account_cache.short_label
                and self._account_cache.short_label.lower() == resolved_account.lower()
            )
            if is_live_resolved_acct and self._account_cache.tier:
                account_tier_norm = _normalize_tier_norm(self._account_cache.tier)
            elif hasattr(self._ledger, "get_account_tier"):
                account_tier_norm = self._ledger.get_account_tier(resolved_account)
            acct_deg_min = _tier_deg_min(account_tier_norm)

            hist_days = self._get_account_completed_daily_history(
                account_label=resolved_account,
                now=now,
                today_start=today_start,
                today_str=today_str,
                timeline=timeline,
                fallback_label=cur_acct_label,
            )
            merged_acct_hourly = self._merge_account_hourly_buckets(
                self._ledger.get_account_hourly_buckets(resolved_account),
                self._hist_hourly_buckets_cache.get(resolved_account.lower(), {}),
                deg_min=acct_deg_min,
            )
            own_hourly_v2 = {hk: dict(rec) for hk, rec in merged_acct_hourly.items()}
            live_cur_h = int(now // 3600)
            live_left_h = int(rolling_24h_cutoff // 3600)
            for hk_live, cnt_live in account_24h_utc_buckets.items():
                if cnt_live <= 0:
                    continue
                if hk_live <= live_left_h and hk_live in own_hourly_v2 and int(own_hourly_v2[hk_live].get("steps", 0) or 0) >= cnt_live:
                    continue
                m_arr = account_24h_utc_meta.get(hk_live)
                lm = m_arr[0] if m_arr else 0
                lsub = m_arr[1] if m_arr else 0
                llt = m_arr[2] if m_arr else 0
                lp3 = m_arr[3] if m_arr else 0
                luc = int(round(m_arr[4] / 1000.0)) if m_arr else 0
                prev_r = own_hourly_v2.get(hk_live)
                if prev_r is None:
                    own_hourly_v2[hk_live] = {
                        "steps": cnt_live,
                        "degraded": False,
                        "degraded_24h_at": None,
                        "dk": "",
                        "m": lm,
                        "sub": lsub,
                        "lt": min(cnt_live, llt),
                        "p3": min(cnt_live, lp3),
                        "uc": luc,
                        "src": 0,
                    }
                else:
                    merged_s = max(int(prev_r.get("steps", 0) or 0), cnt_live)
                    own_hourly_v2[hk_live] = {
                        "steps": merged_s,
                        "degraded": bool(prev_r.get("degraded", False)),
                        "degraded_24h_at": prev_r.get("degraded_24h_at"),
                        "dk": str(prev_r.get("dk", "") or ""),
                        "m": max(int(prev_r.get("m", 0) or 0), lm),
                        "sub": max(int(prev_r.get("sub", 0) or 0), lsub),
                        "lt": min(merged_s, max(int(prev_r.get("lt", 0) or 0), llt)),
                        "p3": min(merged_s, max(int(prev_r.get("p3", 0) or 0), lp3)),
                        "uc": max(int(prev_r.get("uc", 0) or 0), luc),
                        "src": int(prev_r.get("src", 0) or 0),
                    }

            # Reflect today's live T1 degradations with [t1_ts-120s, t1_ts+600s] causal t1_single vs t1_multi classification
            live_t1_by_hk: Dict[int, List[Tuple[str, float]]] = {}
            for c_live in convs:
                steps_live = c_live._scoped_steps_all or c_live.recent_steps
                consec_abn = 0
                for st_live in steps_live:
                    if st_live.classification == "abnormal_miss":
                        consec_abn += 1
                        if consec_abn >= T1_CONSEC_MISS_THRESHOLD and st_live.timestamp >= today_start:
                            live_t1_by_hk.setdefault(int(st_live.timestamp // 3600), []).append(
                                (c_live.conversation_id, st_live.timestamp)
                            )
                    elif st_live.classification == "hit":
                        consec_abn = 0
                if c_live is severe_frequent_miss_conv and c_live.last_abnormal_ts >= today_start:
                    live_t1_by_hk.setdefault(int(c_live.last_abnormal_ts // 3600), []).append(
                        (c_live.conversation_id, c_live.last_abnormal_ts)
                    )

            for deg_hk, t1_items in live_t1_by_hk.items():
                distinct_cids = {cid_i for cid_i, _ in t1_items}
                is_single_t1 = (
                    len(distinct_cids) == 1
                    and _is_isolated_t1_in_convs(next(iter(distinct_cids)), max(ts_i for _, ts_i in t1_items))
                )
                prev_r = own_hourly_v2.get(deg_hk)
                steps_for_hk = max(
                    int(prev_r.get("steps", 0) or 0) if prev_r else 0,
                    int(account_24h_utc_buckets.get(deg_hk, 0) or 0),
                )
                if steps_for_hk <= 0:
                    continue
                prev_deg = bool(prev_r.get("degraded", False)) if prev_r else False
                prev_dk = str(prev_r.get("dk", "") or "") if prev_r else ""
                if is_single_t1:
                    new_deg_v = prev_deg
                    if new_deg_v:
                        # Never let t1_single whitewash an existing account-wide degradation in the same hour
                        new_dk_v = "" if prev_dk.strip().lower() == "t1_single" else prev_dk
                    else:
                        new_dk_v = _pick_more_severe_deg_kind(prev_dk, "t1_single")
                else:
                    new_deg_v = True
                    new_dk_v = _pick_more_severe_deg_kind(prev_dk, "t1_multi")
                own_hourly_v2[deg_hk] = {
                    "steps": steps_for_hk,
                    "degraded": new_deg_v,
                    "degraded_24h_at": prev_r.get("degraded_24h_at") if (prev_r and new_deg_v) else None,
                    "dk": new_dk_v,
                    "m": int(prev_r.get("m", 0) or 0) if prev_r else 0,
                    "sub": int(prev_r.get("sub", 0) or 0) if prev_r else 0,
                    "lt": int(prev_r.get("lt", 0) or 0) if prev_r else 0,
                    "p3": int(prev_r.get("p3", 0) or 0) if prev_r else 0,
                    "uc": int(prev_r.get("uc", 0) or 0) if prev_r else 0,
                    "src": int(prev_r.get("src", 0) or 0) if (prev_r and new_deg_v) else 0,
                }

            live_wk_burn_v2: Optional[float] = None
            if is_live_resolved_acct:
                live_quota_for_v2 = (
                    self._account_cache.five_hour_pct,
                    self._account_cache.weekly_pct,
                    self._account_cache.burn_pct_per_hour,
                    bool(self._account_cache.will_exhaust_before_reset),
                )
                act_p_obj = self._account_cache.pools.get(active_family)
                if act_p_obj is not None:
                    live_wk_burn_v2 = getattr(act_p_obj, "weekly_burn_pct_per_hour", None)

            if adaptive_v2_fn is not None:
                if hasattr(self._ledger, "get_all_account_tiers"):
                    peer_tiers_v2 = self._ledger.get_all_account_tiers()
                if account_tier_norm:
                    peer_tiers_v2[resolved_account] = account_tier_norm
                peer_tiers_low = {k.lower(): v for k, v in peer_tiers_v2.items()}
                if hasattr(self._ledger, "get_all_hourly_step_buckets"):
                    peer_hourly_v2 = self._ledger.get_all_hourly_step_buckets()
                for scan_acct_low, scan_hmap in self._hist_hourly_buckets_cache.items():
                    if not scan_hmap:
                        continue
                    match_k = next((k for k in peer_hourly_v2 if k.lower() == scan_acct_low), None)
                    if match_k is None:
                        peer_hourly_v2[scan_acct_low] = {hk: dict(v) for hk, v in scan_hmap.items()}
                    else:
                        p_dm = _tier_deg_min(peer_tiers_low.get(scan_acct_low, ""))
                        peer_hourly_v2[match_k] = self._merge_account_hourly_buckets(
                            peer_hourly_v2[match_k], scan_hmap, deg_min=p_dm
                        )

                def _apply_adaptive_v2(grade_hint: str) -> None:
                    nonlocal eff_steps_warn, eff_steps_alert, steps_limit_mode, steps_limit_note
                    nonlocal acct_hist_safe_peak, steps_detail_lines, steps_peer_prior_peak
                    nonlocal steps_peer_weight_pct, steps_effective_weighted_24h
                    nonlocal steps_pool_24h, steps_gemini_24h, steps_3p_24h
                    nonlocal steps_quota_headroom, steps_soft_over_limit, steps_low_quota_tightened
                    nonlocal steps_high_deg_capped, steps_high_deg_ref_steps
                    nonlocal steps_capacity_envelope, steps_adaptive_basis, steps_throttle_belief_pct
                    nonlocal steps_ignored_deg_events, steps_refuted_deg_events, steps_rate_limited_hold
                    nonlocal steps_anchor_alert
                    res_v2 = adaptive_v2_fn(
                        base_steps_warn,
                        base_steps_alert,
                        own_hourly_v2,
                        now_ts=now,
                        account_tier=account_tier_norm,
                        pool_family=active_family,
                        peer_hourly_by_account=peer_hourly_v2,
                        peer_tiers=peer_tiers_v2,
                        account_label=resolved_account,
                        live_grade=grade_hint,
                        live_24h_raw_steps=rolling_24h_steps,
                        live_5h_pct=live_quota_for_v2[0],
                        live_weekly_pct=live_quota_for_v2[1],
                        burn_pct_per_hour=live_quota_for_v2[2],
                        weekly_burn_pct_per_hour=live_wk_burn_v2,
                        will_exhaust_before_reset=live_quota_for_v2[3],
                        last_1h_steps=last_1h_steps,
                        a_prev=(anchor_prev_v3[0] if anchor_prev_v3 else None),
                        a_prev_ts=(anchor_prev_v3[1] if anchor_prev_v3 else None),
                    )
                    eff_steps_warn = res_v2.warn_limit
                    eff_steps_alert = res_v2.alert_limit
                    steps_limit_mode = res_v2.mode
                    steps_limit_note = res_v2.note
                    acct_hist_safe_peak = res_v2.hist_safe_peak
                    steps_detail_lines = tuple(res_v2.detail_lines)
                    steps_peer_prior_peak = res_v2.peer_prior_peak
                    steps_peer_weight_pct = res_v2.peer_weight_pct
                    steps_effective_weighted_24h = (
                        res_v2.effective_weighted_steps if res_v2.effective_weighted_steps > 0 else rolling_24h_steps
                    )
                    # Keep pool breakdown strictly aligned with rolling_24h_steps basis (fallback to ledger bucket sum only when live == 0)
                    if (steps_gemini_24h_live + steps_3p_24h_live) > 0 or rolling_24h_steps > 0:
                        steps_gemini_24h = steps_gemini_24h_live
                        steps_3p_24h = steps_3p_24h_live
                    else:
                        steps_gemini_24h = int(getattr(res_v2, "gemini_24h_steps", 0) or 0)
                        steps_3p_24h = int(getattr(res_v2, "third_party_24h_steps", 0) or 0)
                    steps_pool_24h = steps_3p_24h if active_family == "3p" else steps_gemini_24h
                    steps_quota_headroom = res_v2.quota_headroom_steps
                    steps_soft_over_limit = bool(res_v2.soft_over_limit)
                    steps_low_quota_tightened = bool(res_v2.low_quota_tightened)
                    steps_high_deg_capped = bool(getattr(res_v2, "high_deg_capped", False))
                    steps_high_deg_ref_steps = int(getattr(res_v2, "high_deg_ref_steps", 0) or 0)
                    steps_capacity_envelope = int(getattr(res_v2, "capacity_envelope", 0) or 0)
                    steps_adaptive_basis = str(getattr(res_v2, "adaptive_basis", "default") or "default")
                    steps_throttle_belief_pct = int(getattr(res_v2, "throttle_belief_pct", 0) or 0)
                    steps_ignored_deg_events = int(getattr(res_v2, "ignored_deg_events", 0) or 0)
                    steps_refuted_deg_events = int(getattr(res_v2, "refuted_deg_events", 0) or 0)
                    steps_rate_limited_hold = bool(getattr(res_v2, "rate_limited_hold", False))
                    steps_anchor_alert = int(getattr(res_v2, "anchor_alert", 0) or 0)

                _apply_adaptive_v2("T0")
                # v3: never fall back to legacy daily_step_profiles (their degraded_at values carry pre-v3
                # false T2 pollution); without hourly buckets v3 keeps the configured base line.
            else:
                recent_recov_steps = self._compute_recent_unsettled_recovery_steps(own_hourly_v2, now)
                (
                    eff_steps_warn,
                    eff_steps_alert,
                    steps_limit_mode,
                    steps_limit_note,
                    acct_hist_safe_peak,
                ) = compute_adaptive_daily_steps_limits(
                    base_steps_warn,
                    base_steps_alert,
                    hist_days,
                    recent_recovery_steps=recent_recov_steps,
                )

        hub_pid_alive_val = bool(self._account_cache.online or self._any_hub_pid_alive)
        level, grade, headline, sub_headline, t2_recovery_note = self._evaluate_health(
            active_model=active_model,
            recent_log=recent_log,
            today_log=today_log,
            max_consec_miss=max_consec_miss,
            any_single_miss=any_single_miss,
            any_slow=any_slow,
            today_steps=today_steps,
            primary=eval_primary,
            is_online=eff_online,
            has_live_transcript=(has_any_live_transcript if hr_key == "30m" else False),
            severe_frequent_miss_conv=severe_frequent_miss_conv,
            unstable_recovery_conv=unstable_recovery_conv,
            model_stats=model_stats,
            last_t2_error_ts=last_t2_error_ts,
            now_ts=eval_end_ts,
            switched_acct_label=resolved_account if (resolved_account and not is_custom_account_view and current_acct_since_ts > 0.0) else "",
            custom_empty_acct=resolved_account if is_custom_account_view else "",
            is_historical=is_historical_rating,
            historical_tag=historical_tag,
            history_range_label=hr_label,
            prior_hist_warning=prior_hist_warning,
            latest_timeout_summary=latest_timeout_summary,
            heavy_media_timeout_count=heavy_media_timeout_count,
            latest_heavy_timeout_summary=latest_heavy_timeout_summary,
            proxy_outage_timeout_count=proxy_outage_timeout_count,
            proxy_outage_timeout_active_count=proxy_outage_timeout_active_count,
            latest_proxy_timeout_summary=latest_proxy_timeout_summary,
            proxy_outage_active=proxy_outage_active,
            proxy_outage_note=proxy_outage_note,
            daily_steps_warn_override=eff_steps_warn,
            daily_steps_alert_override=eff_steps_alert,
            rolling_24h_steps=rolling_24h_steps,
            hub_pid_alive=hub_pid_alive_val,
            cache_culprit_summary=cache_culprit_summary,
            downgraded_stale_t1=downgraded_stale_t1,
            t2_affected_model=t2_affected_model,
            recent_verify_403=recent_verify_403,
            post_verify_403_main_steps=post_verify_403_main_steps,
            non_server_timeout_count=non_server_timeout_count,
        )

        # Lock adaptive thresholds against live non-T0 grades (T1/T2/T3 forbids relaxation/unban; non-T0 clears soft_over_limit)
        if (
            resolved_account
            and (not is_historical_rating)
            and (not is_custom_account_view)
            and grade != "T0"
        ):
            if adaptive_v2_fn is not None:
                _apply_adaptive_v2(grade)
            elif grade in ("T1", "T2", "T3") and recent_recov_steps > 0:
                (
                    eff_steps_warn,
                    eff_steps_alert,
                    steps_limit_mode,
                    steps_limit_note,
                    acct_hist_safe_peak,
                ) = compute_adaptive_daily_steps_limits(
                    base_steps_warn,
                    base_steps_alert,
                    hist_days,
                    recent_recovery_steps=0,
                )

        # Persist the v3 anchor (never while the daily anti-drop floor is holding the line up)
        if (
            resolved_account
            and adaptive_v2_fn is not None
            and is_live_30m
            and steps_anchor_alert > 0
            and (not steps_rate_limited_hold)
            and hasattr(self._ledger, "set_adaptive_anchor")
        ):
            self._ledger.set_adaptive_anchor(resolved_account, steps_anchor_alert, now)

        # Ensure IDLE offline state never leaks stale log/outage/T2 error fields
        if grade == "IDLE" and not is_custom_account_view:
            recent_log = {"503": 0, "timeout": 0, "403": 0, "retry": 0}
            notable_events = []
            annotated_notable = []
            recent_events_by_cat = {"503": [], "timeout": [], "403": [], "retry": []}
            heavy_media_timeout_count = 0
            proxy_outage_timeout_count = 0
            last_t2_error_ts = 0.0
            t2_recovery_note = ""
            proxy_outage_recent = 0
            proxy_outage_note = ""
            cache_culprit_summary = ""

        # Throttled privacy-safe persistence of verified healthy / degraded step capacity (never in read_only!)
        if is_live_30m and resolved_account and (not self.read_only):
            # Resolve true degradation timestamp once for both hourly buckets and daily compatibility profile (never fall back to blind `now`!)
            is_deg_grade = grade in ("T1", "T2", "T3")
            deg_ts = 0.0
            t1_culprit_convs: List[ConversationSummary] = []
            if is_deg_grade:
                if grade == "T1":
                    t1_culprit_convs = [
                        c
                        for c in recent_active
                        if c.last_abnormal_ts > 0.0
                        and (c.consec_miss >= T1_CONSEC_MISS_THRESHOLD or c is severe_frequent_miss_conv)
                    ]
                    t1_ts = max((c.last_abnormal_ts for c in t1_culprit_convs), default=0.0)
                    if t1_ts > 0.0:
                        deg_ts = t1_ts
                elif grade == "T2" and last_t2_error_ts > 0.0:
                    deg_ts = last_t2_error_ts
                elif grade == "T3":
                    t3_ts = max((ev.timestamp for ev in annotated_notable if ev.category == "403"), default=0.0)
                    if t3_ts > 0.0:
                        deg_ts = t3_ts

            is_live_t1_isolated_single = False
            # Ledger gate (1:1 with Rust engine.rs):
            # - Verified >=2 inference HTTP 503 immediately enters ledger (deg_src=1, deg_ts=last_verified_503_ts)
            # - Pure Stage-1 conversation-bound inference timeouts >=2 require >=120s unrecovered & no fast non-light main step (deg_src=2)
            ledger_confirmed = True
            deg_src_code = 0
            if grade == "T2":
                verified_503_evs = [
                    ev for ev in annotated_notable
                    if ev.category == "503" and getattr(ev, "is_verified_inference_503", True)
                ]
                stage1_to_evs = [
                    ev for ev in annotated_notable
                    if _is_server_inf_timeout(ev) and getattr(ev, "is_stage1_bound", False)
                ]
                post_t2_main_ok = any(
                    (not _is_light_immune_model(m.model)) and int(getattr(m, "main_fast_healthy_post_steps", 0) or 0) >= 1
                    for m in model_stats
                )
                if len(verified_503_evs) >= 2:
                    ledger_confirmed = True
                    deg_src_code = 1
                    deg_ts = max(ev.timestamp for ev in verified_503_evs)
                elif len(stage1_to_evs) >= 2:
                    last_s1_to_ts = max(ev.timestamp for ev in stage1_to_evs)
                    if last_s1_to_ts > 0.0 and (now - last_s1_to_ts) >= 120.0 and (not post_t2_main_ok):
                        ledger_confirmed = True
                        deg_src_code = 2
                        deg_ts = last_s1_to_ts
                    else:
                        ledger_confirmed = False
                        deg_src_code = 0
                else:
                    ledger_confirmed = False
                    deg_src_code = 0
            elif grade == "T3":
                deg_src_code = 1
            if grade == "T1" and deg_ts > 0.0:
                deg_h_chk = int(deg_ts // 3600)
                same_hour_t1_cids = {
                    c.conversation_id
                    for c in t1_culprit_convs
                    if int(c.last_abnormal_ts // 3600) == deg_h_chk
                }
                # Also check all convs in the same hour for any second T1 culprit
                for c_chk in convs:
                    if c_chk.conversation_id in same_hour_t1_cids:
                        continue
                    steps_chk = c_chk._scoped_steps_all or c_chk.recent_steps
                    ca = 0
                    for st_chk in steps_chk:
                        if st_chk.classification == "abnormal_miss":
                            ca += 1
                            if ca >= T1_CONSEC_MISS_THRESHOLD and int(st_chk.timestamp // 3600) == deg_h_chk:
                                same_hour_t1_cids.add(c_chk.conversation_id)
                                break
                        elif st_chk.classification == "hit":
                            ca = 0
                if len(same_hour_t1_cids) == 1:
                    is_live_t1_isolated_single = _is_isolated_t1_in_convs(next(iter(same_hour_t1_cids)), deg_ts)

            # Skip the partially elapsed left-edge hour bucket so we never truncate a prior full hour
            left_edge_h = int(rolling_24h_cutoff // 3600)
            persist_buckets = {hk: cnt for hk, cnt in account_24h_utc_buckets.items() if hk > left_edge_h and cnt > 0}
            degraded_hours: Optional[Dict[int, Optional[int]]] = None
            degraded_kinds: Optional[Dict[int, str]] = None
            degraded_srcs: Optional[Dict[int, int]] = None
            target_deg_h: Optional[int] = None
            if is_deg_grade and deg_ts > 0.0:
                deg_h = int(deg_ts // 3600)
                if grade == "T1":
                    if account_24h_utc_buckets.get(deg_h, 0) > 0:
                        target_deg_h = deg_h
                elif rolling_24h_steps > 0:
                    # Decouple target hour anchoring from the 120s frozen_at freshness threshold so delayed restarts (>120s)
                    # still persist degraded=True (with frozen_at=None) and daily_step_profiles.degraded_at!
                    if account_24h_utc_buckets.get(deg_h, 0) > 0:
                        target_deg_h = deg_h
                    elif account_24h_utc_buckets.get(deg_h - 1, 0) > 0:
                        # Anchor top-of-hour / cross-midnight 0-step T2/T3 bursts ONLY to the immediately
                        # preceding hour (deg_h - 1) when an active step occurred within the live window (+5m grace);
                        # NEVER retroactively blame a clean bucket from an idle period (e.g. 2h or 14h earlier)!
                        last_step_before_deg = 0.0
                        for c_st in convs:
                            for st_item in reversed(c_st._scoped_steps_all or c_st.recent_steps):
                                if st_item.timestamp <= deg_ts + 5.0:
                                    if st_item.timestamp > last_step_before_deg:
                                        last_step_before_deg = st_item.timestamp
                                    break
                        prev_hour_grace_sec = max(win_sec + 300.0, 2100.0)
                        if (
                            last_step_before_deg > 0.0
                            and int(last_step_before_deg // 3600) == (deg_h - 1)
                            and (deg_ts - last_step_before_deg) <= prev_hour_grace_sec
                        ):
                            target_deg_h = deg_h - 1

            if today_steps > 0:
                # Never attribute a prior-day lingering degradation, isolated t1_single, or idle-period unanchored T2 to today's daily profile!
                is_today_degraded = (
                    is_deg_grade
                    and ledger_confirmed
                    and (not is_live_t1_isolated_single)
                    and (deg_ts > 0.0)
                    and (deg_ts >= today_start)
                    and (grade == "T3" or target_deg_h is not None)
                )
                self._ledger.record_daily_step_profile(
                    short_label=resolved_account,
                    date_str=today_str,
                    today_steps=today_steps,
                    is_healthy=(grade == "T0"),
                    is_degraded=is_today_degraded,
                )

            if is_deg_grade and deg_ts > 0.0 and target_deg_h is not None and ledger_confirmed:
                if target_deg_h not in persist_buckets and account_24h_utc_buckets.get(target_deg_h, 0) > 0:
                    persist_buckets[target_deg_h] = account_24h_utc_buckets[target_deg_h]
                if grade == "T1" and is_live_t1_isolated_single:
                    # Isolated single-conversation T1 persists cleanly as d=False, dk="t1_single"
                    degraded_hours = None
                    degraded_kinds = {target_deg_h: "t1_single"}
                else:
                    anchor_key = (resolved_account.lower(), int(round(deg_ts)))
                    if anchor_key in self._recorded_deg_anchors:
                        # Reuse frozen initial load for this exact degradation event (prevents write storms & load drift as old steps slide out!)
                        frozen_at = self._recorded_deg_anchors[anchor_key]
                        self._recorded_deg_anchors.move_to_end(anchor_key)
                    else:
                        # Only record live rolling_24h_steps when observed within 120s of the degradation event;
                        # for stale pre-restart degradations pass None so historical two-pointer scan restores exact load.
                        if abs(now - deg_ts) <= 120.0 and rolling_24h_steps > 0:
                            frozen_at = int(rolling_24h_steps)
                        else:
                            frozen_at = None
                        self._recorded_deg_anchors[anchor_key] = frozen_at
                        while len(self._recorded_deg_anchors) > 64:
                            self._recorded_deg_anchors.popitem(last=False)
                    degraded_hours = {target_deg_h: frozen_at}
                    dk_code = "t3" if grade == "T3" else ("t2" if grade == "T2" else "t1_multi")
                    degraded_kinds = {target_deg_h: dk_code}
                    if deg_src_code > 0:
                        degraded_srcs = {target_deg_h: deg_src_code}

            persist_meta: Dict[int, Dict[str, Any]] = {}
            for hk_p in persist_buckets:
                m_arr = account_24h_utc_meta.get(hk_p)
                if m_arr is not None:
                    persist_meta[hk_p] = {
                        "m": m_arr[0],
                        "sub": m_arr[1],
                        "lt": m_arr[2],
                        "p3": m_arr[3],
                        "uc": int(round(m_arr[4] / 1000.0)),
                    }
            if persist_buckets or degraded_hours or degraded_kinds:
                try:
                    self._ledger.record_hourly_step_buckets(
                        short_label=resolved_account,
                        hour_counts=persist_buckets,
                        degraded_hours=degraded_hours,
                        now_ts=now,
                        hour_meta=persist_meta or None,
                        degraded_kinds=degraded_kinds,
                        deg_min=_tier_deg_min(account_tier_norm),
                        degraded_srcs=degraded_srcs,
                    )
                except TypeError:
                    self._ledger.record_hourly_step_buckets(
                        short_label=resolved_account,
                        hour_counts=persist_buckets,
                        degraded_hours=degraded_hours,
                        now_ts=now,
                    )
            if self.brain_dir.is_dir() and hasattr(self._ledger, "merge_settled_history_buckets"):
                settled_end_h_p = int(math.floor((now - 86400.0) / 3600.0))
                self._ledger.merge_settled_history_buckets(
                    self._hist_hourly_buckets_cache,
                    settled_end_h_p,
                    now,
                )

        # Compute thread-safe current-24h degradation indicator inside engine lock for UI tooltip preview
        current_24h_has_degradation = grade in ("T1", "T2", "T3")
        if (not current_24h_has_degradation) and resolved_account:
            cur_min_h = int(rolling_24h_cutoff // 3600)
            hb = self._ledger.get_account_hourly_buckets(resolved_account)
            scan_hb = self._hist_hourly_buckets_cache.get(resolved_account.lower(), {})
            if any(
                hk >= cur_min_h and rec.get("degraded") and int(rec.get("steps", 0) or 0) > 0
                for hk, rec in hb.items()
            ) or any(
                hk >= cur_min_h and rec.get("degraded") and int(rec.get("steps", 0) or 0) > 0
                for hk, rec in scan_hb.items()
            ):
                current_24h_has_degradation = True
            else:
                today_prof = self._ledger.get_account_daily_profiles(resolved_account).get(today_str)
                if today_prof is not None and today_prof.get("degraded_at") is not None:
                    current_24h_has_degradation = True

        # Offline + custom/history lookup yielding no records -> offline_unknown (exit 2) rather than normal (exit 0)
        if grade == "WAIT" and not self._account_cache.online:
            pressure = "offline_unknown"
        else:
            pressure = compute_pressure(
                grade=grade,
                today_steps=today_steps,
                daily_steps_warn=eff_steps_warn,
                daily_steps_alert=eff_steps_alert,
                rolling_24h_steps=rolling_24h_steps,
            )

        alerts = self._collect_new_alerts(
            grade=grade,
            notable_events=annotated_notable,
            recent_active=recent_active,
            max_consec_miss=max_consec_miss,
            today_steps=today_steps,
            steps_scope_label=steps_scope_label,
            is_online=self._account_cache.online,
            severe_frequent_miss_conv=severe_frequent_miss_conv,
            slot_inventory=slot_inv,
            slots_only=bool(is_custom_account_view or hr_key != "30m" or is_historical_rating),
            daily_steps_alert_override=eff_steps_alert,
            rolling_24h_steps=rolling_24h_steps,
            now_ts=now,
        )

        primary_ttft_avg = eval_primary.ttft_avg_sec if eval_primary else None
        primary_ttft_max = eval_primary.ttft_max_sec if eval_primary else None
        primary_recent_ttfts = list(eval_primary.recent_ttfts) if eval_primary else []

        self._maybe_save_freshness_store(now)

        # Release temporary per-poll full step/gen lists before crossing thread boundary into UI snapshot
        for _c in convs:
            _c._scoped_steps_all = []
            _c._scoped_gens_all = []
        for _c in top_convs:
            _c._scoped_steps_all = []
            _c._scoped_gens_all = []
        for _c in carryover_convs:
            _c._scoped_steps_all = []
            _c._scoped_gens_all = []
        if target_conv is not None:
            target_conv._scoped_steps_all = []
            target_conv._scoped_gens_all = []

        return MonitorSnapshot(
            generated_at=now,
            level=level,
            grade=grade,
            headline=headline,
            sub_headline=sub_headline,
            active_model=active_model,
            primary_hit_rate=primary_hit,
            primary_hit_classification=primary_hit_cls,
            primary_tps=primary_tps,
            primary_ttft=primary_ttft,
            primary_speed_status=primary_speed,
            min_freshness_sec=min_fresh_sec,
            min_freshness_conv=min_fresh_conv,
            min_freshness_ctx=min_fresh_ctx,
            min_freshness_invalid_reason=min_fresh_invalid,
            today_steps=today_steps,
            daily_steps_warn=eff_steps_warn,
            daily_steps_alert=eff_steps_alert,
            active_conversations=recent_active,
            large_freshness_list=large_freshness[:12],
            recent_503=recent_log["503"],
            today_503=today_log["503"],
            recent_timeout=recent_log["timeout"],
            today_timeout=today_log["timeout"],
            recent_403=recent_log["403"],
            today_403=today_log["403"],
            recent_retry=recent_log["retry"],
            today_retry=today_log["retry"],
            recent_events=notable_events,
            wasted_cold_tokens_total=wasted_total,
            max_consec_miss=max_consec_miss,
            account=replace(
                self._account_cache,
                pools={pn: replace(pl) for pn, pl in self._account_cache.pools.items()},
            ),
            sliding_window_min=self.config["log_sliding_window_min"],
            freshness_window_sec=self.config["freshness_window_sec"],
            alerts=alerts,
            primary_ttft_avg=primary_ttft_avg,
            primary_ttft_max=primary_ttft_max,
            primary_recent_ttfts=primary_recent_ttfts,
            account_today_steps=account_today_steps,
            total_today_steps=total_today_steps,
            steps_scope_label=steps_scope_label,
            max_abnormal_recent10=max_abnormal_r10,
            worst_recent10_hit_ratio=worst_hit_ratio,
            pressure=pressure,
            main_today_steps=main_today_steps,
            subagent_today_steps=subagent_today_steps,
            total_main_today_steps=total_main_today_steps,
            total_subagent_today_steps=total_subagent_today_steps,
            last_1h_steps=last_1h_steps,
            peak_hour_steps_today=peak_hour_steps,
            peak_hour_label=peak_hour_label,
            target_conversation=target_conv,
            target_conversation_query=target_query,
            min_freshness_title=min_fresh_title,
            model_stats=model_stats,
            log_scope_label=log_scope_label,
            machine_today_503=machine_today_log["503"],
            machine_today_timeout=machine_today_log["timeout"],
            machine_today_403=machine_today_log["403"],
            machine_today_retry=machine_today_log["retry"],
            last_t2_error_ts=last_t2_error_ts,
            t2_recovery_note=t2_recovery_note,
            available_accounts=available_accounts,
            view_account=req_view,
            resolved_account=resolved_account,
            is_custom_account_view=is_custom_account_view,
            history_range=hr_key,
            history_range_label=hr_label,
            is_historical_rating=is_historical_rating,
            rating_anchor_ts=rating_anchor_ts,
            range_steps=range_steps,
            slot_inventory=slot_inv,
            is_host_idle_offline=bool(
                (not self._account_cache.online)
                and (not self._any_hub_pid_alive)
                and ((now - latest_host_transcript_ts) >= 15.0)
            ),
            primary_hit_reason=primary_hit_reason,
            carryover_conversations=carryover_convs,
            heavy_media_timeout_recent=heavy_media_timeout_count,
            proxy_outage_timeout_recent=proxy_outage_timeout_count,
            proxy_outage_recent=proxy_outage_recent,
            proxy_outage_note=proxy_outage_note,
            daily_steps_limit_mode=steps_limit_mode,
            daily_steps_limit_note=steps_limit_note,
            daily_steps_base_alert=base_steps_alert,
            account_hist_safe_peak=acct_hist_safe_peak,
            rolling_24h_steps=rolling_24h_steps,
            account_24h_steps=account_24h_steps,
            total_24h_steps=total_24h_steps,
            main_24h_steps=main_24h_steps,
            subagent_24h_steps=subagent_24h_steps,
            total_main_24h_steps=total_main_24h_steps,
            total_subagent_24h_steps=total_subagent_24h_steps,
            peak_hour_steps_24h=peak_hour_steps_24h,
            peak_hour_label_24h=peak_hour_label_24h,
            current_24h_has_degradation=current_24h_has_degradation,
            hub_pid_alive=hub_pid_alive_val,
            primary_hit_is_compact=primary_hit_is_compact,
            primary_hit_is_revert=primary_hit_is_revert,
            cache_culprit_summary=cache_culprit_summary,
            log_session_start_ts=self._log_tailer.get_session_start_ts(),
            min_freshness_window_sec=min_fresh_window_sec,
            min_freshness_zone=min_fresh_zone,
            expiring_soon_count=expiring_soon_count,
            recent_events_by_cat=recent_events_by_cat,
            total_matched_conversations=total_matched_conversations,
            total_matched_main=total_matched_main,
            total_matched_sub=total_matched_sub,
            primary_sustained_slow=primary_sustained_slow,
            primary_effective_slow_tps_th=primary_eff_tps_th,
            primary_effective_slow_ttft_th=primary_eff_ttft_th,
            primary_media_ttft_exempted=primary_media_ttft_exempted,
            primary_large_ctx_ttft_allowance_sec=primary_large_ctx_allow,
            steps_detail_lines=steps_detail_lines,
            steps_peer_prior_peak=steps_peer_prior_peak,
            steps_peer_weight_pct=steps_peer_weight_pct,
            steps_effective_weighted_24h=steps_effective_weighted_24h,
            steps_pool_24h=steps_pool_24h,
            steps_gemini_24h=steps_gemini_24h,
            steps_3p_24h=steps_3p_24h,
            steps_quota_headroom=steps_quota_headroom,
            steps_soft_over_limit=steps_soft_over_limit,
            steps_low_quota_tightened=steps_low_quota_tightened,
            steps_high_deg_capped=steps_high_deg_capped,
            steps_high_deg_ref_steps=steps_high_deg_ref_steps,
            account_tier_norm=account_tier_norm,
            primary_conversation_id=primary_conversation_id,
            primary_hit_avg10=primary_hit_avg10,
            primary_hit_avg10_n=primary_hit_avg10_n,
            primary_tps_avg10_n=primary_tps_avg10_n,
            primary_tps_spread_pct=primary_tps_spread_pct,
            primary_tps_regime_shift=primary_tps_regime_shift,
            min_freshness_rescue_sec=min_fresh_rescue_sec,
            min_freshness_expire_sec=min_fresh_expire_sec,
            min_freshness_hit_prob_pct=min_fresh_hit_prob,
            min_freshness_basis=min_fresh_basis,
            steps_capacity_envelope=steps_capacity_envelope,
            steps_adaptive_basis=steps_adaptive_basis,
            steps_throttle_belief_pct=steps_throttle_belief_pct,
            steps_ignored_deg_events=steps_ignored_deg_events,
            steps_refuted_deg_events=steps_refuted_deg_events,
            steps_rate_limited_hold=steps_rate_limited_hold,
        )
