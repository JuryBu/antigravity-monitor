"""Incremental tailer and error/outage parser for Antigravity Language Server logs."""

from __future__ import annotations

import datetime
import re
import time
from collections import OrderedDict, deque
from pathlib import Path
from typing import Any, Callable, Deque, Dict, List, Optional, Tuple

from core.monitor.constants import (
    ATTEMPT_NUM_RE,
    CONTENT_ECHO_IGNORED_SOURCES,
    EXTERNAL_TOOL_IGNORED_SOURCES,
    FULL_TS_RE,
    GLOG_PREFIX_RE,
    HTTP_503_RE,
    IGNORED_LOG_SOURCES,
    NETWORK_DISCONNECT_MARKERS,
    NON_INFERENCE_403_POLL_MARKERS,
    NON_INFERENCE_IGNORED_SOURCES,
    NON_INFERENCE_RPC_MARKERS,
    RETRY_RE,
    STREAM_TIMEOUT_RE,
    TOS_403_RE,
    VERIFIED_INFERENCE_SOURCES,
    _ACCOUNT_BAN_403_RE,
    _EXPLICIT_HTTP_503_RE,
    _HARD_403_RE,
    _LOG_FAST_KEYWORDS,
    _OAUTH_TOKEN_503_RE,
    _PROXY_EOF_RE,
    _PROXY_IGNORED_SOURCES,
    _QUOTA_429_RE,
    _VERIFY_CHALLENGE_403_RE,
)
from core.monitor.formatting import _parse_duration_to_sec, mask_email, parse_iso_timestamp
from core.monitor.models import LogEvent


class SourceClass:
    CONTENT_ECHO = "content_echo"
    NON_INFERENCE = "non_inference"
    VERIFIED_INFERENCE = "verified_inference"
    UNKNOWN_SOURCE = "unknown_source"


class TimeoutKind:
    INFERENCE_SERVER = "inference_server"
    HEAVY_MEDIA = "heavy_media"
    PROXY_OUTAGE = "proxy_outage"
    NETWORK_DISCONNECT = "network_disconnect"
    NON_INFERENCE = "non_inference"
    UNVERIFIED_SOURCE = "unverified_source"


def _is_network_disconnect_text(body: str, body_low: str) -> bool:
    if any(m in body_low for m in NETWORK_DISCONNECT_MARKERS):
        return True
    if (
        "eof" in body_low
        or "forcibly closed" in body_low
        or "connection reset" in body_low
        or "broken pipe" in body_low
        or "tls handshake timeout" in body_low
    ):
        return _PROXY_EOF_RE.search(body) is not None
    return False


def _is_timeout_context_line(severity_ch: str, body_low: str) -> bool:
    return (
        severity_ch in ("E", "W", "F")
        or "timeout" in body_low
        or "timed out" in body_low
        or "deadline" in body_low
        or "stream ended" in body_low
        or "watch" in body_low
    )


def classify_source_class(src_base: str, src_low: str, body_low: str, body_low_head80: str) -> str:
    """Four-tier source classification matching Rust `log_tailer::classify_source_class`."""
    is_content_echo_source = (
        any(ign in src_low or ign in body_low_head80 for ign in CONTENT_ECHO_IGNORED_SOURCES)
        or ("monitor sir_" in body_low)
        or ("llm monitor" in body_low)
    )
    is_external_tool_source = any(
        ign in src_low or ign in body_low_head80 for ign in EXTERNAL_TOOL_IGNORED_SOURCES
    )
    if is_content_echo_source or is_external_tool_source:
        return SourceClass.CONTENT_ECHO

    has_explicit_inference_rpc = (
        "streamgeneratecontent" in body_low or "generatecontent" in body_low
    )
    is_non_inference_source = any(
        ign in src_low or ign in body_low_head80 for ign in NON_INFERENCE_IGNORED_SOURCES
    )
    is_non_inference_rpc = (not has_explicit_inference_rpc) and any(
        marker in body_low for marker in NON_INFERENCE_RPC_MARKERS
    )
    if is_non_inference_source or is_non_inference_rpc:
        return SourceClass.NON_INFERENCE

    if has_explicit_inference_rpc or src_base in VERIFIED_INFERENCE_SOURCES:
        return SourceClass.VERIFIED_INFERENCE
    return SourceClass.UNKNOWN_SOURCE

