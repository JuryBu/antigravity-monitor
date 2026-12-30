"""Transcript reader, summary DB authority, title resolution, and history scanner mixin."""

from __future__ import annotations

import base64
import bisect
import datetime
import http.client
import json
import math
import os
import sqlite3
import stat
import time
import urllib.parse
import urllib.request
from collections import deque
from dataclasses import replace
from pathlib import Path
from typing import Any, Callable, Deque, Dict, List, Optional, Tuple

from core.account_ledger import _mask_short
from core.monitor._compat import facade_attr
from core.monitor.constants import (
    FRESHNESS_RESCUE_WINDOW_SEC,
    HISTORY_RANGE_SPECS,
    T1_CONSEC_MISS_THRESHOLD,
    _FAST_CREATED_AT_RE,
    _FAST_CR_TOK_RE,
    _FAST_IN_TOK_RE,
    _FAST_MODEL_RE,
    _FAST_OUT_TOK_RE,
    _FAST_STEP_IDX_RE,
)
from core.monitor.formatting import (
    MEDIA_CAT_AUDIO,
    MEDIA_CAT_IMAGE,
    MEDIA_CAT_VIDEO,
    _clean_model_hint,
    _compute_freshness_zone,
    _format_freshness_invalid_reason,
    _is_light_immune_model,
    _open_localhost_url,
    classify_media_category,
    compute_large_ctx_ttft_allowance,
    compute_weighted_avg_tps,
    format_model_name,
    is_severe_freshness_invalid,
    is_step_discount_light_model,
    normalize_model_compare_key,
    parse_iso_timestamp,
    parse_pbtxt_title,
    resolve_gen_clean_tps,
    resolve_latest_same_family_tps,
    resolve_model_freshness_window_sec,
    resolve_model_label,
    resolve_model_speed_thresholds,
)
from core.monitor.models import (
    ConversationDetailPoint,
    ConversationDetailReport,
    ConversationSummary,
    StepRecord,
    _RawStepSlot,
)
from core.monitor.step_classifier import (
    _align_steps_with_gen_history,
    _pick_preferred_deg_at,
    _tier_deg_min,
    classify_steps,
    reconcile_model_switches_from_gens,
)
from core.sqlite_reader import ConversationDbSnapshot, parse_pb_map

_SEEK_THRESHOLD_BYTES = 2 * 1024 * 1024
_SEEK_PREWARM_BYTES = 2 * 1024 * 1024
_TRANSCRIPT_CACHE_CAP = 64
_HEADER_ROLE_PROBE_BYTES = 64 * 1024
_HEADER_ROLE_PROBE_MAX_BYTES = 256 * 1024
_COMM_CORE_ENVELOPE_MARKERS: Tuple[bytes, ...] = (
    "由交流核心转送".encode("utf-8"),
    b"[COMMUNICATION_CORE ",
    "这条消息来自「".encode("utf-8"),
    "这条提醒来自外部".encode("utf-8"),
    b"<SYSTEM_MESSAGE>",
    b"[Message] timestamp=",
)


def _is_real_human_user_input(raw_line: bytes) -> bool:
    """Strictly distinguish real human USER_INPUT from communication-core / external event envelopes."""
    head = raw_line[:640]
    for marker in (b'"content"', b'"thinking"', b'"tool_calls"', b'"media"'):
        pos = head.find(marker)
        if pos != -1:
            head = head[:pos]
    if b'"USER_EXPLICIT"' not in head:
        return False
    cpos = raw_line.find(b'"content"')
    if cpos != -1:
        i = cpos + 9
        limit = min(len(raw_line), i + 32)
        while i < limit and raw_line[i] in (32, 9, 58, 34):
            i += 1
        probe = raw_line[i : i + 320]
    else:
        probe = raw_line[:640]
    return not any(m in probe for m in _COMM_CORE_ENVELOPE_MARKERS)


def _extract_json_str_bytes_fast(buf: bytes, key_quoted: bytes) -> Optional[str]:
    pos = buf.find(key_quoted)
    if pos == -1:
        return None
    i = pos + len(key_quoted)
    blen = len(buf)
    while i < blen and buf[i] in (32, 9):
        i += 1
    if i >= blen or buf[i] != 58:  # ':'
        return None
    i += 1
    while i < blen and buf[i] in (32, 9):
        i += 1
    if i >= blen or buf[i] != 34:  # '"'
        return None
    i += 1
    start = i
    while i < blen and buf[i] not in (34, 92):  # '"' or '\\'
        i += 1
    if i >= blen or buf[i] != 34:
        return None
    try:
        return buf[start:i].decode("utf-8")
    except UnicodeDecodeError:
        return None


def _find_next_line_start(fh: Any, pos: int, file_size: int) -> Optional[int]:
    if pos <= 0:
        return 0
    if pos >= file_size:
        return None
    cur = pos
    step_sz = 64 * 1024
    scanned = 0
    while cur < file_size and scanned < 16 * 1024 * 1024:
        fh.seek(cur)
        chunk = fh.read(min(step_sz, file_size - cur))
        if not chunk:
            return None
        nl = chunk.find(b"\n")
        if nl != -1:
            nxt = cur + nl + 1
            return nxt if nxt < file_size else None
        cur += len(chunk)
        scanned += len(chunk)
        if step_sz < 1024 * 1024:
            step_sz *= 4
    return None


def _probe_line_timestamp(fh: Any, line_start: int, file_size: int) -> Optional[Tuple[int, float]]:
    scanned_lines = 0
    origin = line_start
    while line_start < file_size and scanned_lines < 16 and (line_start - origin) < 2 * 1024 * 1024:
        fh.seek(line_start)
        head = fh.read(min(1024, file_size - line_start))
        if not head:
            return None
        nl = head.find(b"\n")
        if nl != -1:
            line_end = line_start + nl + 1
            slice_b = head[:nl]
            ended_in_head = True
        else:
            nxt = _find_next_line_start(fh, line_start + len(head), file_size)
            line_end = nxt if nxt is not None else file_size
            slice_b = head
            ended_in_head = False
        ts_s = _extract_json_str_bytes_fast(slice_b, b'"created_at"')
        if ts_s:
            ts_v = parse_iso_timestamp(ts_s)
            if ts_v is not None:
                return line_end, ts_v
        if not ended_in_head and line_end > line_start + len(head):
            t_pos = max(line_start, line_end - 1024)
            fh.seek(t_pos)
            tail_b = fh.read(line_end - t_pos)
            ts_s2 = _extract_json_str_bytes_fast(tail_b, b'"created_at"')
            if ts_s2:
                ts_v2 = parse_iso_timestamp(ts_s2)
                if ts_v2 is not None:
                    return line_end, ts_v2
        line_start = line_end
        scanned_lines += 1
    return None


def _binary_seek_cutoff_offset(fh: Any, file_size: int, target_cutoff_ts: float) -> int:
    if file_size <= _SEEK_THRESHOLD_BYTES or target_cutoff_ts <= 0.0 or not math.isfinite(target_cutoff_ts):
        return 0
    lo = 0
    hi = file_size
    iters = 0
    while (hi - lo) > 256 * 1024 and iters < 24:
        iters += 1
        mid = lo + (hi - lo) // 2
        ls = _find_next_line_start(fh, mid, file_size)
        if ls is None:
            hi = mid
            continue
        probed = _probe_line_timestamp(fh, ls, file_size)
        if probed is None:
            hi = mid
            continue
        next_ls, ts_v = probed
        if ts_v < target_cutoff_ts:
            lo = min(next_ls, file_size)
        else:
            hi = mid
    start = max(0, lo - _SEEK_PREWARM_BYTES)
    if start == 0:
        return 0
    aligned = _find_next_line_start(fh, start, file_size)
    start = aligned if aligned is not None else 0
    if start > 0:
        probed_s = _probe_line_timestamp(fh, start, file_size)
        if probed_s is not None and probed_s[1] >= target_cutoff_ts:
            back2 = max(0, start - _SEEK_PREWARM_BYTES)
            if back2 == 0:
                start = 0
            else:
                aligned2 = _find_next_line_start(fh, back2, file_size)
                start = aligned2 if aligned2 is not None else 0
    return start


def _probe_header_role_markers(fh: Any, file_size: int) -> Tuple[bool, bool]:
    has_ue = False
    has_sm = False
    probe_len = min(file_size, _HEADER_ROLE_PROBE_MAX_BYTES)
    fh.seek(0)
    data = fh.read(min(probe_len, _HEADER_ROLE_PROBE_BYTES))
    if b'"USER_EXPLICIT"' in data:
        has_ue = True
    if (
        b'"SUBAGENT"' in data
        or b'"SWARM"' in data
        or b"[swarm]" in data
        or b'"source":"AGENT"' in data
        or b'"source": "AGENT"' in data
        or b"[Message] timestamp=" in data
    ):
        has_sm = True
    if not has_ue and not has_sm and probe_len > _HEADER_ROLE_PROBE_BYTES:
        data2 = fh.read(probe_len - _HEADER_ROLE_PROBE_BYTES)
        if b'"USER_EXPLICIT"' in data2:
            has_ue = True
        if (
            b'"SUBAGENT"' in data2
            or b'"SWARM"' in data2
            or b"[swarm]" in data2
            or b'"source":"AGENT"' in data2
            or b'"source": "AGENT"' in data2
            or b"[Message] timestamp=" in data2
        ):
            has_sm = True
    return has_ue, has_sm


def _probe_first_planner_ts(fh: Any, file_size: int) -> Optional[float]:
    fh.seek(0)
    scanned = 0
    limit = min(file_size, 256 * 1024)
    while scanned < limit:
        raw_line = fh.readline(65536)
        if not raw_line:
            break
        scanned += len(raw_line)
        if b'"PLANNER_RESPONSE"' in raw_line[:640]:
            ts_s = _extract_json_str_bytes_fast(raw_line[:640], b'"created_at"')
            if ts_s:
                ts_v = parse_iso_timestamp(ts_s)
                if ts_v is not None:
                    return ts_v
    return None


def extract_pure_freshness_obs(
    raw_steps: List[Any],
    min_cacheable_tokens: int = 32000,
    since_ts: float = 0.0,
) -> List[Tuple[str, float, bool, float]]:
    """Extract pure physical cache-TTL observations `(model, gap_sec, is_hit, ts)` without SQLite I/O."""
    out: List[Tuple[str, float, bool, float]] = []
    prev_ts = 0.0
    prev_tot = 0
    prev_out = 0
    prev_model = ""
    for s in raw_steps:
        inp = max(0, int((getattr(s, "input_tokens", 0) or 0) if isinstance(s, _RawStepSlot) else (s.get("input_tokens", 0) or 0)))
        cr = max(0, int((getattr(s, "cache_read_tokens", 0) or 0) if isinstance(s, _RawStepSlot) else (s.get("cache_read_tokens", 0) or 0)))
        out_tok = max(0, int((getattr(s, "output_tokens", 0) or 0) if isinstance(s, _RawStepSlot) else (s.get("output_tokens", 0) or 0)))
        ts = float((getattr(s, "timestamp", 0.0) or 0.0) if isinstance(s, _RawStepSlot) else (s.get("timestamp", 0.0) or 0.0))
        mod = str(getattr(s, "model", "") if isinstance(s, _RawStepSlot) else (s.get("model", "") or ""))
        aft_cp = bool(getattr(s, "after_checkpoint", False) if isinstance(s, _RawStepSlot) else s.get("after_checkpoint", False))
        aft_rev = bool(getattr(s, "after_revert", False) if isinstance(s, _RawStepSlot) else s.get("after_revert", False))
        tot = inp + cr
        if tot <= 0 or ts <= 0.0:
            continue
        if (
            prev_ts > 0.0
            and ts >= prev_ts
            and not aft_cp
            and not aft_rev
            and prev_tot >= min_cacheable_tokens
            and tot >= min_cacheable_tokens
            and prev_model
            and (not mod or mod == prev_model)
        ):
            if tot >= prev_tot * 0.75 and ts >= since_ts:
                approx_strm = min(30.0, prev_out / 150.0)
                gap = max(0.0, ts - (prev_ts + approx_strm))
                is_hit = cr > 0 and cr >= prev_tot * 0.50
                out.append((prev_model, gap, is_hit, ts))
        if ts >= prev_ts - 5.0:
            prev_ts = ts
            prev_tot = tot
            prev_out = out_tok
            if mod:
                prev_model = mod
    return out


