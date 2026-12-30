"""Pure read-only telemetry engine facade for Antigravity desktop monitor.

Sub-modules under ``core.monitor`` own focused responsibilities:
  - ``core.monitor.constants``           Regexes, model fallback tables, and labels
  - ``core.monitor.models``              Core dataclasses & snapshot structures
  - ``core.monitor.formatting``          Formatters, thresholds, PBtxt parser & Win32/localhost probes
  - ``core.monitor.step_classifier``     Cache step classification, 24h rolling settlement & quota velocity
  - ``core.monitor.log_tailer``          Incremental Language Server log tailer
  - ``core.monitor.serializers``         JSON 1.0 & text summary/detail formatters
  - ``core.monitor.engine_transcripts``  Transcript, summary DB & title resolution mixin
  - ``core.monitor.engine_quota``        Account discovery, Hub RPC & Cockpit quota mixin
  - ``core.monitor.engine_diagnostics``  Health evaluation, T0-T3 grading, alerts & slot maintenance mixin
  - ``core.monitor.engine_poll``         End-to-end poll pipeline orchestration mixin

This module preserves 100% backward-compatible re-exports for existing callers and tests.
"""

from __future__ import annotations

import sys
import threading
from collections import OrderedDict, deque
from pathlib import Path
from typing import Any, Callable, Deque, Dict, List, Optional, Tuple

from core.account_ledger import AccountSwitchLedger
from core.config_store import DEFAULT_CONFIG, sanitize_config
from core.slot_manager import (
    MIN_PROTECT_AGE_MIN,
    SlotCleanupResult,
    SlotInventoryScanner,
    SlotInventorySnapshot,
    SlotSubagentCleaner,
    format_bytes_human,
)
from core.sqlite_reader import ConversationDbReader, ConversationDbSnapshot

# Re-export constants
from core.monitor.constants import (
    APP_ROOT,
    ATTEMPT_NUM_RE,
    CACHE_REASON_CN_MAP,
    COLD_SHORT_BADGE_MAP,
    CONTENT_ECHO_IGNORED_SOURCES,
    EMAIL_RE,
    EXTERNAL_TOOL_IGNORED_SOURCES,
    FRESHNESS_RESCUE_WINDOW_SEC,
    FULL_TS_RE,
    GLOG_PREFIX_RE,
    HISTORY_RANGE_SPECS,
    HTTP_503_RE,
    IGNORED_LOG_SOURCES,
    MODEL_ENUM_FALLBACK_MAP,
    MODEL_SHORT_MAP,
    NON_INFERENCE_403_POLL_MARKERS,
    NON_INFERENCE_IGNORED_SOURCES,
    NON_INFERENCE_RPC_MARKERS,
    RETRY_RE,
    STREAM_TIMEOUT_RE,
    T1_CONSEC_MISS_THRESHOLD,
    TOS_403_RE,
    _ACCOUNT_BAN_403_RE,
    _CONSEC_INVALID_RE,
    _DATACLASS_SLOTS,
    _DEG_KIND_RANK,
    _DIAG_LOG_MAX_BYTES,
    _DURATION_TOKEN_RE,
    _EXPLICIT_HTTP_503_RE,
    _FAST_CREATED_AT_RE,
    _FAST_CR_TOK_RE,
    _FAST_IN_TOK_RE,
    _FAST_MODEL_RE,
    _FAST_OUT_TOK_RE,
    _FAST_STEP_IDX_RE,
    _FIVE_HOUR_MAX_RESET_WINDOW_SEC,
    _HARD_403_RE,
    _LOG_FAST_KEYWORDS,
    _NORM_MODEL_RE,
    _OAUTH_TOKEN_503_RE,
    _PBTXT_TITLE_RE,
    _PROXY_EOF_RE,
    _PROXY_IGNORED_SOURCES,
    _QUOTA_429_RE,
)

# Re-export models
from core.monitor.models import (
    AccountQuotaInfo,
    ConversationDetailPoint,
    ConversationDetailReport,
    ConversationSummary,
    LogEvent,
    ModelPerfStats,
    ModelSpeedThresholds,
    MonitorSnapshot,
    QuotaPoolInfo,
    StepRecord,
    _RawStepSlot,
)