class LanguageServerLogTailer:
    """Incremental seek(offset) tailer with rotation, partial-line, and sliding-window guards."""

    def __init__(self, log_path: Path, max_events: int = 200) -> None:
        self.log_path = Path(log_path)
        self.max_events = max(20, int(max_events))
        self._offset: int = 0
        self._events: Deque[LogEvent] = deque(maxlen=self.max_events)
        self._event_timeout_kinds: Deque[str] = deque(maxlen=self.max_events)
        self._initialized: bool = False
        self._last_seen_ts: Optional[float] = None
        self._last_seen_ts_token: Optional[Tuple[Any, ...]] = None
        self._cached_fallback_ts: float = -1.0
        self._cached_fallback_dt: Optional[datetime.datetime] = None
        # Bounded O(1) dedup & non-inference goroutine tracking (prevents errorreport.go double counting)
        self._ignored_goroutines: OrderedDict[str, float] = OrderedDict()
        self._ignored_timeout_gids: OrderedDict[str, float] = OrderedDict()
        self._ignored_non_inference_403_gids: OrderedDict[str, float] = OrderedDict()
        self._recent_error_sigs: OrderedDict[Tuple[str, str], Tuple[float, str, str, str]] = OrderedDict()
        self._last_event_by_cat: Dict[str, Tuple[float, str, str]] = {}
        self._last_header_gid: str = ""
        self._last_header_src: str = ""
        self._last_header_content_echo: bool = False
        self._last_header_ignored_non_inf: bool = False
        self._last_header_is_err_context: bool = False
        self._block_emitted_cats: set[str] = set()
        self._block_is_quota_429: bool = False
        self._skip_continuation_lines: int = 0
        self._skip_brace_depth: int = 0
        self._skip_allow_ban_403: bool = False
        # Bounded cross-endpoint proxy outage burst tracking (aligned with self._events maxlen=1500)
        self._proxy_eof_events: Deque[Tuple[float, str, str]] = deque(maxlen=1500)
        self._proxy_tls_events: Deque[Tuple[float, str, str]] = deque(maxlen=1500)
        self._proxy_eof_dedup: "OrderedDict[Tuple[str, str, int], float]" = OrderedDict()
        self._proxy_bucket_last_ts: "OrderedDict[str, float]" = OrderedDict()
        self._proxy_eof_gid_ts: "OrderedDict[str, float]" = OrderedDict()
        self._session_start_ts: float = 0.0

    def get_session_start_ts(self) -> float:
        """Return the earliest parsed header timestamp observed in the current log file (0.0 if none)."""
        return float(self._session_start_ts)

    @staticmethod
    def _classify_proxy_bucket(src_base: str, body_low: str) -> str:
        # Root-cause OAuth token refresh errors FIRST so outer wrapped callers (cache/aicode_fallback/stream)
        # collapse into a single "oauth" bucket instead of fabricating a fake cross-endpoint outage!
        if "oauth2.googleapis.com" in body_low:
            return "oauth"
        if (
            "listexperiments" in body_low
            or "fetchconfig" in body_low
            or "loadcodeassist" in body_low
            or "fetchavailablemodels" in body_low
        ):
            return "experiments"
        if (
            "streamgeneratecontent" in body_low
            or "generatecontent" in body_low
            or "stream reading error" in body_low
            or src_base in ("run.go", "retry.go", "machine_generate.go")
        ):
            return "stream"
        if "googleusercontent.com" in body_low:
            return "profile"
        if (
            "fetchuserinfo" in body_low
            or "retrieveuserquotasummary" in body_low
            or "oauth2/v2/userinfo" in body_low
            or "peopleinfo" in body_low
            or src_base == "cache.go"
        ):
            return "userinfo"
        if src_base == "user_management.go":
            return "profile"
        if "play.googleapis.com" in body_low:
            return "playlog"
        if "recordtrajectoryanalytics" in body_low or src_base == "telemetry.go" or "clearcut" in body_low:
            return "telemetry"
        return "other_google"

    def _record_proxy_eof_if_matched(
        self,
        ts: float,
        goroutine_id: str,
        src_base: str,
        body: str,
        body_low: str,
    ) -> None:
        if src_base == "errorreport.go":
            return
        if not (
            "googleapis.com" in body_low
            or "googleusercontent.com" in body_low
            or "stream reading error" in body_low
            or "streamgeneratecontent" in body_low
            or "fetchuserinfo" in body_low
        ):
            return
        if _PROXY_EOF_RE.search(body) is None:
            return
        bucket = self._classify_proxy_bucket(src_base, body_low)
        gid_tag = goroutine_id or src_base
        # Collapse singleflight fanout storms (sliding 2s per non-stream bucket prevents even-second boundary split)
        if bucket == "stream":
            dedup_key = ("stream", gid_tag, int(ts))
            if dedup_key in self._proxy_eof_dedup:
                return
        else:
            prev_b_ts = self._proxy_bucket_last_ts.get(bucket)
            if prev_b_ts is not None and abs(ts - prev_b_ts) <= 2.0:
                return
            dedup_key = (bucket, "", int(ts // 2))
        if goroutine_id:
            prev_gid_ts = self._proxy_eof_gid_ts.get(goroutine_id)
            if prev_gid_ts is not None and abs(ts - prev_gid_ts) <= 2.0:
                return
        if bucket == "stream":
            self._proxy_eof_dedup[dedup_key] = ts
            self._proxy_eof_dedup.move_to_end(dedup_key)
            while len(self._proxy_eof_dedup) > 128:
                self._proxy_eof_dedup.popitem(last=False)
        else:
            self._proxy_bucket_last_ts[bucket] = ts
            self._proxy_bucket_last_ts.move_to_end(bucket)
            while len(self._proxy_bucket_last_ts) > 64:
                self._proxy_bucket_last_ts.popitem(last=False)
        if goroutine_id:
            self._proxy_eof_gid_ts[goroutine_id] = ts
            self._proxy_eof_gid_ts.move_to_end(goroutine_id)
            while len(self._proxy_eof_gid_ts) > 128:
                self._proxy_eof_gid_ts.popitem(last=False)
        self._proxy_eof_events.append((ts, bucket, gid_tag))
        if "tls handshake timeout" in body_low:
            self._proxy_tls_events.append((ts, bucket, gid_tag))

    @staticmethod
    def _source_base_name(source: str) -> str:
        low = (source or "").strip().lower()
        return low.split(":", 1)[0]

    def _mark_ignored_goroutine(self, goroutine_id: str, ts: float) -> None:
        if not goroutine_id:
            return
        self._ignored_goroutines[goroutine_id] = ts
        self._ignored_goroutines.move_to_end(goroutine_id)
        while len(self._ignored_goroutines) > 128:
            self._ignored_goroutines.popitem(last=False)

    def _is_recent_ignored_goroutine(self, goroutine_id: str, ts: float, window_sec: float = 3.0) -> bool:
        if not goroutine_id:
            return False
        prev = self._ignored_goroutines.get(goroutine_id)
        if prev is None:
            return False
        return abs(ts - prev) <= window_sec

    def _mark_ignored_timeout_goroutine(self, goroutine_id: str, ts: float) -> None:
        if not goroutine_id:
            return
        self._ignored_timeout_gids[goroutine_id] = ts
        self._ignored_timeout_gids.move_to_end(goroutine_id)
        while len(self._ignored_timeout_gids) > 128:
            self._ignored_timeout_gids.popitem(last=False)

    def _is_recent_ignored_timeout_goroutine(self, goroutine_id: str, ts: float, window_sec: float = 3.0) -> bool:
        if not goroutine_id:
            return False
        prev = self._ignored_timeout_gids.get(goroutine_id)
        if prev is None:
            return False
        return abs(ts - prev) <= window_sec

    def _mark_ignored_403_goroutine(self, goroutine_id: str, ts: float) -> None:
        if not goroutine_id:
            return
        self._ignored_non_inference_403_gids[goroutine_id] = ts
        self._ignored_non_inference_403_gids.move_to_end(goroutine_id)
        while len(self._ignored_non_inference_403_gids) > 128:
            self._ignored_non_inference_403_gids.popitem(last=False)

    def _is_recent_ignored_403_goroutine(self, goroutine_id: str, ts: float, window_sec: float = 3.0) -> bool:
        if not goroutine_id:
            return False
        prev = self._ignored_non_inference_403_gids.get(goroutine_id)
        if prev is None:
            return False
        return abs(ts - prev) <= window_sec

    def _mark_error_sig(
        self,
        goroutine_id: str,
        category: str,
        ts: float,
        source_base: str,
        attempt_num: str = "",
        body_low_sig: str = "",
    ) -> None:
        if not goroutine_id:
            return
        key = (goroutine_id, category)
        self._recent_error_sigs[key] = (ts, source_base, attempt_num, body_low_sig)
        self._recent_error_sigs.move_to_end(key)
        while len(self._recent_error_sigs) > 64:
            self._recent_error_sigs.popitem(last=False)

    def _is_cross_layer_echo(
        self,
        goroutine_id: str,
        category: str,
        ts: float,
        source_base: str,
        attempt_num: str = "",
        body_low_sig: str = "",
        window_sec: float = 3.0,
    ) -> bool:
        """Suppress cross-layer duplicate echoes on the same goroutine (e.g. caller.go + errorreport.go)
        and same-goroutine nested errorreport.go wrapper unwraps within 0.5s,
        while preserving distinct retry attempts or distinct error reasons."""
        if not goroutine_id:
            return False
        prev = self._recent_error_sigs.get((goroutine_id, category))
        if prev is None:
            return False
        prev_ts, prev_src, prev_attempt, prev_body = prev
        if abs(ts - prev_ts) > window_sec:
            return False
        # Distinct explicit retry attempt number (e.g. attempt 1 -> attempt 2) is always a genuine new upstream try
        if attempt_num and prev_attempt and attempt_num != prev_attempt:
            return False
        # Cross-layer echo: errorreport.go echoing a prior non-errorreport source, or a caller echoing an earlier
        # errorreport/http_helpers log from a different source file on the exact same goroutine.
        if source_base == "errorreport.go" and prev_src and prev_src != "errorreport.go":
            return True
        if prev_src and source_base and prev_src != source_base:
            return True
        # Same-goroutine nested errorreport.go wrapper unwrap echo within 0.5s
        if (
            source_base == "errorreport.go"
            and prev_src == "errorreport.go"
            and abs(ts - prev_ts) <= 0.5
            and prev_body
            and body_low_sig
        ):
            if (
                prev_body == body_low_sig
                or (len(body_low_sig) >= 24 and body_low_sig in prev_body)
                or (len(prev_body) >= 24 and prev_body in body_low_sig)
            ):
                return True
        return False

    def poll(self, now_ts: Optional[float] = None) -> None:
        now = now_ts if now_ts is not None else time.time()
        if not self.log_path.is_file():
            self._offset = 0
            self._session_start_ts = 0.0
            self._initialized = True
            return
        try:
            size = self.log_path.stat().st_size
        except OSError:
            return

        if size < self._offset:
            self._offset = 0
            self._session_start_ts = 0.0
            self._events.clear()
            self._event_timeout_kinds.clear()
            self._last_seen_ts = None
            self._last_seen_ts_token = None
            self._ignored_goroutines.clear()
            self._ignored_timeout_gids.clear()
            self._ignored_non_inference_403_gids.clear()
            self._recent_error_sigs.clear()
            self._last_event_by_cat.clear()
            self._last_header_gid = ""
            self._last_header_src = ""
            self._last_header_content_echo = False
            self._last_header_ignored_non_inf = False
            self._last_header_is_err_context = False
            self._block_emitted_cats.clear()
            self._block_is_quota_429 = False
            self._skip_continuation_lines = 0
            self._skip_brace_depth = 0
            self._skip_allow_ban_403 = False
            self._proxy_eof_events.clear()
            self._proxy_tls_events.clear()
            self._proxy_eof_dedup.clear()
            self._proxy_bucket_last_ts.clear()
            self._proxy_eof_gid_ts.clear()

        if size == self._offset and self._initialized:
            return

        is_cold_start = not self._initialized
        discard_first_partial = False
        _STEADY_MAX_CATCHUP = 4 * 1024 * 1024
        if is_cold_start and size > 2 * 1024 * 1024:
            self._offset = size - 2 * 1024 * 1024
            discard_first_partial = True
        elif (not is_cold_start) and (size - self._offset) > _STEADY_MAX_CATCHUP:
            self._offset = size - 2 * 1024 * 1024
            discard_first_partial = True

        try:
            with self.log_path.open("rb") as fh:
                if is_cold_start and discard_first_partial and self._session_start_ts <= 0.0:
                    head_bytes = fh.read(65536)
                    if head_bytes:
                        for h_line in head_bytes.decode("utf-8", errors="replace").splitlines():
                            if not h_line:
                                continue
                            h_ok, h_tok, h_eager, _sv, _gid, _src, _bd = self._split_header_meta_lazy(h_line, now)
                            if h_ok:
                                first_ts = (
                                    h_eager
                                    if h_eager is not None
                                    else (self._materialize_ts_token(h_tok, now) if h_tok is not None else None)
                                )
                                if first_ts is not None and first_ts > 0.0:
                                    self._session_start_ts = first_ts
                                    break
                fh.seek(self._offset)
                chunk = fh.read()
        except OSError:
            return

        self._initialized = True
        if not chunk:
            return

        last_nl = chunk.rfind(b"\n")
        if last_nl == -1:
            return
        consumed = chunk[: last_nl + 1]
        self._offset += len(consumed)

        if discard_first_partial:
            first_nl = consumed.find(b"\n")
            if first_nl != -1:
                consumed = consumed[first_nl + 1 :]
            else:
                return

        text = consumed.decode("utf-8", errors="replace")
        for line in text.splitlines():
            parsed = self._parse_line_with_meta(line, now, is_cold_start=is_cold_start)
            if parsed is not None:
                event, timeout_kind = parsed
                self._events.append(event)
                self._event_timeout_kinds.append(timeout_kind)

    def _materialize_ts_token(self, token: Tuple[Any, ...], fallback_ts: float) -> Optional[float]:
        kind = token[0]
        if kind == "glog":
            _k, mm, dd, h, mi, s, usec = token
            if self._cached_fallback_dt is None or self._cached_fallback_ts != fallback_ts:
                self._cached_fallback_dt = datetime.datetime.fromtimestamp(fallback_ts)
                self._cached_fallback_ts = fallback_ts
            now_dt = self._cached_fallback_dt
            try:
                cand = now_dt.replace(month=mm, day=dd, hour=h, minute=mi, second=s, microsecond=usec)
                ts_val = cand.timestamp()
                if ts_val > fallback_ts + 86400:
                    ts_val = cand.replace(year=now_dt.year - 1).timestamp()
                return ts_val
            except ValueError:
                return None
        if kind == "iso":
            return parse_iso_timestamp(token[1])
        return None

    def _resolve_effective_ts(self, fallback_ts: float, is_cold_start: bool) -> float:
        if self._last_seen_ts is None and self._last_seen_ts_token is not None:
            self._last_seen_ts = self._materialize_ts_token(self._last_seen_ts_token, fallback_ts)
            self._last_seen_ts_token = None
        if self._last_seen_ts is not None:
            return self._last_seen_ts
        return 0.0 if is_cold_start else fallback_ts

    def _split_header_meta_lazy(
        self,
        line: str,
        fallback_ts: float,
    ) -> Tuple[bool, Optional[Tuple[Any, ...]], Optional[float], str, str, str, str]:
        """Parse log header quickly, deferring datetime.replace().timestamp() until a line actually needs a timestamp."""
        c0 = line[0]
        if c0 in ("I", "W", "E", "F"):
            m_glog = GLOG_PREFIX_RE.match(line)
            if m_glog:
                sev = m_glog.group(1)
                mm, dd, hms = int(m_glog.group(2)), int(m_glog.group(3)), m_glog.group(4)
                frac = (m_glog.group(5) or "")[:6]
                usec = int(frac.ljust(6, "0")) if frac else 0
                goroutine_id, source, body = m_glog.group(6), m_glog.group(7), m_glog.group(8)
                h, mi, s = int(hms[0:2]), int(hms[3:5]), int(hms[6:8])
                if 1 <= mm <= 12 and 1 <= dd <= 31 and 0 <= h <= 23 and 0 <= mi <= 59 and 0 <= s <= 59:
                    tok = ("glog", mm, dd, h, mi, s, usec)
                    # Only eagerly validate rare month/day edge combinations (e.g. Feb 30)
                    if dd >= 29 and mm in (2, 4, 6, 9, 11):
                        ts_val = self._materialize_ts_token(tok, fallback_ts)
                        if ts_val is None:
                            return False, None, None, sev, goroutine_id, source, body
                        return True, None, ts_val, sev, goroutine_id, source, body
                    return True, tok, None, sev, goroutine_id, source, body
                return False, None, None, sev, goroutine_id, source, body

        if len(line) >= 19:
            m_full = FULL_TS_RE.match(line)
            if m_full:
                iso_norm = f"{m_full.group(1)}-{m_full.group(2)}-{m_full.group(3)}T{m_full.group(4)}"
                parsed = parse_iso_timestamp(iso_norm)
                if parsed is not None:
                    return True, None, parsed, "", "", "", m_full.group(5)
                return False, None, None, "", "", "", m_full.group(5)

        return False, None, None, "", "", "", line

    def _parse_line(self, line: str, fallback_ts: float, is_cold_start: bool = False) -> Optional[LogEvent]:
        parsed = self._parse_line_with_meta(line, fallback_ts, is_cold_start=is_cold_start)
        return parsed[0] if parsed is not None else None

    def _parse_line_with_meta(self, line: str, fallback_ts: float, is_cold_start: bool = False) -> Optional[Tuple[LogEvent, str]]:
        if not line:
            return None
        low_full = line.lower()
        if "tls handshake error" in low_full or (
            ("127.0.0.1" in low_full or "localhost" in low_full)
            and "googleapis.com" not in low_full
            and "googleusercontent.com" not in low_full
        ):
            if self._session_start_ts <= 0.0:
                h_ok, h_tok, h_eager, _sv, _gid, _src, _bd = self._split_header_meta_lazy(line, fallback_ts)
                if h_ok:
                    first_ts = (
                        h_eager
                        if h_eager is not None
                        else (self._materialize_ts_token(h_tok, fallback_ts) if h_tok is not None else None)
                    )
                    if first_ts is not None and first_ts > 0.0:
                        self._session_start_ts = first_ts
            return None

        has_header_ts, ts_token, eager_ts, severity_ch, goroutine_id, source, body = self._split_header_meta_lazy(
            line, fallback_ts
        )
        is_continuation = not has_header_ts
        if not is_continuation:
            self._last_seen_ts = eager_ts
            self._last_seen_ts_token = ts_token
            self._last_header_gid = goroutine_id
            self._last_header_src = self._source_base_name(source)
            self._last_header_content_echo = False
            self._last_header_ignored_non_inf = False
            self._last_header_is_err_context = False
            self._block_emitted_cats.clear()
            self._block_is_quota_429 = False
            self._skip_continuation_lines = 0
            self._skip_brace_depth = 0
            self._skip_allow_ban_403 = False
            if self._session_start_ts <= 0.0:
                first_ts = (
                    eager_ts
                    if eager_ts is not None
                    else (self._materialize_ts_token(ts_token, fallback_ts) if ts_token is not None else None)
                )
                if first_ts is not None and first_ts > 0.0:
                    self._session_start_ts = first_ts
        else:
            if self._last_header_content_echo:
                return None
            if self._skip_continuation_lines > 0:
                self._skip_continuation_lines -= 1
                self._skip_brace_depth += body.count("{") - body.count("}")
                allow_ban_scan = self._skip_allow_ban_403
                if self._skip_brace_depth <= 0 and "}" in body:
                    self._skip_continuation_lines = 0
                    self._skip_brace_depth = 0
                    self._skip_allow_ban_403 = False
                if not (
                    allow_ban_scan
                    and (
                        "tos_violation" in low_full
                        or "suspended" in low_full
                        or "disabled" in low_full
                        or "banned" in low_full
                    )
                    and _ACCOUNT_BAN_403_RE.search(body)
                ):
                    return None
            elif self._last_header_ignored_non_inf:
                if not (
                    (
                        "tos_violation" in low_full
                        or "suspended" in low_full
                        or "disabled" in low_full
                        or "banned" in low_full
                    )
                    and _ACCOUNT_BAN_403_RE.search(body)
                ):
                    return None
            # Inherit originating goroutine & source base for multi-line JSON error payloads (e.g. http_helpers.go)
            goroutine_id = self._last_header_gid
            if not source and self._last_header_src:
                source = self._last_header_src

        # Cheap lowercase keyword pre-filter: skip heavy regexes and lazy datetime parsing on 95%+ benign INFO lines
        has_event_kw = any(kw in low_full for kw in _LOG_FAST_KEYWORDS)
        if not has_event_kw:
            # Still honor state-machine side effects (multi-line JSON block skip / content-echo / ignored goroutine tagging)
            if (
                severity_ch not in ("E", "W", "F")
                and (is_continuation or not body.rstrip().endswith("{"))
                and not any(marker in low_full for marker in NON_INFERENCE_RPC_MARKERS)
                and (is_continuation or not any(ign in source.lower() for ign in IGNORED_LOG_SOURCES))
                and "monitor sir_" not in low_full
                and "llm monitor" not in low_full
            ):
                return None

        src_low = source.lower()
        src_base = self._source_base_name(source)
        body_low = body.lower()

        effective_ts = self._resolve_effective_ts(fallback_ts, is_cold_start=is_cold_start)

        # Capture cross-endpoint proxy disconnect bursts BEFORE non-inference early returns
        # (with O(1) keyword short-circuit and strict ResponseID exclusion).
        if (
            effective_ts > 0.0
            and src_base not in _PROXY_IGNORED_SOURCES
            and "responseid:" not in body_low
            and "context canceled" not in body_low
            and "shutting down" not in body_low
            and (
                "eof" in body_low
                or "forcibly closed" in body_low
                or "connection reset" in body_low
                or "broken pipe" in body_low
                or "tls handshake timeout" in body_low
            )
        ):
            self._record_proxy_eof_if_matched(effective_ts, goroutine_id, src_base, body, body_low)

        line_err_context = (
            severity_ch in ("E", "W", "F")
            or ("403" in body_low)
            or ("permission_denied" in body_low)
            or ("error" in body_low)
            or ("failed" in body_low)
            or ("forbidden" in body_low)
        )
        if not is_continuation:
            self._last_header_is_err_context = line_err_context
        is_err_context = line_err_context or (is_continuation and self._last_header_is_err_context)

        body_low_head80 = body_low[:80]
        source_class = classify_source_class(src_base, src_low, body_low, body_low_head80)
        if source_class == SourceClass.CONTENT_ECHO:
            # Content-echo / safety-commentary & external MCP tool logs MUST NEVER bypass into account-ban 403, timeout or model 503
            is_err_like = (
                severity_ch in ("E", "W", "F")
                or ("error" in body_low)
                or ("failed" in body_low)
                or ("unavailable" in body_low)
                or ("503" in body_low)
            )
            if goroutine_id and effective_ts > 0.0 and is_err_like:
                self._mark_ignored_goroutine(goroutine_id, effective_ts)
            if goroutine_id and effective_ts > 0.0 and _is_timeout_context_line(severity_ch, body_low):
                self._mark_ignored_timeout_goroutine(goroutine_id, effective_ts)
            if not is_continuation:
                self._last_header_content_echo = True
                if body.rstrip().endswith("{"):
                    self._skip_continuation_lines = 64
                    self._skip_brace_depth = max(1, body.count("{") - body.count("}"))
                    self._skip_allow_ban_403 = False
            return None

        is_non_inference_403_poll = (
            src_base == "poll.go"
            and any(marker in body_low for marker in NON_INFERENCE_403_POLL_MARKERS)
            and (
                severity_ch in ("E", "W", "F")
                or ("403" in body_low)
                or ("permission_denied" in body_low)
                or ("failed" in body_low)
                or ("error" in body_low)
            )
            and (_HARD_403_RE.search(body) is None)
        )
        if is_non_inference_403_poll:
            if goroutine_id and effective_ts > 0.0:
                self._mark_ignored_403_goroutine(goroutine_id, effective_ts)
            if not is_continuation:
                self._last_header_ignored_non_inf = True
                if body.rstrip().endswith("{"):
                    self._skip_continuation_lines = 64
                    self._skip_brace_depth = max(1, body.count("{") - body.count("}"))
                    self._skip_allow_ban_403 = True
            return None
        is_account_ban_403 = bool(
            is_err_context
            and (
                "tos_violation" in body_low
                or "suspended" in body_low
                or "disabled" in body_low
                or "banned" in body_low
            )
            and _ACCOUNT_BAN_403_RE.search(body)
        )
        if source_class == SourceClass.NON_INFERENCE and not is_account_ban_403:
            has_explicit_inf_rpc = "streamgeneratecontent" in body_low or "generatecontent" in body_low
            is_non_inference_rpc = (not has_explicit_inf_rpc) and any(
                marker in body_low for marker in NON_INFERENCE_RPC_MARKERS
            )
            is_err_like = (
                severity_ch in ("E", "W", "F")
                or is_non_inference_rpc
                or ("error" in body_low)
                or ("failed" in body_low)
                or ("unavailable" in body_low)
                or ("503" in body_low)
                or ("429" in body_low)
                or ("resource_exhausted" in body_low)
                or ("resourceexhausted" in body_low)
            )
            if goroutine_id and effective_ts > 0.0 and is_err_like:
                self._mark_ignored_goroutine(goroutine_id, effective_ts)
            if goroutine_id and effective_ts > 0.0 and _is_timeout_context_line(severity_ch, body_low):
                self._mark_ignored_timeout_goroutine(goroutine_id, effective_ts)
            if not is_continuation:
                self._last_header_ignored_non_inf = True
                if body.rstrip().endswith("{"):
                    self._skip_continuation_lines = 64
                    self._skip_brace_depth = max(1, body.count("{") - body.count("}"))
                    self._skip_allow_ban_403 = True
            return None

        if not has_event_kw:
            return None

        # Explicit HTTP 429 / user model-quota exhaustion is NOT a server-side 503 / T2 throttling outage.
        # Track block-level 429 so multi-line JSON {"code": 429, "status": "RESOURCE_EXHAUSTED"} never leaks as 503.
        if (
            ("429" in body_low or "exhausted your capacity" in body_low or "quota will reset" in body_low)
            and _QUOTA_429_RE.search(body)
            and (_EXPLICIT_HTTP_503_RE.search(body) is None)
        ):
            self._block_is_quota_429 = True
            if goroutine_id and effective_ts > 0.0:
                self._mark_ignored_goroutine(goroutine_id, effective_ts)

        category: Optional[str] = None
        label = ""
        parsed_dur_sec: Optional[float] = None
        is_verify_challenge_403 = False
        is_proxy_outage_timeout = False
        timeout_kind = TimeoutKind.INFERENCE_SERVER
        is_net_disconnect = _is_network_disconnect_text(body, body_low)
        is_retry_line = (
            "attempt " in low_full
            and "failed" in low_full
            and RETRY_RE.search(line) is not None
            and "context canceled" not in body_low
            and "shutting down" not in body_low
        )
        m_to = STREAM_TIMEOUT_RE.search(body) if ("timeout" in body_low or "timed out" in body_low) else None
        if (
            (
                "403" in body_low
                or "tos_violation" in body_low
                or "permission_denied" in body_low
                or "suspended" in body_low
                or "disabled" in body_low
                or "banned" in body_low
            )
            and TOS_403_RE.search(body)
        ):
            category = "403"
            if (_ACCOUNT_BAN_403_RE.search(body) is None) and (_VERIFY_CHALLENGE_403_RE.search(body) is not None):
                is_verify_challenge_403 = True
                label = "403 账号核验挑战 (Verify your account)"
            else:
                label = "403 TOS/权限拒绝"
        elif is_retry_line and is_net_disconnect:
            category = "retry"
            label = "代理/EOF 重试"
        elif m_to is not None:
            is_explicit_stream = m_to.group(1) is not None or ("stream idle timeout" in body_low)
            raw_dur = (m_to.group(1) or m_to.group(2) or "").strip().lower()
            dur_sec = _parse_duration_to_sec(raw_dur) if raw_dur else None
            # Generic "timed out after <dur>" below 30s (e.g. 500ms / 5s local RPC) must NOT false-alarm LLM stream timeout
            if (not is_explicit_stream) and (dur_sec is not None and dur_sec < 30.0):
                category = None
            elif source_class in (SourceClass.NON_INFERENCE, SourceClass.CONTENT_ECHO):
                timeout_kind = TimeoutKind.NON_INFERENCE
                category = None
            else:
                category = "timeout"
                parsed_dur_sec = dur_sec
                norm_dur = re.sub(r"^(\d+h)?(\d+m)0s$", lambda mm: (mm.group(1) or "") + mm.group(2), raw_dur) if raw_dur else ""
                if norm_dur.endswith("h0m"):
                    norm_dur = norm_dur[:-2]
                if is_net_disconnect:
                    timeout_kind = TimeoutKind.NETWORK_DISCONNECT
                    is_proxy_outage_timeout = True
                    label = f"网络断连超时 ({norm_dur})" if norm_dur else "网络断连超时"
                elif source_class == SourceClass.VERIFIED_INFERENCE:
                    timeout_kind = TimeoutKind.INFERENCE_SERVER
                    label = f"流超时 ({norm_dur})" if norm_dur else "流超时"
                else:
                    timeout_kind = TimeoutKind.UNVERIFIED_SOURCE
                    label = f"未归因流超时 ({norm_dur})" if norm_dur else "未归因流超时"
        elif (
            (not self._block_is_quota_429)
            and ("503" in body_low or "no capacity" in body_low or "resource_exhausted" in body_low)
            and HTTP_503_RE.search(body)
            and (_OAUTH_TOKEN_503_RE.search(body) is None)
            and (not is_net_disconnect)
        ):
            category = "503"
            if "no capacity" in body_low:
                label = "服务端 503 No capacity"
            elif "resource_exhausted" in body_low:
                label = "服务端 503 资源耗尽"
            else:
                label = "服务端 503 Unavailable"
        elif is_retry_line:
            category = "retry"
            label = "代理/流断连重试"

        if category is None:
            return None

        # On cold start, ignore lines that have no verifiable timestamp at all rather than stamping them as "now"
        if effective_ts <= 0.0:
            return None

        # Within a single multi-line JSON block, emit at most one event per category
        if is_continuation and category in self._block_emitted_cats:
            return None

        # Suppress follow-up errorreport.go echoes for an ignored non-inference goroutine (never mute real 403)
        if (
            goroutine_id
            and src_base == "errorreport.go"
            and category in ("503", "retry")
            and self._is_recent_ignored_goroutine(goroutine_id, effective_ts)
        ):
            return None
        if (
            goroutine_id
            and src_base == "errorreport.go"
            and category == "timeout"
            and self._is_recent_ignored_timeout_goroutine(goroutine_id, effective_ts)
        ):
            return None
        # Suppress narrow errorreport.go echoes exclusively for poll.go cloud-sync scope 403s (never mute hard ban/inference 403s)
        if (
            goroutine_id
            and src_base == "errorreport.go"
            and category == "403"
            and (_HARD_403_RE.search(body) is None)
            and self._is_recent_ignored_403_goroutine(goroutine_id, effective_ts)
        ):
            return None

        m_att = ATTEMPT_NUM_RE.search(body)
        attempt_num = m_att.group(1) if m_att else ""
        body_low_sig = body_low.strip()[:256]

        # Deduplicate cross-layer echoes of the exact same goroutine error (e.g. http_helpers/caller + errorreport.go)
        if goroutine_id and self._is_cross_layer_echo(
            goroutine_id,
            category,
            effective_ts,
            src_base,
            attempt_num=attempt_num,
            body_low_sig=body_low_sig,
        ):
            return None

        # Fallback echo suppression when prior line had no goroutine ID and errorreport.go echoes within 1.5s
        if src_base == "errorreport.go":
            last_cat = self._last_event_by_cat.get(category)
            if last_cat is not None:
                last_ts, last_gid, last_src_base = last_cat
                if abs(effective_ts - last_ts) <= 1.5 and last_src_base != "errorreport.go" and (not last_gid or last_gid == goroutine_id):
                    return None

        self._block_emitted_cats.add(category)
        self._mark_error_sig(
            goroutine_id,
            category,
            effective_ts,
            src_base,
            attempt_num=attempt_num,
            body_low_sig=body_low_sig,
        )
        self._last_event_by_cat[category] = (effective_ts, goroutine_id, src_base)

        hm = datetime.datetime.fromtimestamp(effective_ts).strftime("%H:%M:%S")
        clean_detail = mask_email(body.strip())
        if len(clean_detail) > 96:
            clean_detail = clean_detail[:93] + "..."
        summary = f"[{hm}] {label}"
        event_key = f"log:{category}:{int(effective_ts)}:{hash(clean_detail) & 0xFFFF:04x}"
        return (
            LogEvent(
                timestamp=effective_ts,
                category=category,
                summary=summary,
                event_key=event_key,
                duration_sec=parsed_dur_sec,
                is_proxy_outage_timeout=is_proxy_outage_timeout,
                is_verify_challenge_403=is_verify_challenge_403,
                is_verified_inference_503=(category == "503" and source_class == SourceClass.VERIFIED_INFERENCE),
                is_stage1_bound=False,
                timeout_kind=timeout_kind,
            ),
            timeout_kind,
        )

    def query_window_with_meta(self, since_ts: float, until_ts: float) -> List[Tuple[LogEvent, str]]:
        """Return `(LogEvent, timeout_kind)` pairs within `[since_ts, until_ts + 2.0]`."""
        hi = until_ts + 2.0
        return [
            (ev, tk)
            for ev, tk in zip(self._events, self._event_timeout_kinds)
            if since_ts <= ev.timestamp <= hi
        ]

    def timeout_kind_for_key(self, event_key: str) -> str:
        for ev, tk in zip(self._events, self._event_timeout_kinds):
            if ev.event_key == event_key:
                return tk
        return TimeoutKind.UNVERIFIED_SOURCE

    @staticmethod
    def _split_header_meta(line: str, fallback_ts: float, is_cold_start: bool = False) -> Tuple[Optional[float], str, str, str, str]:
        # 1. glog format: [ERROR: logging before google.Init: ]W1120 05:08:41.350309 607 file.go:54] body
        m_glog = GLOG_PREFIX_RE.match(line)
        if m_glog:
            sev = m_glog.group(1)
            mm, dd, hms = int(m_glog.group(2)), int(m_glog.group(3)), m_glog.group(4)
            frac = (m_glog.group(5) or "")[:6]
            usec = int(frac.ljust(6, "0")) if frac else 0
            goroutine_id, source, body = m_glog.group(6), m_glog.group(7), m_glog.group(8)
            now_dt = datetime.datetime.fromtimestamp(fallback_ts)
            try:
                h, mi, s = (int(p) for p in hms.split(":"))
                cand = now_dt.replace(month=mm, day=dd, hour=h, minute=mi, second=s, microsecond=usec)
                if cand.timestamp() > fallback_ts + 86400:
                    cand = cand.replace(year=now_dt.year - 1)
                return cand.timestamp(), sev, goroutine_id, source, body
            except ValueError:
                return None, sev, goroutine_id, source, body

        # 2. ISO / Go stdlog slash format: 2026/11/20 02:18:54 body
        m_full = FULL_TS_RE.match(line)
        if m_full:
            iso_norm = f"{m_full.group(1)}-{m_full.group(2)}-{m_full.group(3)}T{m_full.group(4)}"
            parsed = parse_iso_timestamp(iso_norm)
            return parsed, "", "", "", m_full.group(5)

        return None, "", "", "", line

    @classmethod
    def _split_header_and_body(cls, line: str, fallback_ts: float, is_cold_start: bool = False) -> Tuple[Optional[float], str, str]:
        ts, _sev, _gid, source, body = cls._split_header_meta(line, fallback_ts, is_cold_start=is_cold_start)
        return ts, source, body

    def get_counts(
        self,
        now_ts: float,
        window_min: int,
        account_since_ts: float = 0.0,
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        range_start_ts: Optional[float] = None,
        range_end_ts: Optional[float] = None,
        max_notable: Optional[int] = 3,
    ) -> Tuple[Dict[str, int], Dict[str, int], List[LogEvent]]:
        win_end = range_end_ts if range_end_ts is not None else now_ts
        default_start = win_end - max(1, window_min) * 60
        cutoff = max(range_start_ts if range_start_ts is not None else default_start, account_since_ts)
        today_start = datetime.datetime.fromtimestamp(now_ts).replace(
            hour=0, minute=0, second=0, microsecond=0
        ).timestamp()

        recent = {"503": 0, "timeout": 0, "403": 0, "retry": 0}
        today = {"503": 0, "timeout": 0, "403": 0, "retry": 0}
        in_window_notable: List[LogEvent] = []

        for ev in self._events:
            if account_filter_fn is not None and not account_filter_fn(ev.timestamp):
                continue
            if ev.timestamp >= today_start:
                today[ev.category] = today.get(ev.category, 0) + 1
            if cutoff <= ev.timestamp <= win_end + 2.0:
                recent[ev.category] = recent.get(ev.category, 0) + 1
                if ev.category in ("503", "timeout", "403"):
                    in_window_notable.append(ev)

        if max_notable is not None:
            return recent, today, (in_window_notable[-max_notable:] if max_notable > 0 else [])
        return recent, today, in_window_notable

    def get_category_events(
        self,
        now_ts: float,
        window_min: int,
        category: str,
        *,
        account_since_ts: float = 0.0,
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        range_start_ts: Optional[float] = None,
        range_end_ts: Optional[float] = None,
        limit: int = 12,
    ) -> List[LogEvent]:
        """Return up to ``limit`` most recent events of a specific category inside the active account & window."""
        win_end = range_end_ts if range_end_ts is not None else now_ts
        default_start = win_end - max(1, window_min) * 60
        cutoff = max(range_start_ts if range_start_ts is not None else default_start, account_since_ts)
        matched: List[LogEvent] = []
        for ev in self._events:
            if ev.category != category:
                continue
            if account_filter_fn is not None and not account_filter_fn(ev.timestamp):
                continue
            if cutoff <= ev.timestamp <= win_end + 2.0:
                matched.append(ev)
        return matched[-limit:] if limit > 0 else matched

    @staticmethod
    def _scan_proxy_burst_window(
        evs: List[Tuple[float, str, str]],
        window_sec: float,
        *,
        allow_single_stream_burst: bool = True,
    ) -> Tuple[int, float, float, int]:
        if len(evs) < 3:
            return 0, 0.0, 0.0, 0
        best_end_ts = 0.0
        best_start_ts = 0.0
        best_count = 0
        best_buckets = 0
        left = 0
        for right in range(len(evs)):
            r_ts = evs[right][0]
            while left < right and (r_ts - evs[left][0]) > window_sec:
                left += 1
            cnt = right - left + 1
            if cnt < 3:
                continue
            win_slice = evs[left : right + 1]
            buckets = {b for _, b, _ in win_slice}
            stream_gids = {g for _, b, g in win_slice if b == "stream"} if allow_single_stream_burst else set()
            if len(buckets) >= 2 or len(stream_gids) >= 3:
                # Track the latest burst window; if extending the same burst, accumulate max coverage
                if r_ts >= best_end_ts:
                    if best_end_ts > 0.0 and (r_ts - best_end_ts) <= window_sec:
                        best_end_ts = r_ts
                        best_count = max(best_count, cnt)
                        best_buckets = max(best_buckets, len(buckets))
                    else:
                        best_start_ts = evs[left][0]
                        best_end_ts = r_ts
                        best_count = cnt
                        best_buckets = len(buckets)
        if best_count < 3:
            return 0, 0.0, 0.0, 0
        return best_count, best_start_ts, best_end_ts, best_buckets

    def get_proxy_outage_detail(
        self,
        now_ts: float,
        window_min: int,
        account_since_ts: float = 0.0,
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        range_start_ts: Optional[float] = None,
        range_end_ts: Optional[float] = None,
    ) -> Tuple[int, float, float, int, str]:
        """Detect proxy outage bursts within the active account & window.

        Supports two complementary burst modes:
        1. ``"eof_60s"``: >=3 cross-endpoint (or >=3 stream-goroutine) disconnects/TLS timeouts within 60s.
        2. ``"tls_5m"``: >=3 cross-endpoint ``TLS handshake timeout`` errors within 300s (captures staggered proxy TLS stalls).

        Returns ``(burst_event_count, outage_start_ts, outage_end_ts, distinct_buckets, kind)``.
        """
        win_end = range_end_ts if range_end_ts is not None else now_ts
        default_start = win_end - max(1, window_min) * 60
        cutoff = max(range_start_ts if range_start_ts is not None else default_start, account_since_ts)

        all_evs: List[Tuple[float, str, str]] = []
        for ts, bucket, gid in self._proxy_eof_events:
            if account_filter_fn is not None and not account_filter_fn(ts):
                continue
            if cutoff <= ts <= win_end + 2.0:
                all_evs.append((ts, bucket, gid))
        all_evs.sort(key=lambda x: x[0])

        tls_evs: List[Tuple[float, str, str]] = []
        for ts, bucket, gid in self._proxy_tls_events:
            if account_filter_fn is not None and not account_filter_fn(ts):
                continue
            if cutoff <= ts <= win_end + 2.0:
                tls_evs.append((ts, bucket, gid))
        tls_evs.sort(key=lambda x: x[0])

        eof_res = self._scan_proxy_burst_window(all_evs, 60.0, allow_single_stream_burst=True)
        tls_res_60 = self._scan_proxy_burst_window(tls_evs, 60.0, allow_single_stream_burst=True)
        tls_res = self._scan_proxy_burst_window(tls_evs, 300.0, allow_single_stream_burst=False)
        eof_kind = (
            "tls_60s"
            if (eof_res[0] >= 3 and tls_res_60[0] >= eof_res[0] and abs(tls_res_60[2] - eof_res[2]) <= 1.0)
            else "eof_60s"
        )

        if eof_res[0] >= 3 and tls_res[0] >= 3:
            if tls_res[2] > eof_res[2] + 60.0:
                return tls_res[0], tls_res[1], tls_res[2], tls_res[3], "tls_5m"
            return eof_res[0], eof_res[1], eof_res[2], eof_res[3], eof_kind
        if eof_res[0] >= 3:
            return eof_res[0], eof_res[1], eof_res[2], eof_res[3], eof_kind
        if tls_res[0] >= 3:
            return tls_res[0], tls_res[1], tls_res[2], tls_res[3], "tls_5m"
        return 0, 0.0, 0.0, 0, ""

    def get_proxy_outage_info(
        self,
        now_ts: float,
        window_min: int,
        account_since_ts: float = 0.0,
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        range_start_ts: Optional[float] = None,
        range_end_ts: Optional[float] = None,
    ) -> Tuple[int, float, float, int]:
        """Detect a cross-endpoint / multi-stream proxy disconnect or TLS jitter burst within the active account & window.

        Returns ``(burst_event_count, outage_start_ts, outage_end_ts, distinct_buckets)`` for the latest burst,
        or ``(0, 0.0, 0.0, 0)`` if no genuine proxy outage occurred.
        """
        cnt, s_ts, e_ts, b_cnt, _kind = self.get_proxy_outage_detail(
            now_ts,
            window_min,
            account_since_ts=account_since_ts,
            account_filter_fn=account_filter_fn,
            range_start_ts=range_start_ts,
            range_end_ts=range_end_ts,
        )
        return cnt, s_ts, e_ts, b_cnt

    def has_proxy_outage_near_timeout(
        self,
        timeout_ts: float,
        dur_sec: Optional[float] = None,
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        account_since_ts: float = 0.0,
    ) -> bool:
        """Return True iff a stream timeout causally coincides with a genuine cross-endpoint proxy disconnect / TLS wave.

        Guards against real-T2 whitewashing:
        - Right-side lookahead capped strictly to +15s (blocks manual proxy-node switch after a real T2 timeout).
        - Enforces ``account_since_ts`` lower bound (prevents A -> B -> A account re-entry cross-session leakage).
        - Condition 2 requires either a continuous <=420s proxy-error chain from the burst tail into this stream
          (or burst tail <=600s before stream start) OR >=2 distinct proxy buckets failing during this stream itself.
        """
        if timeout_ts <= 0.0 or (not self._proxy_eof_events and not self._proxy_tls_events):
            return False
        eff_dur = min(1800.0, max(60.0, float(dur_sec))) if (dur_sec is not None and float(dur_sec) > 0.0) else 600.0
        req_start = timeout_ts - eff_dur
        hi_cap = timeout_ts + 15.0
        acct_floor = float(account_since_ts or 0.0)

        # Condition 1: Full cross-endpoint proxy burst occurred inside this stalled stream's lifetime window
        direct_lo = max(req_start - 180.0, acct_floor)
        cnt_direct, _, _, _ = self.get_proxy_outage_info(
            hi_cap,
            30,
            account_since_ts=acct_floor,
            account_filter_fn=account_filter_fn,
            range_start_ts=direct_lo,
            range_end_ts=hi_cap,
        )
        if cnt_direct >= 3:
            return True

        # Merge both queues (immune to one queue evicting older entries earlier) inside [max(timeout-1800, acct_floor), hi_cap]
        wave_lo = max(timeout_ts - 1800.0, acct_floor)
        seen_keys: set[Tuple[int, str, str]] = set()
        merged_evs: List[Tuple[float, str, str]] = []
        for q in (self._proxy_eof_events, self._proxy_tls_events):
            for ts, b, g in q:
                if ts < wave_lo or ts > hi_cap:
                    continue
                if account_filter_fn is not None and not account_filter_fn(ts):
                    continue
                dk = (int(round(ts * 1000.0)), b, g)
                if dk not in seen_keys:
                    seen_keys.add(dk)
                    merged_evs.append((ts, b, g))
        if not merged_evs:
            return False
        merged_evs.sort(key=lambda x: x[0])

        span_lo = max(req_start - 120.0, acct_floor)
        stream_hits = [e for e in merged_evs if span_lo <= e[0] <= hi_cap]
        if not stream_hits:
            return False

        cnt_wave, _w_s, outage_e, _w_b = self.get_proxy_outage_info(
            hi_cap,
            30,
            account_since_ts=acct_floor,
            account_filter_fn=account_filter_fn,
            range_start_ts=wave_lo,
            range_end_ts=hi_cap,
        )
        if cnt_wave < 3 or outage_e <= 0.0:
            return False

        # Condition 2b: This stream's own lifetime experienced >=2 distinct proxy buckets failing during an active 30m wave
        if len({b for _, b, _ in stream_hits}) >= 2:
            return True

        # Condition 2a: Burst ended close to stream start (<=600s) OR continuous <=420s error chain bridges burst to stream
        if outage_e >= req_start - 600.0:
            return True
        first_hit_ts = stream_hits[0][0]
        chain_ts = [e[0] for e in merged_evs if outage_e <= e[0] <= first_hit_ts]
        if len(chain_ts) >= 2 and all((chain_ts[i] - chain_ts[i - 1]) <= 420.0 for i in range(1, len(chain_ts))):
            return True
        return False

    def get_machine_today_counts(self, now_ts: float) -> Dict[str, int]:
        today_start = datetime.datetime.fromtimestamp(now_ts).replace(
            hour=0, minute=0, second=0, microsecond=0
        ).timestamp()
        today = {"503": 0, "timeout": 0, "403": 0, "retry": 0}
        for ev in self._events:
            if ev.timestamp >= today_start:
                today[ev.category] = today.get(ev.category, 0) + 1
        return today

    def get_latest_error_ts(
        self,
        now_ts: float,
        window_min: int,
        categories: Tuple[str, ...] = ("503", "timeout"),
        account_since_ts: float = 0.0,
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        range_start_ts: Optional[float] = None,
        range_end_ts: Optional[float] = None,
    ) -> float:
        win_end = range_end_ts if range_end_ts is not None else now_ts
        default_start = win_end - max(1, window_min) * 60
        cutoff = max(range_start_ts if range_start_ts is not None else default_start, account_since_ts)
        latest = 0.0
        for ev in self._events:
            if account_filter_fn is not None and not account_filter_fn(ev.timestamp):
                continue
            if cutoff <= ev.timestamp <= win_end + 2.0 and ev.category in categories and ev.timestamp > latest:
                latest = ev.timestamp
        return latest

    def get_latest_account_event_ts(
        self,
        account_filter_fn: Optional[Callable[[float], bool]] = None,
        since_ts: float = 0.0,
        categories: Tuple[str, ...] = ("503", "timeout", "403"),
    ) -> float:
        latest = 0.0
        for ev in self._events:
            if ev.timestamp < since_ts or ev.category not in categories:
                continue
            if account_filter_fn is not None and not account_filter_fn(ev.timestamp):
                continue
            if ev.timestamp > latest:
                latest = ev.timestamp
        return latest