class TranscriptAndHistoryMixin:
    """Handles transcript.jsonl incremental parsing, conversation_summaries.db metadata, titles, and detail timelines."""

    def _load_summary_db_meta_cached(self) -> Dict[str, Tuple[bool, str, str, str]]:
        """Read-only WAL-aware cache of conversation_summaries.db metadata.

        Maps ``conv_id -> (is_subagent, title, parent_conversation_id, agent_name)``.
        Provides the authoritative parent/depth classification for Antigravity 2.x subagents
        (including invoke_subagent sessions whose transcripts lack legacy SUBAGENT/SWARM markers)
        and the fallback title for auto-named main conversations without annotations/*.pbtxt.
        """
        db_path = getattr(self, "summaries_db_path", None)
        if db_path is None:
            return {}
        try:
            st = db_path.stat()
        except OSError:
            self._summary_db_meta_stamp = None
            self._summary_db_meta_cache = {}
            return {}
        wal_path = Path(f"{db_path}-wal")
        try:
            wst = wal_path.stat()
            wal_stamp = (wst.st_mtime_ns, wst.st_size)
        except OSError:
            wal_stamp = (0, 0)
        stamp = (st.st_mtime_ns, st.st_size, wal_stamp[0], wal_stamp[1])
        if self._summary_db_meta_stamp == stamp:
            return self._summary_db_meta_cache

        conn: Optional[sqlite3.Connection] = None
        meta: Dict[str, Tuple[bool, str, str, str]] = {}
        try:
            resolved = db_path.resolve().as_posix()
            encoded = urllib.parse.quote(resolved, safe="/:")
            uri = f"file:///{encoded}?mode=ro" if not encoded.startswith("/") else f"file://{encoded}?mode=ro"
            conn = sqlite3.connect(uri, uri=True, timeout=0.5)
            cur = conn.cursor()
            cols = {str(r[1]).lower() for r in cur.execute("PRAGMA table_info(conversation_summaries)").fetchall()}
            if "conversation_id" not in cols:
                self._summary_db_meta_stamp = stamp
                self._summary_db_meta_cache = {}
                return {}
            c_title = "title" if "title" in cols else "''"
            c_parent = "parent_conversation_id" if "parent_conversation_id" in cols else "''"
            c_depth = "nesting_depth" if "nesting_depth" in cols else "0"
            c_agent = "agent_name" if "agent_name" in cols else "''"
            sql = f"SELECT conversation_id, {c_title}, {c_parent}, {c_depth}, {c_agent} FROM conversation_summaries"
            for row in cur.execute(sql).fetchall():
                cid = str(row[0] or "").strip()
                if not cid:
                    continue
                title = str(row[1] or "").strip()
                parent_id = str(row[2] or "").strip()
                try:
                    depth = int(row[3] or 0)
                except (TypeError, ValueError):
                    depth = 0
                agent_name = str(row[4] or "").strip()
                is_sub = bool(parent_id) or (depth > 0)
                meta[cid] = (is_sub, title, parent_id, agent_name)
        except (sqlite3.Error, OSError):
            return self._summary_db_meta_cache
        finally:
            if conn is not None:
                try:
                    conn.close()
                except sqlite3.Error:
                    pass
        self._summary_db_meta_stamp = stamp
        self._summary_db_meta_cache = meta
        return meta

    def _is_subagent_conv(self, conv_id: str, has_user_explicit: bool, has_subagent_marker: bool) -> bool:
        """Authoritative main-vs-subagent classifier backed by conversation_summaries.db with transcript/db fallback."""
        smeta = self._load_summary_db_meta_cached().get(conv_id)
        if smeta is not None:
            if smeta[0]:
                return True
            if has_user_explicit:
                return False
            # Authoritative depth==0 & no parent in summaries DB -> main conversation unless explicit legacy marker without user input
            return False
        if has_user_explicit:
            return False
        if has_subagent_marker:
            return True
        return self._check_subagent_hint_cached(conv_id)

    def _hydrate_conv_title_and_parent(self, conv: ConversationSummary) -> None:
        """Populate title for main convs and parent/role provenance for subagents without mutating title semantics."""
        if not conv.title:
            conv.title = self._resolve_conv_title(conv.conversation_id)
        if conv.is_subagent:
            smeta = self._load_summary_db_meta_cached().get(conv.conversation_id)
            if smeta is not None:
                _is_sub, _title, parent_id, agent_name = smeta
                if parent_id and not conv.parent_conversation_id:
                    conv.parent_conversation_id = parent_id
                if agent_name and not conv.subagent_role:
                    conv.subagent_role = agent_name
            if conv.parent_conversation_id and not conv.parent_title:
                conv.parent_title = self._resolve_conv_title(conv.parent_conversation_id)

    def _check_subagent_hint_cached(self, conv_id: str) -> bool:
        smeta = self._load_summary_db_meta_cached().get(conv_id)
        if smeta is not None:
            return bool(smeta[0])
        db_path = self.conversations_dir / f"{conv_id}.db"
        try:
            mtime_ns = db_path.stat().st_mtime_ns
        except OSError:
            self._subagent_hint_cache.pop(conv_id, None)
            return False
        cached = self._subagent_hint_cache.get(conv_id)
        if cached is not None and cached[0] == mtime_ns:
            self._subagent_hint_cache.move_to_end(conv_id)
            return cached[1]
        hint = self._db_reader.check_subagent_hint(conv_id)
        self._subagent_hint_cache[conv_id] = (mtime_ns, hint)
        self._subagent_hint_cache.move_to_end(conv_id)
        while len(self._subagent_hint_cache) > 512:
            self._subagent_hint_cache.popitem(last=False)
        return hint

    def _is_cached_subagent(self, cid: str, conv_map: Dict[str, ConversationSummary]) -> bool:
        conv_obj = conv_map.get(cid)
        if conv_obj is not None:
            return bool(conv_obj.is_subagent)
        cached = self._transcript_cache.get(cid)
        if cached is not None:
            _, _, has_ue, has_sm = cached
            if has_ue:
                return False
            if has_sm:
                return True
        return self._check_subagent_hint_cached(cid)

    def _build_conversation_summary(
        self,
        conv_id: str,
        raw_steps: List[Any],
        has_user_explicit: bool,
        has_subagent_marker: bool,
        now: float,
        switch_timestamps: List[float],
        current_acct_since_ts: float = 0.0,
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        range_start_ts: float = 0.0,
        rule_change_timestamps: Optional[List[float]] = None,
        resolve_title: bool = True,
    ) -> Optional[Tuple[ConversationSummary, List[StepRecord], List[int]]]:
        all_steps = self._classify_steps_cached(
            conv_id,
            raw_steps,
            switch_timestamps,
            rule_change_timestamps=rule_change_timestamps,
        )
        if not all_steps:
            return None

        scoped_indices: List[int] = []
        for idx_s, s in enumerate(all_steps):
            if account_filter_fn is not None and not account_filter_fn(s.timestamp):
                continue
            if range_start_ts > 0.0 and s.timestamp < range_start_ts:
                continue
            scoped_indices.append(idx_s)

        if not scoped_indices:
            return None

        scoped_steps = [all_steps[i] for i in scoped_indices]
        latest = scoped_steps[-1]
        recent10 = scoped_steps[-10:]
        if account_filter_fn is None and current_acct_since_ts > 0.0:
            eval_steps = [s for s in scoped_steps if s.timestamp >= current_acct_since_ts - 2.0]
            eval_recent10 = [s for s in recent10 if s.timestamp >= current_acct_since_ts - 2.0]
        else:
            eval_steps = scoped_steps
            eval_recent10 = recent10

        st = self._compute_eval_window_stats(eval_steps, eval_recent10)
        consec_miss = st["consec_miss"]
        consec_start_step = st["consec_miss_start_step"]
        single_miss = st["single_miss"]
        wasted_cold = st["wasted_cold_tokens"]
        scoped_wasted_cold = st["scoped_wasted_cold_tokens"]
        abnormal_r10 = st["abnormal_in_recent10"]
        cacheable_r10 = st["cacheable_in_recent10"]
        hit_ratio_r10 = st["recent10_hit_ratio"]
        first_abn_step_r10 = st["first_abnormal_step_in_recent10"]
        tail_hits_after_abn = st["tail_consec_hits_after_abnormal"]
        last_abn_ts = st["last_abnormal_ts"]

        model_raw_resolved = resolve_model_label(latest.model, enum_map=self._model_enum_map) or latest.model
        model_display = format_model_name(latest.model, enum_map=self._model_enum_map)
        base_fw = int(self.config.get("freshness_window_sec", 210))
        conv_fw = resolve_model_freshness_window_sec(model_raw_resolved or model_display, base_fw)
        eff_sp_th = resolve_model_speed_thresholds(
            model_raw_resolved or model_display,
            float(self.config["slow_tps_threshold"]),
            float(self.config["slow_ttft_threshold_sec"]),
            enum_map=self._model_enum_map,
        )

        fresh_rem: Optional[int] = None
        fresh_invalid = ""
        if latest.total_tokens >= self.config["large_context_threshold"] and latest.timestamp > 0:
            age = now - latest.timestamp
            if age <= conv_fw + 300:
                if latest.classification == "abnormal_miss" and (
                    account_filter_fn is not None
                    or current_acct_since_ts <= 0.0
                    or latest.timestamp >= current_acct_since_ts - 2.0
                ):
                    fresh_invalid = _format_freshness_invalid_reason(consec_miss, latest.reason)
                elif (
                    account_filter_fn is not None
                    or current_acct_since_ts <= 0.0
                    or latest.timestamp >= current_acct_since_ts - 2.0
                ):
                    fresh_rem = int(conv_fw - age)
        fresh_zone = _compute_freshness_zone(fresh_rem, fresh_invalid)

        summary = ConversationSummary(
            conversation_id=conv_id,
            short_id=conv_id[:6],
            model=model_display,
            model_raw=model_raw_resolved,
            context_tokens=latest.total_tokens,
            max_context_tokens=0,
            latest_hit_rate=latest.hit_rate,
            latest_cached_in=latest.cache_read_tokens,
            latest_uncached_in=latest.input_tokens,
            latest_timestamp=latest.timestamp,
            recent_steps=recent10,
            consec_miss=consec_miss,
            consec_miss_start_step=consec_start_step,
            single_miss=single_miss,
            wasted_cold_tokens=wasted_cold,
            freshness_remaining_sec=fresh_rem,
            freshness_invalid_reason=fresh_invalid,
            abnormal_in_recent10=abnormal_r10,
            cacheable_in_recent10=cacheable_r10,
            recent10_hit_ratio=hit_ratio_r10,
            first_abnormal_step_in_recent10=first_abn_step_r10,
            is_subagent=self._is_subagent_conv(conv_id, has_user_explicit, has_subagent_marker),
            latest_context_delta=latest.context_delta,
            total_step_count=len(scoped_steps),
            title=self._resolve_conv_title(conv_id) if resolve_title else "",
            full_step_count=len(all_steps),
            full_latest_timestamp=all_steps[-1].timestamp,
            latest_cache_reason=latest.reason,
            active_media_count=latest.active_media_count,
            active_media_bytes=latest.active_media_bytes,
            active_media_images=latest.active_media_images,
            active_media_videos=latest.active_media_videos,
            active_media_audios=latest.active_media_audios,
            active_media_docs=latest.active_media_docs,
            tail_consec_hits_after_abnormal=tail_hits_after_abn,
            last_abnormal_ts=last_abn_ts,
            scoped_wasted_cold_tokens=scoped_wasted_cold,
            effective_slow_tps_th=eff_sp_th.slow_tps,
            effective_slow_ttft_th=eff_sp_th.slow_ttft,
            freshness_window_sec=conv_fw,
            freshness_zone=fresh_zone,
            _scoped_steps_all=scoped_steps,
        )
        return summary, all_steps, scoped_indices

    def _backfill_conv_models_from_gens(
        self,
        c: ConversationSummary,
        aligned_recent: List[Optional[Any]],
        tail_gens: List[Any],
    ) -> None:
        """Backfill missing StepRecord.model on older transcripts (e.g. 2026-11-18/19) using SQLite gen_metadata.model_label."""
        fallback_lbl = ""
        for g in reversed(aligned_recent):
            if g is not None and getattr(g, "model_label", ""):
                fallback_lbl = resolve_model_label(g.model_label, enum_map=self._model_enum_map)
                if fallback_lbl:
                    break
        if not fallback_lbl:
            for g in reversed(tail_gens):
                if g is not None and getattr(g, "model_label", ""):
                    fallback_lbl = resolve_model_label(g.model_label, enum_map=self._model_enum_map)
                    if fallback_lbl:
                        break
        if not fallback_lbl:
            return

        # Backfill c.recent_steps immutably via replace() (prefer nearest prior known model over global tail)
        if c.recent_steps:
            r_off = len(c.recent_steps) - len(aligned_recent)
            new_recent: List[StepRecord] = []
            changed_r = False
            last_known_r = ""
            for idx, st in enumerate(c.recent_steps):
                if st.model:
                    last_known_r = st.model
                    new_recent.append(st)
                    continue
                gi = idx - r_off
                g = aligned_recent[gi] if 0 <= gi < len(aligned_recent) else None
                raw_lbl = getattr(g, "model_label", "") if g is not None else ""
                res_lbl = (
                    resolve_model_label(raw_lbl, enum_map=self._model_enum_map)
                    if raw_lbl
                    else (last_known_r or fallback_lbl)
                )
                if res_lbl:
                    last_known_r = res_lbl
                    new_recent.append(replace(st, model=res_lbl))
                    changed_r = True
                else:
                    new_recent.append(st)
            if changed_r:
                c.recent_steps = new_recent

        # Backfill c._scoped_steps_all immutably via replace() (tail-offset safe; prefer nearest prior known model)
        if c._scoped_steps_all:
            gens_all = c._scoped_gens_all if c._scoped_gens_all else aligned_recent
            s_off = len(c._scoped_steps_all) - len(gens_all)
            new_all: List[StepRecord] = []
            changed_a = False
            last_known_a = ""
            for idx, st in enumerate(c._scoped_steps_all):
                if st.model:
                    last_known_a = st.model
                    new_all.append(st)
                    continue
                gi = idx - s_off
                g = gens_all[gi] if 0 <= gi < len(gens_all) else None
                raw_lbl = getattr(g, "model_label", "") if g is not None else ""
                res_lbl = (
                    resolve_model_label(raw_lbl, enum_map=self._model_enum_map)
                    if raw_lbl
                    else (last_known_a or fallback_lbl)
                )
                if res_lbl:
                    last_known_a = res_lbl
                    new_all.append(replace(st, model=res_lbl))
                    changed_a = True
                else:
                    new_all.append(st)
            if changed_a:
                c._scoped_steps_all = new_all

        if not c.model_raw or c.model == "未知模型":
            latest_m = c.recent_steps[-1].model if c.recent_steps else fallback_lbl
            c.model_raw = latest_m or fallback_lbl
            c.model = format_model_name(c.model_raw, enum_map=self._model_enum_map)

    def _refresh_conv_freshness(
        self,
        c: ConversationSummary,
        *,
        now: Optional[float] = None,
        eval_since_ts: float = 0.0,
        account_scoped: bool = False,
        reconciled_changed: bool = False,
    ) -> None:
        base_fw = int(self.config.get("freshness_window_sec", 210))
        conv_fw = resolve_model_freshness_window_sec(c.model_raw or c.model, base_fw)
        c.freshness_window_sec = conv_fw
        eff_th = resolve_model_speed_thresholds(
            c.model_raw or c.model,
            float(self.config["slow_tps_threshold"]),
            float(self.config["slow_ttft_threshold_sec"]),
            enum_map=self._model_enum_map,
        )
        c.effective_slow_tps_th = eff_th.slow_tps
        c.effective_slow_ttft_th = eff_th.slow_ttft

        latest = c.recent_steps[-1] if c.recent_steps else (c._scoped_steps_all[-1] if c._scoped_steps_all else None)
        if latest is None:
            return
        if reconciled_changed and latest.classification != "abnormal_miss":
            c.freshness_invalid_reason = ""
        if now is None:
            c.freshness_zone = _compute_freshness_zone(c.freshness_remaining_sec, c.freshness_invalid_reason)
            return

        fresh_rem: Optional[int] = None
        fresh_invalid = ""
        if latest.total_tokens >= self.config["large_context_threshold"] and latest.timestamp > 0:
            age = now - latest.timestamp
            if age <= conv_fw + 300:
                in_eval_scope = bool(
                    account_scoped
                    or eval_since_ts <= 0.0
                    or latest.timestamp >= eval_since_ts - 2.0
                )
                if in_eval_scope:
                    if latest.classification == "abnormal_miss":
                        fresh_invalid = _format_freshness_invalid_reason(c.consec_miss, latest.reason)
                    else:
                        fresh_rem = int(conv_fw - age)
        c.freshness_remaining_sec = fresh_rem
        c.freshness_invalid_reason = fresh_invalid
        c.freshness_zone = _compute_freshness_zone(fresh_rem, fresh_invalid)

    def _enrich_conv_from_db(
        self,
        c: ConversationSummary,
        all_steps: Optional[List[StepRecord]] = None,
        scoped_indices: Optional[List[int]] = None,
        account_scoped: bool = False,
        need_full_window_gens: bool = False,
        eval_since_ts: float = 0.0,
        now: Optional[float] = None,
    ) -> None:
        snap: Optional[ConversationDbSnapshot] = self._db_reader.read(c.conversation_id)
        if not snap:
            c.large_ctx_ttft_allowance_sec = compute_large_ctx_ttft_allowance(c.context_tokens, c.max_context_tokens)
            return
        if snap.is_subagent_hint and not self._transcript_cache.get(c.conversation_id, (None, [], False, False))[2]:
            smeta_enr = self._load_summary_db_meta_cached().get(c.conversation_id)
            if smeta_enr is None or smeta_enr[0]:
                c.is_subagent = True
        c.max_context_tokens = snap.max_context_tokens
        c.large_ctx_ttft_allowance_sec = compute_large_ctx_ttft_allowance(c.context_tokens, c.max_context_tokens)

        tail_gens = [g for g in snap.recent if g.total_in > 0 or g.output_tokens > 0]
        is_tail_truncated = bool(
            all_steps is not None
            and scoped_indices
            and scoped_indices[-1] < len(all_steps) - 1
        )
        # Detect ANY non-contiguous gap inside scoped recent steps (even short cross-account gaps <= 16 rows!),
        # so intervening steps from another account can NEVER be mismatched onto this account's TTFT bars!
        recent_n = min(len(scoped_indices), len(c.recent_steps)) if scoped_indices else 0
        has_internal_gap = bool(
            all_steps is not None
            and scoped_indices
            and recent_n >= 2
            and ((scoped_indices[-1] - scoped_indices[-recent_n] + 1) > recent_n)
        )
        need_full = (
            is_tail_truncated
            or has_internal_gap
            or (need_full_window_gens and len(c._scoped_steps_all) > len(c.recent_steps))
        )

        aligned_recent: List[Optional[Any]] = []
        if not need_full and c.recent_steps and tail_gens:
            # Fast zero-full-scan path for contiguous live un-truncated conversations
            aligned_recent = _align_steps_with_gen_history(c.recent_steps, tail_gens)
            if any(g is not None for g in aligned_recent):
                c._scoped_gens_all = list(aligned_recent)
            else:
                need_full = True

        if need_full and all_steps and scoped_indices:
            # Global alignment on full all_steps with LRU cache keyed by (cid, transcript_stamp, len(all_steps), len(full_gens))
            full_gens = self._db_reader.read_full_history(c.conversation_id)
            if full_gens:
                t_entry = self._transcript_cache.get(c.conversation_id)
                t_stamp = t_entry[0] if t_entry is not None else (0, len(all_steps))
                a_key = (c.conversation_id, t_stamp, len(all_steps), len(full_gens))
                full_aligned = self._full_align_cache.get(a_key)
                if full_aligned is not None:
                    self._full_align_cache.move_to_end(a_key)
                else:
                    full_aligned = _align_steps_with_gen_history(all_steps, full_gens)
                    self._full_align_cache[a_key] = full_aligned
                    self._full_align_cache.move_to_end(a_key)
                    while len(self._full_align_cache) > 48:
                        self._full_align_cache.popitem(last=False)
                scoped_gens = [full_aligned[i] for i in scoped_indices]
                c._scoped_gens_all = scoped_gens
                aligned_recent = scoped_gens[-len(c.recent_steps):] if c.recent_steps else []

        if any(g is not None for g in aligned_recent):
            reconciled_changed = False
            gens_for_reconcile = c._scoped_gens_all if c._scoped_gens_all else aligned_recent
            if (
                c._scoped_steps_all
                and gens_for_reconcile
                and any(not s.model for s in c._scoped_steps_all)
                and any(s.classification == "abnormal_miss" for s in c._scoped_steps_all)
            ):
                reconciled_all, reconciled_changed = reconcile_model_switches_from_gens(
                    c._scoped_steps_all,
                    gens_for_reconcile,
                    enum_map=self._model_enum_map,
                )
                if reconciled_changed:
                    c._scoped_steps_all = reconciled_all
                    c.recent_steps = reconciled_all[-10:]
                    if c.recent_steps:
                        c.latest_cache_reason = c.recent_steps[-1].reason
                    self._recompute_conv_eval_stats(c, eval_since_ts)

            self._backfill_conv_models_from_gens(c, aligned_recent, tail_gens)
            self._refresh_conv_freshness(
                c,
                now=now,
                eval_since_ts=eval_since_ts,
                account_scoped=account_scoped,
                reconciled_changed=reconciled_changed,
            )
            r_off = len(c.recent_steps) - len(aligned_recent)
            aligned_step_models: List[str] = []
            for gi_m in range(len(aligned_recent)):
                si_m = gi_m + r_off
                st_m = c.recent_steps[si_m].model if (0 <= si_m < len(c.recent_steps)) else ""
                aligned_step_models.append(st_m)
            c.recent_ttfts = [g.ttft_sec if g is not None else None for g in aligned_recent]
            c.recent_tps_list = [
                resolve_gen_clean_tps(g, st_m or (c.model_raw or c.model), enum_map=self._model_enum_map)
                if g is not None
                else None
                for g, st_m in zip(aligned_recent, aligned_step_models)
            ]
            valid_ttfts = [t for t in c.recent_ttfts if t is not None]
            if valid_ttfts:
                c.ttft_avg_sec = sum(valid_ttfts) / len(valid_ttfts)
                c.ttft_max_sec = max(valid_ttfts)
            latest_gen = next((g for g in reversed(aligned_recent) if g is not None), None)
            if latest_gen is not None:
                c.ttft_sec = latest_gen.ttft_sec
                c.streaming_sec = latest_gen.streaming_sec
                # Display stream-weighted TPS over up to 5 recent clean steps of the same model family
                # (resists sub-second tool bursts & single-step jitter; NEVER passed into _classify_speed!)
                _tps_stats, _tps_fb = self._compute_robust_conv_tps_stats(
                    aligned_recent,
                    fallback_model=(c.model_raw or c.model),
                    enum_map=self._model_enum_map,
                    step_models=aligned_step_models,
                )
                c.tps = _tps_stats.value if _tps_stats.value is not None else _tps_fb
                c.tps_avg10_n = int(_tps_stats.samples)
                c.tps_spread_pct = _tps_stats.spread_pct
                c.tps_regime_shift = bool(_tps_stats.regime_shift)
                c.shard_tag = latest_gen.shard_tag
                speed_pairs: List[Tuple[Optional[StepRecord], Any]] = []
                for idx_r, st_r in enumerate(c.recent_steps):
                    gi_r = idx_r - r_off
                    g_r = aligned_recent[gi_r] if 0 <= gi_r < len(aligned_recent) else None
                    if g_r is not None:
                        speed_pairs.append((st_r, g_r))
                if not speed_pairs:
                    speed_pairs.append((c.recent_steps[-1] if c.recent_steps else None, latest_gen))
                self._evaluate_conv_speed_window(c, speed_pairs[-5:])
            return

        if account_scoped or is_tail_truncated:
            self._backfill_conv_models_from_gens(c, [], tail_gens)
            self._refresh_conv_freshness(
                c,
                now=now,
                eval_since_ts=eval_since_ts,
                account_scoped=account_scoped,
            )
            return

        self._backfill_conv_models_from_gens(c, [], tail_gens)
        self._refresh_conv_freshness(
            c,
            now=now,
            eval_since_ts=eval_since_ts,
            account_scoped=account_scoped,
        )
        valid_gens = tail_gens[-10:]
        fb_m = c.model_raw or c.model
        c.recent_ttfts = [g.ttft_sec for g in valid_gens]
        c.recent_tps_list = [
            resolve_gen_clean_tps(g, getattr(g, "model_label", "") or fb_m, enum_map=self._model_enum_map)
            for g in valid_gens
        ]
        valid_ttfts = [t for t in c.recent_ttfts if t is not None]
        if valid_ttfts:
            c.ttft_avg_sec = sum(valid_ttfts) / len(valid_ttfts)
            c.ttft_max_sec = max(valid_ttfts)
        if snap.latest:
            gen = snap.latest
            c.ttft_sec = gen.ttft_sec
            c.streaming_sec = gen.streaming_sec
            smooth_gens = list(valid_gens) if valid_gens else [gen]
            if smooth_gens[-1] is not gen:
                smooth_gens = smooth_gens[-9:] + [gen]
            _tps_stats, _tps_fb = self._compute_robust_conv_tps_stats(
                smooth_gens,
                fallback_model=fb_m,
                enum_map=self._model_enum_map,
            )
            c.tps = _tps_stats.value if _tps_stats.value is not None else _tps_fb
            c.tps_avg10_n = int(_tps_stats.samples)
            c.tps_spread_pct = _tps_stats.spread_pct
            c.tps_regime_shift = bool(_tps_stats.regime_shift)
            c.shard_tag = gen.shard_tag
            fb_gens = smooth_gens[-5:]
            self._evaluate_conv_speed_window(c, [(None, g) for g in fb_gens])

    @staticmethod
    def _extract_head_before_blobs(line: str, max_len: int = 512) -> str:
        """Return only the leading metadata prefix strictly before content/thinking/tool_calls/media blobs."""
        limit = min(len(line), max_len)
        head = line[:limit]
        cut = len(head)
        for marker in ('"content"', '"thinking"', '"tool_calls"', '"media"'):
            pos = head.find(marker)
            if pos != -1 and pos < cut:
                cut = pos
        return head[:cut]

    def _effective_hist_cutoff(self, now: float, today_start: float) -> float:
        """Incremental historical scan cutoff backed by persisted ledger hourly buckets (1:1 Rust engine.rs)."""
        full_15d = min(today_start, now - 86400.0) - 15 * 86400.0
        settled_end_h = int(math.floor((now - 86400.0) / 3600.0))
        overlap_h = 26
        wf = (
            int(self._ledger.get_hist_backfill_until_h())
            if hasattr(self._ledger, "get_hist_backfill_until_h")
            else 0
        )
        if wf > 0 and wf <= settled_end_h + 24 and (settled_end_h - wf) <= 14 * 24:
            inc_h = min(wf, settled_end_h) - overlap_h
            return max(full_15d, float(inc_h) * 3600.0)
        if self.read_only and hasattr(self._ledger, "get_all_hourly_step_buckets"):
            all_b = self._ledger.get_all_hourly_step_buckets()
            total_b = 0
            min_h = 10**12
            max_h = -10**12
            for hmap in all_b.values():
                for hk in hmap.keys():
                    total_b += 1
                    if hk < min_h:
                        min_h = hk
                    if hk > max_h:
                        max_h = hk
            if total_b >= 48 and (max_h - min_h) >= 72 and (settled_end_h - max_h) <= 72:
                inc_h = min(max_h, settled_end_h) - overlap_h
                return max(full_15d, float(inc_h) * 3600.0)
        return full_15d

    def _get_cached_history_daily_profiles(
        self,
        now: float,
        today_start: float,
        today_str: str,
        timeline: List[Tuple[float, str]],
        fallback_label: str = "",
    ) -> Dict[str, Dict[str, Dict[str, Any]]]:
        """Low-frequency (10m TTL) read-only scan of historical per-account hourly & daily step profiles."""
        hist_cutoff = self._effective_hist_cutoff(now, today_start)
        hist_cutoff_h = int(hist_cutoff // 3600)
        settled_end_h = int(math.floor((now - 86400.0) / 3600.0))
        upper_hist_ts = max(today_start, float(settled_end_h) * 3600.0)
        hist_rules = self._observe_and_get_rule_timestamps(now, since_ts=hist_cutoff)
        hist_rule_sig = tuple(round(t, 1) for t in hist_rules[-64:])
        idle_sec = int(self.config.get("idle_rewarm_sec", 210))
        min_cache_tok = int(self.config.get("min_cacheable_tokens", 32000))
        last_tl = timeline[-1] if timeline else None
        cache_key = (
            today_str,
            settled_end_h,
            len(timeline),
            last_tl,
            (fallback_label or "").lower(),
            hist_rule_sig,
            idle_sec,
            min_cache_tok,
        )
        prev_cut_h = getattr(self, "_hist_cutoff_h_cached", None)
        if (
            self._hist_daily_profiles_cache_key == cache_key
            and (prev_cut_h is None or prev_cut_h <= hist_cutoff_h)
            and 0.0 <= (now - self._hist_daily_profiles_cache_ts) < 600.0
        ):
            return self._hist_daily_profiles_cache
        self._hist_cutoff_h_cached = hist_cutoff_h

        profiles: Dict[str, Dict[str, Dict[str, Any]]] = {}
        hist_hourly: Dict[str, Dict[int, Dict[str, Any]]] = {}
        if not self.brain_dir.is_dir():
            self._hist_daily_profiles_cache_key = cache_key
            self._hist_daily_profiles_cache_ts = now
            self._hist_daily_profiles_cache = profiles
            self._hist_hourly_buckets_cache = hist_hourly
            return profiles

        hist_timeline = self._ledger.get_timeline(hist_cutoff)
        if not hist_timeline:
            hist_timeline = timeline
        tl_times = [t for t, _ in hist_timeline]
        hist_switches = self._ledger.get_switch_timestamps(hist_cutoff, timeline=hist_timeline)

        # Gather bounded set of transcripts modified within 15d (skip pure-today cached subagents; 10m TTL)
        cands: List[Tuple[float, str, Path]] = []
        try:
            with os.scandir(self.brain_dir) as it:
                for entry in it:
                    if not entry.is_dir():
                        continue
                    tp_str = os.path.join(entry.path, ".system_generated", "logs", "transcript.jsonl")
                    try:
                        st = os.stat(tp_str)
                    except OSError:
                        continue
                    if st.st_mtime >= hist_cutoff:
                        cands.append((st.st_mtime, entry.name, Path(tp_str)))
        except OSError:
            cands = []
        cands.sort(key=lambda x: x[0], reverse=True)

        # Event tuple: (ts, is_t1, cid, is_sub, is_hit, is_abn, is_lt, is_p3, uc_tokens)
        acct_all_events: Dict[str, List[Tuple[float, bool, str, bool, bool, bool, bool, bool, int]]] = {}
        processed_hist_convs = 0
        for _mtime, cid, tp in cands[:600]:
            self._maybe_yield_for_ui()
            cached = self._transcript_cache.get(cid)
            inc_meta_h = self._transcript_inc_state.get(cid)
            inc_trunc_h = bool(inc_meta_h.get("truncated_head", False)) if isinstance(inc_meta_h, dict) else False
            inc_cov_h = float(inc_meta_h.get("covered_from_ts", 0.0) or 0.0) if isinstance(inc_meta_h, dict) else 0.0
            can_reuse_cached = (
                cached is not None
                and (not inc_trunc_h or (inc_cov_h > 0.0 and inc_cov_h <= hist_cutoff))
            )
            raw_steps: List[Any]
            has_ue_h = False
            has_sm_h = False
            if can_reuse_cached and cached is not None:
                raw_steps = cached[1]
                has_ue_h = bool(cached[2])
                has_sm_h = bool(cached[3])
                if not raw_steps or float(raw_steps[0].get("timestamp", 0.0) or 0.0) >= upper_hist_ts:
                    continue
            else:
                # Binary pre-filter + header-only scalar extraction (verifying all present fields captured before skipping json.loads)
                raw_steps = []
                pending_cp = False
                try:
                    with tp.open("rb") as fh:
                        fsize = os.fstat(fh.fileno()).st_size
                        seek_start = 0
                        if fsize > _SEEK_THRESHOLD_BYTES:
                            first_ts = _probe_first_planner_ts(fh, fsize)
                            if first_ts is not None and first_ts >= upper_hist_ts:
                                continue
                            seek_start = _binary_seek_cutoff_offset(fh, fsize, max(1.0, hist_cutoff - 3600.0))
                        if seek_start > 0:
                            has_ue_h, has_sm_h = _probe_header_role_markers(fh, fsize)
                        fh.seek(seek_start)
                        for raw_line in fh:
                            if not has_ue_h and b'"USER_EXPLICIT"' in raw_line:
                                has_ue_h = True
                            elif not has_ue_h and not has_sm_h and (b'"SUBAGENT"' in raw_line or b'subagent' in raw_line[:320].lower() or b'<swarm_worker>' in raw_line[:320]):
                                has_sm_h = True
                            has_pr = b'"PLANNER_RESPONSE"' in raw_line
                            if not has_pr:
                                if b'"CHECKPOINT"' in raw_line:
                                    head_cp = self._extract_head_before_blobs(
                                        raw_line[:320].decode("utf-8", errors="replace"),
                                        256,
                                    )
                                    if '"CHECKPOINT"' in head_cp:
                                        pending_cp = True
                                continue
                            if b'"input_tokens"' not in raw_line:
                                continue
                            head_raw = raw_line[:640].decode("utf-8", errors="replace")
                            head = self._extract_head_before_blobs(head_raw, 640)
                            is_pr_head = ('"type":"PLANNER_RESPONSE"' in head) or ('"type": "PLANNER_RESPONSE"' in head)
                            m_in = _FAST_IN_TOK_RE.search(head) if is_pr_head else None
                            m_ts = _FAST_CREATED_AT_RE.search(head) if is_pr_head else None
                            m_cr = _FAST_CR_TOK_RE.search(head) if (is_pr_head and m_in and m_ts) else None
                            m_out = _FAST_OUT_TOK_RE.search(head) if (is_pr_head and m_in and m_ts) else None
                            m_si = _FAST_STEP_IDX_RE.search(head) if (is_pr_head and m_in and m_ts) else None
                            m_mod = _FAST_MODEL_RE.search(head) if (is_pr_head and m_in and m_ts) else None
                            fast_complete = (
                                is_pr_head
                                and (m_in is not None)
                                and (m_ts is not None)
                                and (m_cr is not None or b'"cache_read_tokens"' not in raw_line)
                                and (m_out is not None or b'"output_tokens"' not in raw_line)
                                and (m_si is not None or b'"step_index"' not in raw_line)
                                and (m_mod is not None or b'"model"' not in raw_line)
                            )
                            if fast_complete:
                                assert m_in is not None and m_ts is not None
                                ts_v = parse_iso_timestamp(m_ts.group(1))
                                if ts_v is None or ts_v < hist_cutoff:
                                    pending_cp = False
                                    continue
                                if ts_v >= upper_hist_ts + 60.0:
                                    break
                                raw_steps.append(
                                    _RawStepSlot(
                                        step_index=int(m_si.group(1)) if m_si else len(raw_steps),
                                        timestamp=ts_v,
                                        model=m_mod.group(1) if m_mod else "",
                                        input_tokens=int(m_in.group(1)),
                                        cache_read_tokens=int(m_cr.group(1)) if m_cr else 0,
                                        output_tokens=int(m_out.group(1)) if m_out else 0,
                                        after_checkpoint=pending_cp,
                                        after_revert=False,
                                    )
                                )
                                pending_cp = False
                            else:
                                try:
                                    obj = json.loads(raw_line.decode("utf-8", errors="replace"))
                                except (ValueError, TypeError):
                                    continue
                                if not isinstance(obj, dict) or obj.get("type") != "PLANNER_RESPONSE" or "input_tokens" not in obj:
                                    continue
                                ts_v = parse_iso_timestamp(str(obj.get("created_at", "") or ""))
                                if ts_v is None or ts_v < hist_cutoff:
                                    pending_cp = False
                                    continue
                                if ts_v >= upper_hist_ts + 60.0:
                                    break
                                raw_steps.append(
                                    _RawStepSlot(
                                        step_index=obj.get("step_index", len(raw_steps)),
                                        timestamp=ts_v,
                                        model=str(obj.get("model", "") or ""),
                                        input_tokens=int(obj.get("input_tokens", 0) or 0),
                                        cache_read_tokens=int(obj.get("cache_read_tokens", 0) or 0),
                                        output_tokens=int(obj.get("output_tokens", 0) or 0),
                                        after_checkpoint=pending_cp,
                                        after_revert=False,
                                    )
                                )
                                pending_cp = False
                except OSError:
                    continue
            if not raw_steps:
                continue
            has_prior = any(hist_cutoff <= float(r.get("timestamp", 0.0) or 0.0) < upper_hist_ts for r in raw_steps)
            if not has_prior:
                continue
            processed_hist_convs += 1
            if processed_hist_convs > 240:
                break
            is_sub_hist = self._is_subagent_conv(cid, has_ue_h, has_sm_h)
            steps = classify_steps(
                raw_steps,
                idle_rewarm_sec=idle_sec,
                min_cacheable_tokens=min_cache_tok,
                account_switches=hist_switches,
                rule_change_timestamps=hist_rules,
                enum_map=self._model_enum_map,
                use_model_adaptive_idle=True,
            )
            consec = 0
            win10: Deque[str] = deque(maxlen=10)
            prev_acct_low = ""
            for st_rec in steps:
                acct = self._ledger.attribute_timestamp(
                    st_rec.timestamp,
                    hist_timeline,
                    fallback_label=fallback_label,
                    _times_cache=tl_times,
                )
                acct_low = acct.lower() if acct else ""
                if st_rec.is_account_switch or (acct_low and prev_acct_low and acct_low != prev_acct_low):
                    consec = 0
                    win10.clear()
                if acct_low:
                    prev_acct_low = acct_low

                win10.append(st_rec.classification)
                is_t1_step = False
                if st_rec.classification == "abnormal_miss":
                    consec += 1
                    if consec >= T1_CONSEC_MISS_THRESHOLD:
                        is_t1_step = True
                    else:
                        abn_10 = sum(1 for c_cls in win10 if c_cls == "abnormal_miss")
                        hit_10 = sum(1 for c_cls in win10 if c_cls == "hit")
                        cach_10 = abn_10 + hit_10
                        if abn_10 >= 4 and cach_10 >= 4 and (hit_10 / float(cach_10)) < 0.5:
                            is_t1_step = True
                else:
                    consec = 0

                if not (hist_cutoff <= st_rec.timestamp < upper_hist_ts):
                    continue
                if not acct_low:
                    continue
                res_m = resolve_model_label(st_rec.model, enum_map=self._model_enum_map) if st_rec.model else ""
                is_lt = is_step_discount_light_model(res_m) if res_m else False
                is_p3 = (self._classify_model_pool(res_m, st_rec.model) == "3p") if res_m else False
                acct_all_events.setdefault(acct_low, []).append(
                    (
                        st_rec.timestamp,
                        is_t1_step,
                        cid,
                        is_sub_hist,
                        st_rec.classification == "hit",
                        st_rec.classification == "abnormal_miss",
                        is_lt,
                        is_p3,
                        int(st_rec.input_tokens),
                    )
                )

        for acct_low, ev_all in acct_all_events.items():
            ev_all.sort(key=lambda x: x[0])
            acct_tier = (
                self._ledger.get_account_tier(acct_low)
                if hasattr(self._ledger, "get_account_tier")
                else ""
            )
            deg_min = _tier_deg_min(acct_tier)

            main_hit_ts: List[float] = []
            main_hit_cids: List[str] = []
            main_abn_ts: List[float] = []
            main_abn_cids: List[str] = []
            for ts_v, _is_t1, cid_e, is_sub_e, is_hit_e, is_abn_e, _is_lt, _is_p3, _uc in ev_all:
                if not is_sub_e:
                    if is_hit_e:
                        main_hit_ts.append(ts_v)
                        main_hit_cids.append(cid_e)
                    elif is_abn_e:
                        main_abn_ts.append(ts_v)
                        main_abn_cids.append(cid_e)

            hmap: Dict[int, Dict[str, Any]] = {}
            hk_t1_events: Dict[int, List[Tuple[float, str, int]]] = {}
            left = 0
            for idx_e, (ts_v, is_t1, cid_e, is_sub_e, _is_hit, _is_abn, is_lt, is_p3, uc_tok) in enumerate(ev_all):
                while left < idx_e and (ts_v - ev_all[left][0]) > 86400.0:
                    left += 1
                win_24h_load = idx_e - left + 1
                hk = int(ts_v // 3600)
                slot = hmap.get(hk)
                if slot is None:
                    slot = {
                        "steps": 0,
                        "degraded": False,
                        "degraded_24h_at": None,
                        "dk": "",
                        "m": 0,
                        "sub": 0,
                        "lt": 0,
                        "p3": 0,
                        "uc_raw": 0,
                    }
                    hmap[hk] = slot
                slot["steps"] += 1
                if is_sub_e:
                    slot["sub"] += 1
                else:
                    slot["m"] += 1
                if is_lt:
                    slot["lt"] += 1
                if is_p3:
                    slot["p3"] += 1
                slot["uc_raw"] += uc_tok
                if is_t1:
                    hk_t1_events.setdefault(hk, []).append((ts_v, cid_e, win_24h_load))

            t1_single_hours: set[int] = set()
            for hk, t1_list in hk_t1_events.items():
                slot = hmap[hk]
                t1_cids = {c for _, c, _ in t1_list}
                is_isolated_single = False
                if len(t1_cids) == 1:
                    culprit_cid = next(iter(t1_cids))
                    t1_ts = max(t for t, _, _ in t1_list)
                    lo_w = t1_ts - 120.0
                    hi_w = t1_ts + 600.0
                    hi_l = bisect.bisect_left(main_hit_ts, lo_w)
                    hi_r = bisect.bisect_right(main_hit_ts, hi_w)
                    other_hits = 0
                    other_hits_after = 0
                    for j in range(hi_l, hi_r):
                        if main_hit_cids[j] != culprit_cid:
                            other_hits += 1
                            if main_hit_ts[j] >= t1_ts:
                                other_hits_after += 1
                    if other_hits_after >= 1:
                        ab_l = bisect.bisect_left(main_abn_ts, lo_w)
                        ab_r = bisect.bisect_right(main_abn_ts, hi_w)
                        other_abns = sum(1 for j in range(ab_l, ab_r) if main_abn_cids[j] != culprit_cid)
                        if other_hits >= 10 or (other_hits / float(other_hits + other_abns)) >= 0.80:
                            is_isolated_single = True
                if is_isolated_single:
                    t1_single_hours.add(hk)
                    slot["degraded"] = False
                    slot["dk"] = "t1_single"
                    slot["degraded_24h_at"] = None
                else:
                    slot["degraded"] = True
                    slot["dk"] = "t1_multi"
                    for _, _, load_v in t1_list:
                        slot["degraded_24h_at"] = _pick_preferred_deg_at(
                            slot["degraded_24h_at"], load_v, deg_min=deg_min
                        )

            for slot in hmap.values():
                uc_raw_v = int(slot.pop("uc_raw", 0) or 0)
                slot["uc"] = int(round(uc_raw_v / 1000.0))

            day_events: Dict[str, List[bool]] = {}
            for ts_v, is_t1, _cid_e, _is_sub, _is_hit, _is_abn, _is_lt, _is_p3, _uc in ev_all:
                if ts_v < today_start:
                    d_str = datetime.datetime.fromtimestamp(ts_v).strftime("%Y-%m-%d")
                    if d_str < today_str:
                        eff_t1 = bool(is_t1 and (int(ts_v // 3600) not in t1_single_hours))
                        day_events.setdefault(d_str, []).append(eff_t1)

            if hmap:
                hist_hourly[acct_low] = hmap
            for d_str, flags in day_events.items():
                total_s = len(flags)
                deg_at: Optional[int] = None
                for step_ord, is_t1 in enumerate(flags, 1):
                    if is_t1:
                        deg_at = _pick_preferred_deg_at(deg_at, step_ord, deg_min=deg_min)
                        if deg_at is not None and deg_at >= deg_min:
                            break
                profiles.setdefault(acct_low, {})[d_str] = {
                    "safe_steps": total_s if deg_at is None else max(0, deg_at - 1),
                    "max_steps": total_s,
                    "degraded_at": deg_at,
                }

        self._hist_daily_profiles_cache_key = cache_key
        self._hist_daily_profiles_cache_ts = now
        self._hist_daily_profiles_cache = profiles
        self._hist_hourly_buckets_cache = hist_hourly
        return profiles

    def _iter_recent_transcripts(
        self,
        lookback_cutoff: float,
        today_start: float,
        max_older: int = 16,
        hot_cutoff: Optional[float] = None,
    ) -> List[Tuple[str, Path, Tuple[int, int]]]:
        if not self.brain_dir.is_dir():
            return []
        eff_hot_cutoff = min(today_start, float(hot_cutoff)) if hot_cutoff is not None else today_start
        today_items: List[Tuple[float, str, str, Tuple[int, int]]] = []
        older_items: List[Tuple[float, str, str, Tuple[int, int]]] = []
        join = os.path.join
        stat = os.stat
        try:
            with os.scandir(self.brain_dir) as it:
                for idx_dir, entry in enumerate(it):
                    if (idx_dir & 15) == 0:
                        self._maybe_yield_for_ui()
                    if not entry.is_dir():
                        continue
                    tp_str = join(entry.path, ".system_generated", "logs", "transcript.jsonl")
                    try:
                        st = stat(tp_str)
                    except OSError:
                        continue
                    if st.st_size <= 0 or st.st_mtime < lookback_cutoff:
                        continue
                    stamp = (st.st_mtime_ns, st.st_size)
                    if st.st_mtime >= eff_hot_cutoff:
                        today_items.append((st.st_mtime, entry.name, tp_str, stamp))
                    else:
                        older_items.append((st.st_mtime, entry.name, tp_str, stamp))
        except OSError:
            return []

        today_items.sort(key=lambda item: item[0], reverse=True)
        older_items.sort(key=lambda item: item[0], reverse=True)
        merged = today_items + older_items[:max(16, int(max_older))]
        return [(cid, Path(tp_str), stamp) for _, cid, tp_str, stamp in merged]

    def _get_local_media_size_cached(self, uri: str) -> int:
        """Resolve local media URI/path to regular-file byte size with bounded LRU (1024); strictly blocks UNC/null/devices."""
        raw = (uri or "").strip()
        if not raw:
            return 0
        cached = self._media_size_cache.get(raw)
        if cached is not None:
            self._media_size_cache.move_to_end(raw)
            return cached

        size_bytes = 0
        local_path = ""
        if "\x00" not in raw and not raw.startswith("\\\\") and not raw.startswith("//"):
            cand = ""
            if raw.lower().startswith("file:"):
                try:
                    parsed_u = urllib.parse.urlparse(raw)
                    host = (parsed_u.netloc or "").strip().lower()
                    if host in ("", "localhost"):
                        p = urllib.parse.unquote(parsed_u.path or "")
                        if len(p) >= 3 and p[0] == "/" and p[2] == ":":
                            p = p[1:]
                        cand = p
                except ValueError:
                    cand = ""
            else:
                cand = raw
            # Strict Windows drive-letter absolute path allowlist (blocks file:///%5c..., UNC, device paths, and null bytes)
            if (
                cand
                and "\x00" not in cand
                and len(cand) >= 3
                and cand[0].isascii()
                and cand[0].isalpha()
                and cand[1] == ":"
                and cand[2] in ("/", "\\")
            ):
                local_path = cand

        if local_path:
            try:
                st = os.stat(local_path)
                if stat.S_ISREG(st.st_mode) and st.st_size > 0:
                    size_bytes = int(st.st_size)
            except (OSError, ValueError):
                size_bytes = 0

        self._media_size_cache[raw] = size_bytes
        self._media_size_cache.move_to_end(raw)
        while len(self._media_size_cache) > 1024:
            self._media_size_cache.popitem(last=False)
        return size_bytes

    def get_last_user_input_ts(self, conv_id: str) -> float:
        """Return latest real human USER_INPUT timestamp (excluding communication-core envelopes)."""
        st = self._transcript_inc_state.get(conv_id)
        if not st:
            return 0.0
        try:
            return float(st.get("last_user_input_ts", 0.0) or 0.0)
        except (TypeError, ValueError):
            return 0.0

    def _read_transcript_cached(
        self,
        conv_id: str,
        tp: Path,
        prefetched_stamp: Optional[Tuple[int, int]] = None,
        lookback_cutoff: float = 0.0,
        retain_cache: bool = True,
    ) -> Tuple[List[Any], bool, bool]:
        if prefetched_stamp is not None:
            stamp = prefetched_stamp
            fallback_mtime = prefetched_stamp[0] / 1_000_000_000.0
        else:
            try:
                st = tp.stat()
            except OSError:
                self._transcript_cache.pop(conv_id, None)
                self._transcript_inc_state.pop(conv_id, None)
                self._transcript_error_ts.pop(conv_id, None)
                self._transcript_tail_meta.pop(conv_id, None)
                return [], False, False
            stamp = (st.st_mtime_ns, st.st_size)
            fallback_mtime = st.st_mtime

        cached = self._transcript_cache.get(conv_id)
        prev_inc_meta = self._transcript_inc_state.get(conv_id)
        prev_truncated = bool(prev_inc_meta.get("truncated_head", False)) if isinstance(prev_inc_meta, dict) else False
        prev_covered_from = float(prev_inc_meta.get("covered_from_ts", 0.0) or 0.0) if isinstance(prev_inc_meta, dict) else 0.0
        cache_covers = (not prev_truncated) or (
            lookback_cutoff > 0.0 and prev_covered_from > 0.0 and prev_covered_from <= lookback_cutoff
        )
        if cached is not None and cached[0] == stamp and cache_covers:
            self._transcript_cache.move_to_end(conv_id)
            if conv_id in self._transcript_inc_state:
                self._transcript_inc_state.move_to_end(conv_id)
            if conv_id in self._transcript_error_ts:
                self._transcript_error_ts.move_to_end(conv_id)
            if conv_id in self._transcript_tail_meta:
                self._transcript_tail_meta.move_to_end(conv_id)
            return cached[1], cached[2], cached[3]

        def _parse_lines_into(
            raw_lines: List[bytes],
            state: Dict[str, Any],
        ) -> bool:
            parsed_l: List[Any] = state["parsed"]
            error_l: List[Tuple[float, str, int, int, int]] = state["error_ts_list"]
            u_snaps_l: List[Tuple[float, int, int, int]] = state["user_input_snaps"]
            has_u: bool = state["has_user_explicit"]
            has_sub: bool = state["has_subagent_marker"]
            pend_cp: bool = state["pending_checkpoint"]
            pend_cp_si: Optional[int] = state["pending_cp_si"]
            pend_rev: bool = state["pending_revert"]
            seen_pi: Optional[int] = state["seen_planner_idx"]
            min_ts: float = state["min_step_ts"]
            max_ts: float = state["max_step_ts"]
            last_ctx: int = state["last_known_ctx"]
            act_media: List[Tuple[int, str, int, int]] = state["active_media"]
            act_media_keys: set[Tuple[int, str]] = state["active_media_keys"]
            act_media_bytes: int = state["active_media_bytes_total"]
            last_err_ts: float = state["last_error_ts"]
            last_u_si: Optional[int] = state["last_user_si"]
            last_human_u_ts: float = float(state.get("last_user_input_ts", 0.0) or 0.0)
            did_revert = False

            def _canon_media_key(raw_uri: str) -> str:
                u = str(raw_uri or "").strip()
                if u.lower().startswith("file:"):
                    try:
                        parsed_u = urllib.parse.urlparse(u)
                        if parsed_u.netloc in ("", "localhost"):
                            p = urllib.parse.unquote(parsed_u.path or "")
                            if len(p) >= 3 and p[0] == "/" and p[2] == ":":
                                p = p[1:]
                            u = p
                    except ValueError:
                        pass
                u = u.replace("\\", "/")
                return u.lower() if os.name == "nt" else u

            def _compute_media_totals() -> Tuple[int, int, int, int, int, int]:
                if not act_media:
                    return 0, 0, 0, 0, 0, 0
                seen: Dict[str, Tuple[int, int]] = {}
                for item_m in act_media:
                    if len(item_m) >= 4:
                        _si, ckey, cat, sz = item_m[0], item_m[1], item_m[2], item_m[3]
                    else:
                        _si, ckey, sz = item_m[0], item_m[1], item_m[2]
                        cat = classify_media_category("", ckey)
                    prev = seen.get(ckey)
                    if prev is None or sz > prev[1]:
                        seen[ckey] = (cat, sz)
                tot_b = 0
                img = vid = aud = doc = 0
                for cat, sz in seen.values():
                    tot_b += sz
                    if cat == MEDIA_CAT_IMAGE:
                        img += 1
                    elif cat == MEDIA_CAT_VIDEO:
                        vid += 1
                    elif cat == MEDIA_CAT_AUDIO:
                        aud += 1
                    else:
                        doc += 1
                return len(seen), tot_b, img, vid, aud, doc

            def _append_media_items(m_step_idx: int, media_list: Any) -> None:
                nonlocal act_media_bytes
                if not isinstance(media_list, list):
                    return
                for m_item in media_list:
                    if not isinstance(m_item, dict):
                        continue
                    uri = str(m_item.get("uri", "") or "").strip()
                    if not uri:
                        continue
                    canon = _canon_media_key(uri)
                    mkey = (m_step_idx, canon)
                    if mkey in act_media_keys:
                        continue
                    act_media_keys.add(mkey)
                    mime = str(m_item.get("mime_type") or m_item.get("mimeType") or "")
                    cat = classify_media_category(mime, uri)
                    sz = self._get_local_media_size_cached(uri)
                    act_media.append((m_step_idx, canon, cat, sz))
                    if len(act_media) > 256:
                        oldest_idx = min(range(len(act_media)), key=lambda i: (act_media[i][0], act_media[i][1]))
                        old_m = act_media.pop(oldest_idx)
                        act_media_keys.discard((old_m[0], old_m[1]))
                act_media_bytes = _compute_media_totals()[1]

            for raw_line in raw_lines:
                if not raw_line:
                    continue
                head_prefix = raw_line[:512]
                if not has_u and b'"USER_EXPLICIT"' in head_prefix:
                    has_u = True
                if not has_sub and (
                    b'"SUBAGENT"' in head_prefix
                    or b'"SWARM"' in head_prefix
                    or b"[swarm]" in head_prefix
                    or b'"source":"AGENT"' in head_prefix
                    or b'"source": "AGENT"' in head_prefix
                    or (b'"SYSTEM_MESSAGE"' in head_prefix and b"[Message] timestamp=" in raw_line[:1024])
                ):
                    has_sub = True

                has_pr = (
                    b'"type":"PLANNER_RESPONSE"' in head_prefix
                    or b'"type": "PLANNER_RESPONSE"' in head_prefix
                    or (b'"type"' not in head_prefix and b'"PLANNER_RESPONSE"' in raw_line)
                )
                if not has_pr and b'"ERROR_MESSAGE"' in head_prefix:
                    try:
                        err_obj = json.loads(raw_line.decode("utf-8", errors="replace"))
                        if isinstance(err_obj, dict) and err_obj.get("type") == "ERROR_MESSAGE":
                            ets = parse_iso_timestamp(str(err_obj.get("created_at", "") or ""))
                            if ets is not None:
                                ec = str(err_obj.get("content", "") or "")[:160].lower()
                                m_cnt_e, m_bytes_e, *_ = _compute_media_totals()
                                error_l.append((ets, ec, m_cnt_e, m_bytes_e, last_ctx))
                                if ets > last_err_ts:
                                    last_err_ts = ets
                            else:
                                last_err_ts = max(last_err_ts, max_ts if max_ts > 0.0 else fallback_mtime)
                            continue
                    except (ValueError, TypeError):
                        pass

                if not has_pr and b'"CHECKPOINT"' in head_prefix:
                    try:
                        chk_obj = json.loads(raw_line.decode("utf-8", errors="replace"))
                        if isinstance(chk_obj, dict) and chk_obj.get("type") == "CHECKPOINT":
                            pend_cp = True
                            chk_si = chk_obj.get("step_index")
                            pend_cp_si = chk_si if isinstance(chk_si, int) else None
                            pend_rev = False
                            last_err_ts = 0.0
                            act_media.clear()
                            act_media_keys.clear()
                            act_media_bytes = 0
                            last_ctx = 0
                            continue
                    except (ValueError, TypeError):
                        pass

                if not has_pr and b'"USER_INPUT"' in head_prefix:
                    try:
                        u_obj = json.loads(raw_line.decode("utf-8", errors="replace"))
                    except (ValueError, TypeError):
                        continue
                    if isinstance(u_obj, dict) and u_obj.get("type") == "USER_INPUT":
                        u_si = u_obj.get("step_index")
                        u_ts = parse_iso_timestamp(str(u_obj.get("created_at", "") or ""))
                        is_error_resend_user = (
                            isinstance(u_si, int)
                            and last_u_si is not None
                            and u_si == last_u_si
                            and last_err_ts > 0.0
                            and (u_ts is None or (u_ts >= last_err_ts - 5.0 and (u_ts - last_err_ts) <= 30.0))
                        )
                        if (
                            not is_error_resend_user
                            and isinstance(u_si, int)
                            and u_ts is not None
                            and (max_ts <= 0.0 or u_ts >= max_ts - 5.0)
                            and (
                                (seen_pi is not None and u_si <= seen_pi)
                                or (pend_cp and pend_cp_si is not None and u_si <= pend_cp_si)
                            )
                        ):
                            pend_rev = True
                            did_revert = True
                            if pend_cp and (pend_cp_si is None or u_si <= pend_cp_si):
                                pend_cp = False
                                pend_cp_si = None
                            seen_pi = u_si
                            if u_ts > max_ts:
                                max_ts = u_ts
                            act_media = [m for m in act_media if m[0] < u_si]
                            act_media_keys = {(m[0], m[1]) for m in act_media}
                            act_media_bytes = _compute_media_totals()[1]
                            prev_ctx = 0
                            for prev_r in reversed(parsed_l):
                                p_si = prev_r.step_index if isinstance(prev_r, _RawStepSlot) else prev_r.get("step_index")
                                if isinstance(p_si, int) and p_si < u_si:
                                    p_in = prev_r.input_tokens if isinstance(prev_r, _RawStepSlot) else int(prev_r.get("input_tokens", 0) or 0)
                                    p_cr = prev_r.cache_read_tokens if isinstance(prev_r, _RawStepSlot) else int(prev_r.get("cache_read_tokens", 0) or 0)
                                    prev_ctx = int(p_in) + int(p_cr)
                                    break
                            last_ctx = prev_ctx
                        is_ooo_user_entry = (
                            isinstance(u_si, int)
                            and seen_pi is not None
                            and u_si < seen_pi
                            and u_ts is not None
                            and max_ts > 0.0
                            and u_ts < max_ts - 5.0
                        )
                        if not is_error_resend_user and not is_ooo_user_entry:
                            last_err_ts = 0.0
                        if isinstance(u_si, int) and not is_ooo_user_entry:
                            last_u_si = u_si
                        if u_obj.get("media") and not is_ooo_user_entry:
                            _append_media_items(int(u_si) if isinstance(u_si, int) else (seen_pi or 0), u_obj.get("media"))
                        if u_ts is not None and not is_ooo_user_entry:
                            m_cnt_u, m_bytes_u, *_ = _compute_media_totals()
                            u_snaps_l.append((u_ts, m_cnt_u, m_bytes_u, last_ctx))
                            if _is_real_human_user_input(raw_line) and u_ts > last_human_u_ts:
                                last_human_u_ts = u_ts
                        continue

                if not has_pr:
                    # Allow GENERIC / MEDIA / ATTACHMENT / untyped lines carrying top-level "media";
                    # skip RUN_COMMAND / TOOL_RESULT / VIEW_FILE / COMMAND_STATUS / THINKING etc.
                    if b'"media"' in raw_line:
                        head_t = raw_line[:384]
                        is_allowed_media_type = (
                            b'"type":"GENERIC"' in head_t
                            or b'"type": "GENERIC"' in head_t
                            or b'"type":"MEDIA"' in head_t
                            or b'"type": "MEDIA"' in head_t
                            or b'"type":"ATTACHMENT"' in head_t
                            or b'"type": "ATTACHMENT"' in head_t
                            or b'"type"' not in head_t
                        )
                        if not is_allowed_media_type:
                            continue
                        m_obj: Optional[Dict[str, Any]] = None
                        if len(raw_line) <= 262144:
                            try:
                                loaded = json.loads(raw_line.decode("utf-8", errors="replace"))
                                if isinstance(loaded, dict):
                                    m_obj = loaded
                            except (ValueError, TypeError):
                                m_obj = None
                        else:
                            # Oversized GENERIC line (>256 KiB): extract trailing "media":[...] without giant DOM
                            tail_chunk = raw_line[-16384:]
                            m_pos = tail_chunk.rfind(b'"media"')
                            if m_pos >= 0:
                                br_pos = tail_chunk.find(b"[", m_pos)
                                end_pos = tail_chunk.rfind(b"]")
                                if br_pos >= 0 and end_pos > br_pos:
                                    try:
                                        med_arr = json.loads(tail_chunk[br_pos : end_pos + 1].decode("utf-8", errors="replace"))
                                        if isinstance(med_arr, list):
                                            h_str = head_t.decode("utf-8", errors="replace")
                                            m_si_m = _FAST_STEP_IDX_RE.search(h_str)
                                            m_ts_m = _FAST_CREATED_AT_RE.search(h_str)
                                            m_obj = {
                                                "step_index": int(m_si_m.group(1)) if m_si_m else None,
                                                "created_at": m_ts_m.group(1) if m_ts_m else "",
                                                "media": med_arr,
                                            }
                                    except (ValueError, TypeError):
                                        m_obj = None
                        if isinstance(m_obj, dict) and m_obj.get("media"):
                            m_si = m_obj.get("step_index")
                            m_ts = parse_iso_timestamp(str(m_obj.get("created_at", "") or ""))
                            is_ooo_media = (
                                isinstance(m_si, int)
                                and seen_pi is not None
                                and m_si < seen_pi
                                and m_ts is not None
                                and max_ts > 0.0
                                and m_ts < max_ts - 5.0
                            )
                            if not is_ooo_media:
                                _append_media_items(int(m_si) if isinstance(m_si, int) else (seen_pi or 0), m_obj.get("media"))
                    continue

                if b'"input_tokens"' not in raw_line:
                    continue

                # 640B scalar fast-path (mirrors history daily profile parser; skips 98%+ large JSON blobs)
                fast_parsed = False
                ts = fallback_mtime
                raw_si: Any = None
                inp_tok = 0
                cr_tok = 0
                out_tok = 0
                model_str = ""
                if b'"media"' not in raw_line:
                    head_raw = raw_line[:640].decode("utf-8", errors="replace")
                    head = self._extract_head_before_blobs(head_raw, 640)
                    is_pr_head = ('"type":"PLANNER_RESPONSE"' in head) or ('"type": "PLANNER_RESPONSE"' in head)
                    m_in = _FAST_IN_TOK_RE.search(head) if is_pr_head else None
                    m_ts = _FAST_CREATED_AT_RE.search(head) if is_pr_head else None
                    m_cr = _FAST_CR_TOK_RE.search(head) if (is_pr_head and m_in) else None
                    m_out = _FAST_OUT_TOK_RE.search(head) if (is_pr_head and m_in) else None
                    m_si = _FAST_STEP_IDX_RE.search(head) if (is_pr_head and m_in) else None
                    m_mod = _FAST_MODEL_RE.search(head) if (is_pr_head and m_in) else None
                    if (
                        is_pr_head
                        and (m_in is not None)
                        and (m_ts is not None or b'"created_at"' not in raw_line)
                        and (m_cr is not None or b'"cache_read_tokens"' not in raw_line)
                        and (m_out is not None or b'"output_tokens"' not in raw_line)
                        and (m_si is not None or b'"step_index"' not in raw_line)
                        and (m_mod is not None or b'"model"' not in raw_line)
                    ):
                        ts = (parse_iso_timestamp(m_ts.group(1)) if m_ts is not None else None) or fallback_mtime
                        raw_si = int(m_si.group(1)) if m_si is not None else None
                        inp_tok = int(m_in.group(1))
                        cr_tok = int(m_cr.group(1)) if m_cr is not None else 0
                        out_tok = int(m_out.group(1)) if m_out is not None else 0
                        model_str = m_mod.group(1) if m_mod is not None else ""
                        fast_parsed = True

                if not fast_parsed:
                    try:
                        obj = json.loads(raw_line.decode("utf-8", errors="replace"))
                    except (ValueError, TypeError):
                        continue
                    if not isinstance(obj, dict) or obj.get("type") != "PLANNER_RESPONSE" or "input_tokens" not in obj:
                        continue
                    ts = parse_iso_timestamp(str(obj.get("created_at", "") or "")) or fallback_mtime
                    raw_si = obj.get("step_index")
                    inp_tok = int(obj.get("input_tokens", 0) or 0)
                    cr_tok = int(obj.get("cache_read_tokens", 0) or 0)
                    out_tok = int(obj.get("output_tokens", 0) or 0)
                    model_str = str(obj.get("model", "") or "")

                tot_tok = inp_tok + cr_tok
                is_rev = pend_rev
                is_err_retry_flag = False
                if isinstance(raw_si, int):
                    if is_rev:
                        seen_pi = raw_si
                        if ts > max_ts:
                            max_ts = ts
                    elif (
                        seen_pi is not None
                        and raw_si <= seen_pi
                        and (max_ts <= 0.0 or ts >= max_ts - 5.0)
                    ):
                        is_ckpt_rebuild = pend_cp and (pend_cp_si is None or raw_si >= pend_cp_si)
                        is_error_retry_pr = (
                            raw_si == seen_pi
                            and last_err_ts > 0.0
                            and ts >= last_err_ts - 5.0
                            and (ts - last_err_ts) <= 30.0
                        )
                        is_same_si_eq_ctx_cr = (
                            raw_si == seen_pi
                            and cr_tok > 0
                            and last_ctx > 0
                            and abs(tot_tok - last_ctx) <= max(2048, int(last_ctx * 0.02))
                        )
                        if is_ckpt_rebuild:
                            seen_pi = raw_si
                            if ts > max_ts:
                                max_ts = ts
                        elif is_error_retry_pr or is_same_si_eq_ctx_cr:
                            is_err_retry_flag = bool(is_error_retry_pr)
                            if ts > max_ts:
                                max_ts = ts
                        else:
                            is_rev = True
                            did_revert = True
                            seen_pi = raw_si
                            if ts > max_ts:
                                max_ts = ts
                            act_media = [m for m in act_media if m[0] < raw_si]
                            act_media_keys = {(m[0], m[1]) for m in act_media}
                            act_media_bytes = _compute_media_totals()[1]
                    elif seen_pi is None or (raw_si > seen_pi and ts >= max_ts - 60.0):
                        seen_pi = raw_si
                        if ts > max_ts:
                            max_ts = ts
                elif ts > max_ts:
                    max_ts = ts

                is_ooo_planner = (
                    isinstance(raw_si, int)
                    and seen_pi is not None
                    and raw_si < seen_pi
                    and max_ts > 0.0
                    and ts > 0.0
                    and ts < max_ts - 5.0
                )
                if ts > 0.0:
                    if min_ts <= 0.0 or ts < min_ts:
                        min_ts = ts
                    if ts > max_ts:
                        max_ts = ts
                m_cnt_p, m_bytes_p, m_img_p, m_vid_p, m_aud_p, m_doc_p = _compute_media_totals()
                act_media_bytes = m_bytes_p
                parsed_l.append(
                    _RawStepSlot(
                        step_index=raw_si if raw_si is not None else len(parsed_l),
                        timestamp=ts,
                        model=model_str,
                        input_tokens=inp_tok,
                        cache_read_tokens=cr_tok,
                        output_tokens=out_tok,
                        after_checkpoint=False if is_ooo_planner else pend_cp,
                        after_revert=False if is_ooo_planner else is_rev,
                        active_media_count=m_cnt_p,
                        active_media_bytes=m_bytes_p,
                        active_media_images=m_img_p,
                        active_media_videos=m_vid_p,
                        active_media_audios=m_aud_p,
                        active_media_docs=m_doc_p,
                        is_error_retry=is_err_retry_flag,
                    )
                )
                if not is_ooo_planner:
                    last_ctx = tot_tok
                    pend_cp = False
                    pend_cp_si = None
                    pend_rev = False
                    last_err_ts = 0.0

            state["has_user_explicit"] = has_u
            state["has_subagent_marker"] = has_sub
            state["pending_checkpoint"] = pend_cp
            state["pending_cp_si"] = pend_cp_si
            state["pending_revert"] = pend_rev
            state["seen_planner_idx"] = seen_pi
            state["min_step_ts"] = min_ts
            state["max_step_ts"] = max_ts
            state["last_known_ctx"] = last_ctx
            state["active_media"] = act_media
            state["active_media_keys"] = act_media_keys
            state["active_media_bytes_total"] = act_media_bytes
            state["last_error_ts"] = last_err_ts
            state["last_user_si"] = last_u_si
            state["last_user_input_ts"] = last_human_u_ts
            return did_revert

        inc_state: Optional[Dict[str, Any]] = None
        inc_done = False
        new_offset = 0
        new_tail_sig = b""
        prev_inc = self._transcript_inc_state.get(conv_id)

        try:
            with tp.open("rb") as fh:
                old_offset = int(prev_inc.get("parsed_offset", 0)) if prev_inc is not None else 0
                prev_size = int(prev_inc.get("size", 0)) if prev_inc is not None else 0
                prev_tail_sig: bytes = prev_inc.get("tail_sig", b"") if prev_inc is not None else b""
                # Strictly require file growth past old_offset (or completion of a prior half-line) AND matching 64B tail_sig
                # so same-size or variable-length full rewrites NEVER reuse stale cached steps!
                if (
                    cached is not None
                    and prev_inc is not None
                    and cache_covers
                    and old_offset > 0
                    and prev_tail_sig
                    and stamp[1] > old_offset
                    and (stamp[1] > prev_size or prev_size > old_offset)
                ):
                    sig_len = len(prev_tail_sig)
                    try:
                        fh.seek(max(0, old_offset - sig_len))
                        actual_sig = fh.read(sig_len)
                    except OSError:
                        actual_sig = b""
                    if actual_sig == prev_tail_sig and actual_sig.endswith(b"\n"):
                        chunk = fh.read()
                        last_nl = chunk.rfind(b"\n")
                        if last_nl == -1:
                            # Only a half-written line without trailing newline: NEVER consume half-line!
                            self._transcript_cache[conv_id] = (stamp, cached[1], cached[2], cached[3])
                            self._transcript_cache.move_to_end(conv_id)
                            prev_inc["size"] = stamp[1]
                            self._transcript_inc_state.move_to_end(conv_id)
                            return cached[1], cached[2], cached[3]
                        consumed = chunk[: last_nl + 1]
                        temp_state: Dict[str, Any] = {
                            "parsed": list(cached[1]),
                            "truncated_head": prev_truncated,
                            "covered_from_ts": prev_covered_from,
                            "error_ts_list": list(prev_inc["error_ts_list"]),
                            "user_input_snaps": list(prev_inc["user_input_snaps"]),
                            "has_user_explicit": bool(cached[2]),
                            "has_subagent_marker": bool(cached[3]),
                            "pending_checkpoint": bool(prev_inc["pending_checkpoint"]),
                            "pending_cp_si": prev_inc["pending_cp_si"],
                            "pending_revert": bool(prev_inc["pending_revert"]),
                            "seen_planner_idx": prev_inc["seen_planner_idx"],
                            "min_step_ts": float(prev_inc.get("min_step_ts", 0.0)),
                            "max_step_ts": float(prev_inc["max_step_ts"]),
                            "last_known_ctx": int(prev_inc["last_known_ctx"]),
                            "active_media": list(prev_inc["active_media"]),
                            "active_media_keys": set(prev_inc["active_media_keys"]),
                            "active_media_bytes_total": int(prev_inc["active_media_bytes_total"]),
                            "last_error_ts": float(prev_inc["last_error_ts"]),
                            "last_user_si": prev_inc["last_user_si"],
                            "last_user_input_ts": float(prev_inc.get("last_user_input_ts", 0.0) or 0.0),
                            "media_stat_floor": max(0.0, lookback_cutoff - 600.0) if lookback_cutoff > 0.0 else 0.0,
                        }
                        try:
                            did_rev = _parse_lines_into(consumed.splitlines(), temp_state)
                        except Exception:
                            did_rev = True
                        if not did_rev:
                            inc_state = temp_state
                            new_offset = old_offset + len(consumed)
                            new_tail_sig = (prev_tail_sig + consumed)[-64:]
                            inc_done = True

                if not inc_done:
                    seek_start = 0
                    if lookback_cutoff > 0.0 and stamp[1] > _SEEK_THRESHOLD_BYTES:
                        seek_start = _binary_seek_cutoff_offset(fh, stamp[1], max(1.0, lookback_cutoff - 3600.0))
                    hdr_ue, hdr_sm = _probe_header_role_markers(fh, stamp[1]) if seek_start > 0 else (False, False)
                    fh.seek(seek_start)
                    tail_ring = bytearray()
                    consumed_offset = seek_start
                    full_state: Dict[str, Any] = {
                        "parsed": [],
                        "truncated_head": seek_start > 0,
                        "covered_from_ts": max(1.0, lookback_cutoff - 3600.0) if seek_start > 0 else 0.0,
                        "error_ts_list": [],
                        "user_input_snaps": [],
                        "has_user_explicit": hdr_ue,
                        "has_subagent_marker": hdr_sm,
                        "pending_checkpoint": False,
                        "pending_cp_si": None,
                        "pending_revert": False,
                        "seen_planner_idx": None,
                        "min_step_ts": 0.0,
                        "max_step_ts": 0.0,
                        "last_known_ctx": 0,
                        "active_media": [],
                        "active_media_keys": set(),
                        "active_media_bytes_total": 0,
                        "last_error_ts": 0.0,
                        "last_user_si": None,
                        "last_user_input_ts": 0.0,
                        "media_stat_floor": max(0.0, lookback_cutoff - 600.0) if lookback_cutoff > 0.0 else 0.0,
                    }
                    # Stream line-by-line instead of loading 190MB files into RAM at once.
                    unterminated_eof_parsed = False
                    for raw_line in fh:
                        if raw_line.endswith(b"\n"):
                            consumed_offset += len(raw_line)
                            if len(raw_line) >= 64:
                                tail_ring = bytearray(raw_line[-64:])
                            else:
                                tail_ring.extend(raw_line)
                                if len(tail_ring) > 64:
                                    del tail_ring[:-64]
                            _parse_lines_into([raw_line.rstrip(b"\r\n")], full_state)
                        else:
                            tr_strip = raw_line.strip()
                            if tr_strip.startswith(b"{") and tr_strip.endswith(b"}"):
                                try:
                                    json.loads(tr_strip.decode("utf-8", errors="replace"))
                                except (ValueError, TypeError):
                                    continue
                                unterminated_eof_parsed = True
                                _parse_lines_into([tr_strip], full_state)
                    new_offset = consumed_offset
                    new_tail_sig = b"" if unterminated_eof_parsed else bytes(tail_ring)
                    inc_state = full_state
        except OSError:
            return (cached[1], cached[2], cached[3]) if cached is not None else ([], False, False)

        assert inc_state is not None
        parsed: List[Any] = inc_state["parsed"]
        has_user_explicit: bool = inc_state["has_user_explicit"]
        has_subagent_marker: bool = inc_state["has_subagent_marker"]
        error_ts_list: List[Tuple[float, str, int, int, int]] = inc_state["error_ts_list"]
        user_input_snaps: List[Tuple[float, int, int, int]] = inc_state["user_input_snaps"]
        active_media: List[Tuple[int, str, int]] = inc_state["active_media"]
        active_media_bytes_total: int = inc_state["active_media_bytes_total"]
        last_known_ctx: int = inc_state["last_known_ctx"]

        if not retain_cache:
            return parsed, has_user_explicit, has_subagent_marker

        self._transcript_cache[conv_id] = (stamp, parsed, has_user_explicit, has_subagent_marker)
        self._transcript_cache.move_to_end(conv_id)
        is_trunc_head = bool(inc_state.get("truncated_head", False))
        cov_from = float(inc_state.get("covered_from_ts", 0.0) or 0.0)
        if is_trunc_head and cov_from <= 0.0 and parsed:
            cov_from = float(parsed[0].timestamp if isinstance(parsed[0], _RawStepSlot) else (parsed[0].get("timestamp", 0.0) or 0.0))
        self._transcript_inc_state[conv_id] = {
            "size": stamp[1],
            "parsed_offset": new_offset,
            "tail_sig": new_tail_sig,
            "truncated_head": is_trunc_head,
            "covered_from_ts": cov_from if is_trunc_head else 0.0,
            "error_ts_list": error_ts_list[-16:],
            "user_input_snaps": user_input_snaps[-16:],
            "pending_checkpoint": inc_state["pending_checkpoint"],
            "pending_cp_si": inc_state["pending_cp_si"],
            "pending_revert": inc_state["pending_revert"],
            "seen_planner_idx": inc_state["seen_planner_idx"],
            "min_step_ts": inc_state["min_step_ts"],
            "max_step_ts": inc_state["max_step_ts"],
            "last_known_ctx": last_known_ctx,
            "active_media": active_media,
            "active_media_keys": inc_state["active_media_keys"],
            "active_media_bytes_total": active_media_bytes_total,
            "last_error_ts": inc_state["last_error_ts"],
            "last_user_si": inc_state["last_user_si"],
            "last_user_input_ts": float(inc_state.get("last_user_input_ts", 0.0) or 0.0),
        }
        self._transcript_inc_state.move_to_end(conv_id)
        while len(self._transcript_cache) > _TRANSCRIPT_CACHE_CAP:
            # Evict strictly by oldest file mtime_ns (prevents descending-order scan LRU inversion from dropping the hottest conv!)
            evicted_cid = min(
                self._transcript_cache.keys(),
                key=lambda k: self._transcript_cache[k][0][0],
            )
            self._transcript_cache.pop(evicted_cid, None)
            self._transcript_inc_state.pop(evicted_cid, None)
            self._transcript_error_ts.pop(evicted_cid, None)
            self._transcript_tail_meta.pop(evicted_cid, None)
        while len(self._transcript_inc_state) > _TRANSCRIPT_CACHE_CAP:
            self._transcript_inc_state.popitem(last=False)
        if error_ts_list:
            self._transcript_error_ts[conv_id] = error_ts_list[-16:]
            self._transcript_error_ts.move_to_end(conv_id)
            while len(self._transcript_error_ts) > _TRANSCRIPT_CACHE_CAP:
                # Evict by oldest latest error timestamp rather than insertion order (prevents descending-scan LRU inversion)
                oldest_ecid = min(
                    self._transcript_error_ts.keys(),
                    key=lambda k: self._transcript_error_ts[k][-1][0] if self._transcript_error_ts[k] else 0.0,
                )
                self._transcript_error_ts.pop(oldest_ecid, None)
        else:
            self._transcript_error_ts.pop(conv_id, None)
        if user_input_snaps or active_media:
            uniq_keys = {m[1] for m in active_media}
            self._transcript_tail_meta[conv_id] = (
                user_input_snaps[-16:],
                len(uniq_keys),
                active_media_bytes_total,
                last_known_ctx,
            )
            self._transcript_tail_meta.move_to_end(conv_id)
            while len(self._transcript_tail_meta) > _TRANSCRIPT_CACHE_CAP:
                oldest_tcid = min(
                    self._transcript_tail_meta.keys(),
                    key=lambda k: self._transcript_tail_meta[k][0][-1][0] if self._transcript_tail_meta[k][0] else 0.0,
                )
                self._transcript_tail_meta.pop(oldest_tcid, None)
        else:
            self._transcript_tail_meta.pop(conv_id, None)
        return parsed, has_user_explicit, has_subagent_marker

    def _resolve_conversation_transcript(self, query: str) -> Optional[Tuple[str, Path]]:
        clean = (query or "").strip()
        if not clean or not self.brain_dir.is_dir():
            return None
        exact_tp = self.brain_dir / clean / ".system_generated" / "logs" / "transcript.jsonl"
        if exact_tp.is_file():
            return clean, exact_tp
        low = clean.lower()
        matches: List[Tuple[float, str, Path]] = []
        try:
            with os.scandir(self.brain_dir) as it:
                for entry in it:
                    if not entry.is_dir():
                        continue
                    if entry.name.lower().startswith(low):
                        tp = Path(entry.path) / ".system_generated" / "logs" / "transcript.jsonl"
                        try:
                            st = tp.stat()
                        except OSError:
                            continue
                        if st.st_size > 0:
                            matches.append((st.st_mtime, entry.name, tp))
        except OSError:
            return None
        if not matches:
            return None
        matches.sort(key=lambda item: item[0], reverse=True)
        return matches[0][1], matches[0][2]

    def read_conversation_detail(
        self,
        conversation_id: str,
        now_ts: Optional[float] = None,
        view_account: str = "",
        history_range: str = "30m",
    ) -> Optional[ConversationDetailReport]:
        """On-demand full-history report (context growth, TTFT, TPS, cache) for one conversation."""
        with self._lock:
            resolved = self._resolve_conversation_transcript(conversation_id)
            if resolved is None:
                return None
            conv_id, tp = resolved
            now = now_ts if now_ts is not None else time.time()
            raw_steps, has_user_explicit, has_subagent_marker = self._read_transcript_cached(
                conv_id, tp, retain_cache=False
            )
            if not raw_steps:
                return None

            today_start = datetime.datetime.fromtimestamp(now).replace(
                hour=0, minute=0, second=0, microsecond=0
            ).timestamp()
            first_ts = float(raw_steps[0].get("timestamp", 0.0) or 0.0)
            tl_since = min(today_start - 3600.0, first_ts or (now - 7 * 86400.0))
            switch_timestamps = self._ledger.get_switch_timestamps(tl_since)
            rule_timestamps = self._observe_and_get_rule_timestamps(now, since_ts=0.0)

            all_steps = self._classify_steps_cached(
                conv_id,
                raw_steps,
                switch_timestamps,
                rule_change_timestamps=rule_timestamps,
            )
            if not all_steps:
                return None

            gens = self._db_reader.read_full_history(conv_id)
            is_subagent = self._is_subagent_conv(conv_id, has_user_explicit, has_subagent_marker)
            aligned_gens = _align_steps_with_gen_history(all_steps, gens)
            all_steps, _ = reconcile_model_switches_from_gens(
                all_steps,
                aligned_gens,
                enum_map=self._model_enum_map,
            )

            raw_view = (view_account or "").strip()
            hr_key = (history_range or "30m").strip().lower()
            if hr_key not in HISTORY_RANGE_SPECS:
                hr_key = "30m"
            hr_short, _hr_label = HISTORY_RANGE_SPECS[hr_key]
            use_acct_filter = bool(raw_view) and raw_view != "__all__"
            cur_online_lbl = self._account_cache.short_label if self._account_cache.online else ""
            is_custom_detail_view = False
            if raw_view == "__all__":
                is_custom_detail_view = True
            elif use_acct_filter:
                norm_view_chk = _mask_short(raw_view) or raw_view
                is_custom_detail_view = (not cur_online_lbl) or (norm_view_chk.lower() != cur_online_lbl.lower())
            use_range_filter = (hr_key != "30m") or (hr_key == "30m" and is_custom_detail_view)

            scope_label = ""
            if use_acct_filter or use_range_filter:
                acct_filter_fn: Optional[Callable[[float], bool]] = None
                norm_view = ""
                if use_acct_filter:
                    norm_view = _mask_short(raw_view) or raw_view
                    timeline = self._ledger.get_timeline(min(today_start, first_ts or (now - 7 * 86400.0)))
                    fb_lbl = self._account_cache.short_label if self._account_cache.online else ""
                    acct_filter_fn = self._ledger.build_account_matcher(
                        norm_view,
                        timeline,
                        fallback_label=fb_lbl,
                    )

                if hr_key == "7d":
                    range_start_ts = now - 7 * 86400.0
                elif hr_key == "today":
                    range_start_ts = today_start
                elif hr_key == "6h":
                    range_start_ts = now - 6 * 3600.0
                elif use_range_filter:
                    win_sec = max(1, int(self.config.get("log_sliding_window_min", 30))) * 60.0
                    range_start_ts = now - win_sec
                else:
                    range_start_ts = 0.0

                filtered_pairs = [
                    (st, gen)
                    for st, gen in zip(all_steps, aligned_gens)
                    if (acct_filter_fn is None or acct_filter_fn(st.timestamp))
                    and (range_start_ts <= 0.0 or st.timestamp >= range_start_ts)
                ]
                if filtered_pairs:
                    steps = [p[0] for p in filtered_pairs]
                    sel_gens = [p[1] for p in filtered_pairs]
                    parts = []
                    if use_acct_filter:
                        parts.append(norm_view)
                    if use_range_filter:
                        parts.append(hr_short)
                    scope_label = " · ".join(parts)
                else:
                    steps = all_steps
                    sel_gens = aligned_gens
                    scope_label = "完整对话"
            else:
                steps = all_steps
                sel_gens = aligned_gens

            fallback_detail_model = ""
            for gen in reversed(sel_gens):
                if gen is not None and getattr(gen, "model_label", ""):
                    fallback_detail_model = resolve_model_label(gen.model_label, enum_map=self._model_enum_map)
                    if fallback_detail_model:
                        break
            if not fallback_detail_model:
                for gen in reversed(gens):
                    if gen is not None and getattr(gen, "model_label", ""):
                        fallback_detail_model = resolve_model_label(gen.model_label, enum_map=self._model_enum_map)
                        if fallback_detail_model:
                            break
            points: List[ConversationDetailPoint] = []
            max_ctx_limit = 0
            latest_resolved_model_raw = ""
            last_known_detail_model = ""
            for st, gen in zip(steps, sel_gens):
                if gen is not None and gen.max_context_tokens > max_ctx_limit:
                    max_ctx_limit = gen.max_context_tokens
                raw_m = st.model
                if not raw_m:
                    g_lbl = getattr(gen, "model_label", "") if gen is not None else ""
                    raw_m = (
                        resolve_model_label(g_lbl, enum_map=self._model_enum_map)
                        if g_lbl
                        else (last_known_detail_model or fallback_detail_model)
                    )
                if raw_m:
                    last_known_detail_model = raw_m
                    latest_resolved_model_raw = raw_m
                pt_tps = (
                    resolve_gen_clean_tps(gen, raw_m, enum_map=self._model_enum_map)
                    if gen is not None
                    else None
                )
                pt_out = (
                    int(gen.output_tokens)
                    if (gen is not None and int(getattr(gen, "output_tokens", 0) or 0) > 0)
                    else st.output_tokens
                )
                points.append(
                    ConversationDetailPoint(
                        step_index=st.step_index,
                        timestamp=st.timestamp,
                        model=format_model_name(raw_m, enum_map=self._model_enum_map),
                        total_tokens=st.total_tokens,
                        context_delta=st.context_delta,
                        input_tokens=st.input_tokens,
                        cache_read_tokens=st.cache_read_tokens,
                        output_tokens=pt_out,
                        hit_rate=st.hit_rate,
                        classification=st.classification,
                        reason=st.reason,
                        ttft_sec=gen.ttft_sec if gen is not None else None,
                        tps=pt_tps,
                        streaming_sec=gen.streaming_sec if gen is not None else None,
                        is_revert=st.is_revert,
                        is_compact=st.is_compact,
                        is_account_switch=st.is_account_switch,
                        active_media_count=st.active_media_count,
                        active_media_bytes=st.active_media_bytes,
                        active_media_images=st.active_media_images,
                        active_media_videos=st.active_media_videos,
                        active_media_audios=st.active_media_audios,
                        active_media_docs=st.active_media_docs,
                    )
                )

            latest = steps[-1]
            today_steps = sum(1 for s in steps if s.timestamp >= today_start)
            peak_ctx = max(s.total_tokens for s in steps)
            revert_count = sum(1 for s in steps if s.is_revert or s.reason == "revert_reset")
            compact_count = sum(
                1
                for s in steps
                if (not s.is_revert and s.reason != "revert_reset")
                and (s.is_compact or s.reason == "compact_reset")
            )
            hit_steps = sum(1 for s in steps if s.classification == "hit")
            abn_steps = sum(1 for s in steps if s.classification == "abnormal_miss")
            exp_cold_steps = sum(1 for s in steps if s.classification == "expected_cold")
            cacheable_total = hit_steps + abn_steps
            overall_ratio = (hit_steps / cacheable_total) if cacheable_total > 0 else None
            cacheable_cr_sum = sum(s.cache_read_tokens for s in steps if s.classification in ("hit", "abnormal_miss"))
            cacheable_tok_sum = sum(s.total_tokens for s in steps if s.classification in ("hit", "abnormal_miss"))
            cacheable_token_hit_ratio: Optional[float] = (
                (cacheable_cr_sum / cacheable_tok_sum) * 100.0 if cacheable_tok_sum > 0 else None
            )

            ttfts = sorted(p.ttft_sec for p in points if p.ttft_sec is not None)
            avg_ttft = (sum(ttfts) / len(ttfts)) if ttfts else None
            max_ttft = ttfts[-1] if ttfts else None
            p95_ttft = ttfts[min(len(ttfts) - 1, int(round(0.95 * (len(ttfts) - 1))))] if ttfts else None
            # Token-weighted avg_tps over clean streaming steps (single source of truth)
            avg_tps: Optional[float] = compute_weighted_avg_tps(
                [(p.tps, p.streaming_sec, p.output_tokens) for p in points]
            )
            latest_tps = resolve_latest_same_family_tps(points, enum_map=self._model_enum_map)
            latest_ttft = next((p.ttft_sec for p in reversed(points) if p.ttft_sec is not None), None)

            consec_miss = 0
            for s in reversed(steps):
                if s.classification == "abnormal_miss":
                    consec_miss += 1
                else:
                    break

            eff_latest_model_raw = latest.model or latest_resolved_model_raw
            detail_fw = resolve_model_freshness_window_sec(
                eff_latest_model_raw,
                int(self.config["freshness_window_sec"]),
            )
            fresh_rem: Optional[int] = None
            fresh_invalid = ""
            if not scope_label and latest.total_tokens >= self.config["large_context_threshold"] and latest.timestamp > 0:
                age = now - latest.timestamp
                if age <= detail_fw + 300:
                    if latest.classification == "abnormal_miss":
                        fresh_invalid = _format_freshness_invalid_reason(consec_miss, latest.reason)
                    else:
                        fresh_rem = int(detail_fw - age)

            return ConversationDetailReport(
                conversation_id=conv_id,
                short_id=conv_id[:6],
                is_subagent=is_subagent,
                model=format_model_name(eff_latest_model_raw, enum_map=self._model_enum_map),
                model_raw=eff_latest_model_raw,
                total_steps=len(points),
                today_steps=today_steps,
                peak_context_tokens=peak_ctx,
                latest_context_tokens=latest.total_tokens,
                latest_context_delta=latest.context_delta,
                max_context_tokens=max_ctx_limit,
                compact_count=compact_count,
                cache_hit_steps=hit_steps,
                abnormal_miss_steps=abn_steps,
                expected_cold_steps=exp_cold_steps,
                overall_cacheable_hit_ratio=overall_ratio,
                avg_ttft_sec=avg_ttft,
                p95_ttft_sec=p95_ttft,
                max_ttft_sec=max_ttft,
                avg_tps=avg_tps,
                latest_tps=latest_tps,
                latest_ttft_sec=latest_ttft,
                freshness_remaining_sec=fresh_rem,
                freshness_invalid_reason=fresh_invalid,
                freshness_window_sec=detail_fw,
                points=points,
                title=self._resolve_conv_title(conv_id),
                revert_count=revert_count,
                scope_label=scope_label,
                consec_miss=consec_miss,
                cacheable_token_hit_ratio=cacheable_token_hit_ratio,
            )

    def _poll_hub_titles(self, port: int, token: str) -> None:
        """Fetch live conversation titles from the active local Hub (strictly read-only)."""
        try:
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/GetAllCascadeTrajectories",
                data=b"{}",
                headers={
                    "Content-Type": "application/json",
                    "x-codeium-csrf-token": token,
                    "Connect-Protocol-Version": "1",
                },
            )
            with facade_attr('_open_localhost_url', _open_localhost_url)(req, timeout=1.2) as resp:
                data = json.loads(resp.read().decode("utf-8", errors="replace"))
            summaries = data.get("trajectorySummaries") or {}
            if isinstance(summaries, dict):
                for cid, entry in summaries.items():
                    if not isinstance(entry, dict):
                        continue
                    summary = str(entry.get("summary") or "").strip()
                    if summary:
                        self._conv_titles[str(cid)] = summary
        except (OSError, ValueError, urllib.error.URLError, http.client.HTTPException, json.JSONDecodeError):
            pass

    def _load_vscdb_titles_cached(self) -> Dict[str, str]:
        """Read-only offline fallback for conversation titles from Antigravity state.vscdb."""
        if self.vscdb_path is None:
            return self._vscdb_titles_cache
        if self._in_poll and self._vscdb_last_stat_poll_seq == self._poll_seq:
            return self._vscdb_titles_cache
        if self._in_poll:
            self._vscdb_last_stat_poll_seq = self._poll_seq
        if not self.vscdb_path.is_file():
            return self._vscdb_titles_cache
        try:
            st = self.vscdb_path.stat()
        except OSError:
            return self._vscdb_titles_cache
        stamp = (st.st_mtime_ns, st.st_size)
        if self._vscdb_titles_stamp == stamp:
            return self._vscdb_titles_cache

        titles: Dict[str, str] = {}
        conn: Optional[sqlite3.Connection] = None
        try:
            resolved = self.vscdb_path.resolve().as_posix()
            encoded = urllib.parse.quote(resolved, safe="/:")
            uri = f"file:///{encoded}?mode=ro" if not encoded.startswith("/") else f"file://{encoded}?mode=ro"
            conn = sqlite3.connect(uri, uri=True, timeout=0.3)
            for key in ("antigravityUnifiedStateSync.trajectorySummaries", "unifiedStateSync.trajectorySummaries"):
                row = conn.execute("SELECT value FROM ItemTable WHERE key = ? LIMIT 1", (key,)).fetchone()
                if not row or not row[0]:
                    continue
                val_str = row[0] if isinstance(row[0], str) else bytes(row[0]).decode("utf-8", errors="ignore")
                try:
                    raw = base64.b64decode(val_str)
                except Exception:
                    continue
                top = parse_pb_map(raw)
                for item in top.get(1) or []:
                    if not isinstance(item, bytes):
                        continue
                    em = parse_pb_map(item)
                    cid_b = em.get(1, [b""])[0]
                    inner_b = em.get(2, [b""])[0]
                    if not (isinstance(cid_b, bytes) and isinstance(inner_b, bytes)):
                        continue
                    cid = cid_b.decode("utf-8", errors="ignore").strip()
                    if not cid or cid in titles:
                        continue
                    im = parse_pb_map(inner_b)
                    b64_b = im.get(1, [b""])[0]
                    if not isinstance(b64_b, bytes):
                        continue
                    try:
                        sub = parse_pb_map(base64.b64decode(b64_b))
                    except Exception:
                        continue
                    t_b = sub.get(1, [b""])[0]
                    if isinstance(t_b, bytes):
                        title = t_b.decode("utf-8", errors="ignore").strip()
                        if title:
                            titles[cid] = title
        except sqlite3.Error:
            return self._vscdb_titles_cache
        finally:
            if conn is not None:
                try:
                    conn.close()
                except sqlite3.Error:
                    pass

        self._vscdb_titles_stamp = stamp
        self._vscdb_titles_cache = titles
        return titles

    def _load_annotation_title_cached(self, conv_id: str) -> str:
        """Read-only per-conversation title from ~/.gemini/antigravity/annotations/<conv_id>.pbtxt."""
        if self.annotations_dir is None or not conv_id:
            return ""
        if "/" in conv_id or "\\" in conv_id or ".." in conv_id:
            return ""
        pbtxt = self.annotations_dir / f"{conv_id}.pbtxt"
        try:
            st = pbtxt.stat()
        except OSError:
            self._annotation_title_cache.pop(conv_id, None)
            return ""
        stamp = (st.st_mtime_ns, st.st_size)
        cached = self._annotation_title_cache.get(conv_id)
        if cached is not None and cached[0] == stamp:
            self._annotation_title_cache.move_to_end(conv_id)
            return cached[1]
        try:
            # Annotation files are tiny metadata files (<16 KB); bound read defensively
            with pbtxt.open("rb") as fh:
                raw = fh.read(65536)
        except OSError:
            return cached[1] if cached is not None else ""
        title = parse_pbtxt_title(raw)
        self._annotation_title_cache[conv_id] = (stamp, title)
        self._annotation_title_cache.move_to_end(conv_id)
        while len(self._annotation_title_cache) > 512:
            self._annotation_title_cache.popitem(last=False)
        return title

    def _resolve_conv_title(self, conv_id: str) -> str:
        if not conv_id:
            return ""
        # 1. Local annotations/<conv_id>.pbtxt (persists user renames & survives Hub restart / account switch)
        ann_title = self._load_annotation_title_cached(conv_id)
        if ann_title:
            return ann_title
        # 2. Authoritative local conversation_summaries.db title (covers auto-named 2.x main chats offline/after restart)
        smeta = self._load_summary_db_meta_cached().get(conv_id)
        if smeta is not None and smeta[1]:
            return smeta[1]
        # 3. Live Hub GetAllCascadeTrajectories summary (covers freshly created sessions before DB flush)
        title = self._conv_titles.get(conv_id, "")
        if title:
            return title
        # 4. Offline state.vscdb double-base64 protobuf fallback (legacy 1.x)
        vtitles = self._load_vscdb_titles_cached()
        return vtitles.get(conv_id, "")