# Re-export formatting & probe utilities
from core.monitor.formatting import (
    _build_localhost_opener,
    _clean_model_hint,
    _compute_freshness_zone,
    _epoch_to_iso_local,
    _epoch_to_iso_utc,
    _format_freshness_invalid_reason,
    _get_kernel32,
    _get_windows_pid_creation_ft,
    _inspect_windows_pid,
    _is_hub_language_server_pid,
    _is_light_immune_model,
    _is_windows_pid_alive,
    _mask_identifier,
    _normalize_reset_time,
    _normalize_tier_norm,
    _open_localhost_url,
    _parse_duration_to_sec,
    classify_speed_model_family,
    compute_large_ctx_ttft_allowance,
    compute_weighted_avg_tps,
    default_antigravity_paths,
    format_countdown,
    format_delta_tokens,
    format_freshness_status,
    format_media_size,
    format_media_tag,
    format_model_name,
    format_relative_age,
    format_tokens,
    is_severe_freshness_invalid,
    mask_email,
    normalize_model_compare_key,
    parse_iso_timestamp,
    parse_pbtxt_title,
    resolve_cache_visual_tier,
    resolve_gen_clean_tps,
    resolve_latest_same_family_tps,
    resolve_model_freshness_window_sec,
    resolve_model_label,
    resolve_model_speed_thresholds,
    resolve_tier_display,
    short_email_label,
    truncate_display_width,
)

# Re-export classifier, log tailer & serializers
from core.monitor.step_classifier import (
    _align_steps_with_gen_history,
    _freshness_sort_key,
    _get_compute_adaptive_steps_v2,
    _is_five_hour_clamped_by_weekly,
    _is_reset_beyond_five_hour_window,
    _is_reset_matching_weekly,
    _pick_more_severe_deg_kind,
    _pick_preferred_deg_at,
    _tier_deg_min,
    classify_steps,
    compute_adaptive_daily_steps_limits,
    compute_cli_exit_code,
    compute_pressure,
    compute_quota_pool_velocity,
    compute_settled_rolling_24h_records,
    reconcile_model_switches_from_gens,
)
from core.monitor.log_tailer import LanguageServerLogTailer
from core.monitor.serializers import (
    _format_hit_with_cold_badge,
    _serialize_conversation_summary,
    format_detail_text_report,
    format_json_snapshot,
    format_text_summary,
)

# Engine mixins
from core.monitor.engine_diagnostics import DiagnosticsAndEvaluationMixin
from core.monitor.engine_poll import PollPipelineMixin
from core.monitor.engine_quota import QuotaAndAccountMixin
from core.monitor.engine_transcripts import TranscriptAndHistoryMixin
from core.monitor.freshness_stats import (
    FRESH_STATS_FILE_NAME,
    FreshnessCurve,
    FreshnessStatsStore,
    eval_idle_rewarm_streak,
    fresh_family_index,
)


class AntigravityMonitorEngine(
    PollPipelineMixin,
    TranscriptAndHistoryMixin,
    QuotaAndAccountMixin,
    DiagnosticsAndEvaluationMixin,
):
    """Thread-safe read-only monitoring engine combining transcripts, SQLite, logs, and Hub quota."""

    def __init__(
        self,
        config: Optional[Dict[str, Any]] = None,
        paths: Optional[Dict[str, Path]] = None,
        read_only: bool = False,
        should_yield_fn: Optional[Callable[[], bool]] = None,
    ) -> None:
        self.config = sanitize_config(config or DEFAULT_CONFIG)
        self.read_only: bool = bool(read_only)
        self._should_yield_fn: Optional[Callable[[], bool]] = should_yield_fn
        self._poll_yield_budget_remaining: float = 0.0
        self._poll_seq: int = 0
        self._in_poll: bool = False
        self._vscdb_last_stat_poll_seq: int = -1
        self._static_conv_agg_cache: "OrderedDict[str, Tuple[Tuple[Any, ...], Dict[str, Any]]]" = OrderedDict()
        base_paths = default_antigravity_paths()
        if paths:
            base_paths.update(paths)
        self.brain_dir = Path(base_paths["brain_dir"])
        self.conversations_dir = Path(base_paths["conversations_dir"])
        self.daemon_dir = Path(base_paths["daemon_dir"])
        self.ls_log_path = Path(base_paths["ls_log_path"])
        self.cockpit_quota_db = Path(base_paths["cockpit_quota_db"])
        cockpit_logs_dir = base_paths.get("cockpit_logs_dir")
        ledger_path = base_paths.get("ledger_path")
        diag_log_path = base_paths.get("diag_log_path")
        vscdb_path = base_paths.get("vscdb_path")
        annotations_dir = base_paths.get("annotations_dir")
        global_rules_path = base_paths.get("global_rules_path")
        freshness_stats_path = base_paths.get("freshness_stats_path")
        if freshness_stats_path is None and not paths:
            freshness_stats_path = Path(APP_ROOT) / FRESH_STATS_FILE_NAME
        # In isolated test harnesses where daemon_dir is overridden without explicit ledger_path/cockpit_logs_dir/vscdb_path/annotations_dir/global_rules_path/diag_log_path,
        # avoid reading the host's real Cockpit logs, VSCode state DB, annotations, GEMINI.md, or polluting the real local ledger/diag files.
        if paths and "ledger_path" not in paths:
            ledger_path = None
        if paths and "diag_log_path" not in paths:
            diag_log_path = None
        if paths and "cockpit_logs_dir" not in paths:
            cockpit_logs_dir = None
        if paths and "vscdb_path" not in paths:
            vscdb_path = None
        if paths and "annotations_dir" not in paths:
            annotations_dir = None
        if paths and "global_rules_path" not in paths:
            global_rules_path = None

        self.diag_log_path: Optional[Path] = (
            None if (self.read_only or diag_log_path is None) else Path(diag_log_path)
        )
        self.vscdb_path: Optional[Path] = Path(vscdb_path) if vscdb_path is not None else None
        self.annotations_dir: Optional[Path] = Path(annotations_dir) if annotations_dir is not None else None
        self.global_rules_path: Optional[Path] = Path(global_rules_path) if global_rules_path is not None else None
        self._last_observed_rules_mtime_ns: int = -1
        summaries_db_path = base_paths.get("summaries_db_path")
        if paths and "summaries_db_path" not in paths:
            summaries_db_path = self.conversations_dir.parent / "conversation_summaries.db"
        self.summaries_db_path: Path = Path(summaries_db_path) if summaries_db_path is not None else (self.conversations_dir.parent / "conversation_summaries.db")
        self._lock = threading.RLock()
        self._transcript_cache: "OrderedDict[str, Tuple[Tuple[int, int], List[Any], bool, bool]]" = OrderedDict()
        self._transcript_inc_state: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
        self._transcript_error_ts: "OrderedDict[str, List[Tuple[float, str, int, int, int]]]" = OrderedDict()
        self._transcript_tail_meta: "OrderedDict[str, Tuple[List[Tuple[float, int, int, int]], int, int, int]]" = OrderedDict()
        self._hist_daily_profiles_cache_key: Tuple[Any, ...] = ()
        self._hist_daily_profiles_cache_ts: float = 0.0
        self._hist_daily_profiles_cache: Dict[str, Dict[str, Dict[str, Any]]] = {}
        self._hist_hourly_buckets_cache: Dict[str, Dict[int, Dict[str, Any]]] = {}
        self._classified_cache: "OrderedDict[str, Tuple[Tuple[Any, ...], List[StepRecord]]]" = OrderedDict()
        self._full_align_cache: "OrderedDict[Tuple[str, Tuple[int, int], int, int], List[Optional[Any]]]" = OrderedDict()
        self._subagent_hint_cache: "OrderedDict[str, Tuple[int, bool]]" = OrderedDict()
        self._summary_db_meta_stamp: Optional[Tuple[int, int, int, int]] = None
        self._summary_db_meta_cache: Dict[str, Tuple[bool, str, str, str]] = {}
        self._conv_titles: Dict[str, str] = {}
        self._annotation_title_cache: "OrderedDict[str, Tuple[Tuple[int, int], str]]" = OrderedDict()
        self._vscdb_titles_stamp: Optional[Tuple[int, int]] = None
        self._vscdb_titles_cache: Dict[str, str] = {}
        self._db_reader = ConversationDbReader(self.conversations_dir, max_cache_entries=64, tail_rows=16)
        self._log_tailer = LanguageServerLogTailer(self.ls_log_path, max_events=1500)
        self._ledger = AccountSwitchLedger(
            ledger_path=ledger_path,
            cockpit_logs_dir=cockpit_logs_dir,
            read_only=self.read_only,
        )
        journal_path = None if self.read_only else (Path(__file__).resolve().parent.parent / "logs" / "slot_cleanup_journal.jsonl")
        if paths and "slot_journal_path" in paths:
            journal_path = None if self.read_only else Path(paths["slot_journal_path"])
        self.slot_scanner = SlotInventoryScanner(
            conversations_dir=self.conversations_dir,
            brain_dir=self.brain_dir,
            summaries_db_path=self.summaries_db_path,
            cache_ttl_sec=15.0,
        )
        self.slot_cleaner = SlotSubagentCleaner(self.slot_scanner, journal_path=journal_path)
        self._offline_since_ts: float = 0.0
        self._last_auto_clean_ts: float = 0.0
        self._last_periodic_auto_clean_ts: float = 0.0
        self._last_auto_clean_summary: str = ""
        self._account_cache: AccountQuotaInfo = AccountQuotaInfo()
        self._active_hub_pid: int = 0
        self._active_hub_port: int = 0
        self._active_hub_token: str = ""
        self._active_hub_creation_ft: int = 0
        self._any_hub_pid_alive: bool = False
        self._account_rpc_fail_count: int = 0
        self._last_account_rpc_ok_ts: float = 0.0
        self._last_probe_any_hub_pid_alive: bool = False
        self._last_probe_seq: int = 0
        self._last_probe_diag: Dict[str, Any] = {}
        self._last_diag_state: str = ""
        self._last_diag_log_ts: float = 0.0
        self._last_account_poll: float = 0.0
        self._last_titles_poll_ts: float = 0.0
        self._last_weekly_poll_ts: float = 0.0
        self._last_weekly_ok_ts: float = 0.0
        self._last_weekly_email: str = ""
        self._last_weekly_pools: Dict[
            str,
            Tuple[Optional[float], Optional[str], Optional[float], Optional[str], Optional[float], Optional[float]],
        ] = {}
        self._cockpit_weekly_cache_key: Tuple[Any, ...] = ()
        self._cockpit_weekly_cache_rows: Dict[str, Tuple[Any, float, Any]] = {}
        self._last_quota_family: str = "gemini"
        self._baseline_ready: bool = False
        self._emitted_alert_keys: Deque[str] = deque(maxlen=256)
        self._steps_alert_state: Dict[str, Tuple[float, bool, int]] = {}
        self._recorded_deg_anchors: "OrderedDict[Tuple[str, int], Optional[int]]" = OrderedDict()
        self._media_size_cache: "OrderedDict[str, int]" = OrderedDict()
        self._model_enum_map: "OrderedDict[str, str]" = OrderedDict()
        self._model_enum_map_version: int = 0
        self._quota_sample_rings: "OrderedDict[Tuple[str, str], Deque[Tuple[float, Optional[float], Optional[float], str, str]]]" = OrderedDict()
        # Dynamic cache freshness statistics (sidecar fresh_stats_v1.json; never written in read_only mode)
        self.freshness_stats_path: Optional[Path] = Path(freshness_stats_path) if freshness_stats_path is not None else None
        loaded_store: Optional[FreshnessStatsStore] = None
        if self.freshness_stats_path is not None and self.freshness_stats_path.is_file():
            loaded_store = FreshnessStatsStore.load_from_path(str(self.freshness_stats_path))
        self._freshness_store: FreshnessStatsStore = loaded_store if loaded_store is not None else FreshnessStatsStore()
        self._freshness_needs_backfill: bool = not self._freshness_store.has_measured_data()
        self._fresh_fed_ts: "OrderedDict[str, float]" = OrderedDict()
        self._fresh_last_save_ts: float = 0.0
        self._last_primary_cid: str = ""


def main() -> None:
    if hasattr(sys.stdout, "reconfigure"):
        try:
            sys.stdout.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass
    engine = AntigravityMonitorEngine(read_only=True)
    snap = engine.poll(force_account=True)
    print(format_text_summary(snap))


if __name__ == "__main__":
    main()
