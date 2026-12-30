"""Core data models and snapshot structures for Antigravity Monitor."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional, Tuple

from core.monitor.constants import _DATACLASS_SLOTS
from core.slot_manager import SlotInventorySnapshot

@dataclass(frozen=True, **_DATACLASS_SLOTS)
class ModelSpeedThresholds:
    family: str                  # "carbon" | "neon" | "light" | "3p" | "default"
    slow_tps: float
    slow_ttft: float
    full_speed_tps: float
    t2_deg_median: float
    t2_healthy_median: float
    t2_latest_spike: float
    t2_extreme_spike: float


class _RawStepSlot(Mapping):
    """Memory-compact slotted Mapping replacing 10-key raw step dicts (~112B vs ~272B)."""

    __slots__ = (
        "step_index",
        "timestamp",
        "model",
        "input_tokens",
        "cache_read_tokens",
        "output_tokens",
        "after_checkpoint",
        "after_revert",
        "active_media_count",
        "active_media_bytes",
        "active_media_images",
        "active_media_videos",
        "active_media_audios",
        "active_media_docs",
        "is_error_retry",
    )
    _KEYS = (
        "step_index",
        "timestamp",
        "model",
        "input_tokens",
        "cache_read_tokens",
        "output_tokens",
        "after_checkpoint",
        "after_revert",
        "active_media_count",
        "active_media_bytes",
    )
    _EXTRA_READ_KEYS = frozenset((
        "active_media_images",
        "active_media_videos",
        "active_media_audios",
        "active_media_docs",
        "is_error_retry",
    ))
    _KEY_SET = frozenset(_KEYS)

    def __init__(
        self,
        step_index: Optional[int] = None,
        timestamp: float = 0.0,
        model: str = "",
        input_tokens: int = 0,
        cache_read_tokens: int = 0,
        output_tokens: int = 0,
        after_checkpoint: bool = False,
        after_revert: bool = False,
        active_media_count: int = 0,
        active_media_bytes: int = 0,
        is_error_retry: bool = False,
        active_media_images: int = 0,
        active_media_videos: int = 0,
        active_media_audios: int = 0,
        active_media_docs: int = 0,
    ) -> None:
        self.step_index = step_index
        self.timestamp = timestamp
        self.model = model
        self.input_tokens = input_tokens
        self.cache_read_tokens = cache_read_tokens
        self.output_tokens = output_tokens
        self.after_checkpoint = after_checkpoint
        self.after_revert = after_revert
        self.active_media_count = active_media_count
        self.active_media_bytes = active_media_bytes
        self.active_media_images = int(active_media_images or 0)
        self.active_media_videos = int(active_media_videos or 0)
        self.active_media_audios = int(active_media_audios or 0)
        self.active_media_docs = int(active_media_docs or 0)
        self.is_error_retry = bool(is_error_retry)

    def __getitem__(self, key: str) -> Any:
        if key in self._KEY_SET or key in self._EXTRA_READ_KEYS:
            return getattr(self, key)
        raise KeyError(key)

    def get(self, key: str, default: Any = None) -> Any:
        if key in self._KEY_SET or key in self._EXTRA_READ_KEYS:
            return getattr(self, key)
        return default

    def __contains__(self, key: object) -> bool:
        return key in self._KEY_SET or key in self._EXTRA_READ_KEYS

    def __iter__(self):
        return iter(self._KEYS)

    def __len__(self) -> int:
        return len(self._KEYS)

    def __eq__(self, other: object) -> bool:
        if isinstance(other, _RawStepSlot):
            return (
                self.step_index == other.step_index
                and self.timestamp == other.timestamp
                and self.model == other.model
                and self.input_tokens == other.input_tokens
                and self.cache_read_tokens == other.cache_read_tokens
                and self.output_tokens == other.output_tokens
                and self.after_checkpoint == other.after_checkpoint
                and self.after_revert == other.after_revert
                and self.active_media_count == other.active_media_count
                and self.active_media_bytes == other.active_media_bytes
                and self.active_media_images == other.active_media_images
                and self.active_media_videos == other.active_media_videos
                and self.active_media_audios == other.active_media_audios
                and self.active_media_docs == other.active_media_docs
                and self.is_error_retry == other.is_error_retry
            )
        if isinstance(other, Mapping):
            if len(other) != len(self._KEYS):
                return False
            for k in self._KEYS:
                if k not in other or other[k] != getattr(self, k):
                    return False
            return True
        return NotImplemented


@dataclass(frozen=True, **_DATACLASS_SLOTS)
class StepRecord:
    step_index: int
    timestamp: float
    model: str
    input_tokens: int
    cache_read_tokens: int
    output_tokens: int
    total_tokens: int
    hit_rate: float
    classification: str  # "hit" | "expected_cold" | "abnormal_miss"
    reason: str          # "cached" | "cached_diluted" | "first_turn" | "idle_rewarm" | "model_switch" | "compact_reset" | "revert_reset" | "small_ctx" | "first_cacheable" | "rule_change" | "abnormal_zero" | "partial_miss"
    context_delta: int = 0
    is_revert: bool = False
    is_compact: bool = False
    is_account_switch: bool = False
    active_media_count: int = 0
    active_media_bytes: int = 0
    active_media_images: int = 0
    active_media_videos: int = 0
    active_media_audios: int = 0
    active_media_docs: int = 0
    wasted_cold_tokens: int = 0


@dataclass
class ConversationSummary:
    conversation_id: str
    short_id: str
    model: str
    model_raw: str
    context_tokens: int
    max_context_tokens: int
    latest_hit_rate: float
    latest_cached_in: int
    latest_uncached_in: int
    latest_timestamp: float
    recent_steps: List[StepRecord]
    consec_miss: int
    consec_miss_start_step: int
    single_miss: bool
    wasted_cold_tokens: int
    freshness_remaining_sec: Optional[int]
    freshness_invalid_reason: str = ""  # non-empty when latest step abnormally lost cache (cr=0)
    abnormal_in_recent10: int = 0
    cacheable_in_recent10: int = 0
    recent10_hit_ratio: Optional[float] = None
    first_abnormal_step_in_recent10: int = 0
    ttft_sec: Optional[float] = None
    streaming_sec: Optional[float] = None
    tps: Optional[float] = None
    shard_tag: str = ""
    speed_status: str = "unknown"  # "ok" | "slow" | "unknown"
    recent_ttfts: List[Optional[float]] = field(default_factory=list)
    recent_tps_list: List[Optional[float]] = field(default_factory=list)
    ttft_avg_sec: Optional[float] = None
    ttft_max_sec: Optional[float] = None
    is_subagent: bool = False
    parent_conversation_id: str = ""
    parent_title: str = ""
    subagent_role: str = ""
    latest_context_delta: int = 0
    total_step_count: int = 0
    title: str = ""
    full_step_count: int = 0
    full_latest_timestamp: float = 0.0
    latest_cache_reason: str = ""
    active_media_count: int = 0
    active_media_bytes: int = 0
    active_media_images: int = 0
    active_media_videos: int = 0
    active_media_audios: int = 0
    active_media_docs: int = 0
    media_ttft_exempted: bool = False
    is_carryover_preview: bool = False
    large_ctx_ttft_allowance_sec: float = 0.0
    tail_consec_hits_after_abnormal: int = 0
    last_abnormal_ts: float = 0.0
    scoped_wasted_cold_tokens: int = 0
    sustained_slow: bool = False
    effective_slow_tps_th: float = 40.0
    effective_slow_ttft_th: float = 45.0
    freshness_window_sec: int = 210
    freshness_zone: str = ""  # "" | "invalid" | "rescue" | "warn" | "safe" | "expired"
    hit_avg10: Optional[float] = None          # Token-weighted cacheable hit ratio over recent 10 steps (0..100)
    hit_avg10_n: int = 0
    tps_avg10_n: int = 0
    tps_spread_pct: Optional[float] = None
    tps_regime_shift: bool = False
    last_user_input_ts: float = 0.0
    freshness_rescue_sec: int = 90            # Dynamic T_exp - T_safe
    freshness_expire_sec: int = 0             # Dynamic T_exp (seconds since last cache write)
    freshness_hit_prob_pct: Optional[int] = None
    freshness_basis: str = ""                 # "" | "measured" | "prior"
    _scoped_steps_all: List[StepRecord] = field(default_factory=list, repr=False, compare=False)
    _scoped_gens_all: List[Optional[Any]] = field(default_factory=list, repr=False, compare=False)


@dataclass(frozen=True, **_DATACLASS_SLOTS)
class ConversationDetailPoint:
    step_index: int
    timestamp: float
    model: str
    total_tokens: int
    context_delta: int
    input_tokens: int
    cache_read_tokens: int
    output_tokens: int
    hit_rate: float
    classification: str
    reason: str
    ttft_sec: Optional[float] = None
    tps: Optional[float] = None
    streaming_sec: Optional[float] = None
    is_revert: bool = False
    is_compact: bool = False
    is_account_switch: bool = False
    active_media_count: int = 0
    active_media_bytes: int = 0
    active_media_images: int = 0
    active_media_videos: int = 0
    active_media_audios: int = 0
    active_media_docs: int = 0


@dataclass
class ConversationDetailReport:
    conversation_id: str
    short_id: str
    is_subagent: bool
    model: str
    model_raw: str
    total_steps: int
    today_steps: int
    peak_context_tokens: int
    latest_context_tokens: int
    latest_context_delta: int
    max_context_tokens: int
    compact_count: int
    cache_hit_steps: int
    abnormal_miss_steps: int
    expected_cold_steps: int
    overall_cacheable_hit_ratio: Optional[float]
    avg_ttft_sec: Optional[float]
    p95_ttft_sec: Optional[float]
    max_ttft_sec: Optional[float]
    avg_tps: Optional[float]
    latest_tps: Optional[float]
    latest_ttft_sec: Optional[float]
    freshness_remaining_sec: Optional[int]
    freshness_invalid_reason: str
    freshness_window_sec: int
    points: List[ConversationDetailPoint] = field(default_factory=list)
    title: str = ""
    revert_count: int = 0
    scope_label: str = ""
    consec_miss: int = 0
    cacheable_token_hit_ratio: Optional[float] = None


@dataclass(frozen=True, **_DATACLASS_SLOTS)
class LogEvent:
    timestamp: float
    category: str   # "503" | "timeout" | "403" | "retry"
    summary: str
    event_key: str
    model: str = ""
    duration_sec: Optional[float] = None
    is_heavy_media_timeout: bool = False
    is_proxy_outage_timeout: bool = False
    is_verify_challenge_403: bool = False
    is_verified_inference_503: bool = False
    is_stage1_bound: bool = False
    media_count: int = 0
    media_bytes: int = 0
    culprit_cid: str = ""
    timeout_kind: str = "inference_server"  # inference_server | heavy_media | proxy_outage | network_disconnect | non_inference | unverified_source


@dataclass(frozen=True, **_DATACLASS_SLOTS)
class ModelPerfStats:
    model: str
    step_count: int
    hit_count: int
    abnormal_miss_count: int
    ttft_avg_sec: Optional[float]
    ttft_max_sec: Optional[float]
    latest_ttft_sec: Optional[float]
    tps_avg: Optional[float]
    latest_timestamp: float
    steps_after_last_t2: int = 0
    ttft_after_last_t2_avg: Optional[float] = None
    ttft_after_last_t2_latest: Optional[float] = None
    ttft_after_last_t2_median: Optional[float] = None
    main_steps_after_last_t2: int = 0
    main_ttft_after_last_t2_median: Optional[float] = None
    main_ttft_after_last_t2_latest: Optional[float] = None
    main_ttft_after_last_t2_recent2_max: Optional[float] = None
    main_adj_ttft_after_last_t2_median: Optional[float] = None
    main_adj_ttft_after_last_t2_latest: Optional[float] = None
    main_adj_ttft_after_last_t2_recent2_max: Optional[float] = None
    main_media_exempt_post_steps: int = 0
    main_unexempt_ttft_steps_after_last_t2: int = 0
    main_large_ctx_calibrated: bool = False
    model_key: str = ""
    main_fast_healthy_post_steps: int = 0


@dataclass
class QuotaPoolInfo:
    name: str  # "gemini" | "3p"
    five_hour_pct: Optional[float] = None
    weekly_pct: Optional[float] = None
    five_hour_reset_at: Optional[str] = None
    weekly_reset_at: Optional[str] = None
    model_count: int = 0
    five_hour_fraction: Optional[float] = None
    weekly_fraction: Optional[float] = None
    five_hour_reset_in_sec: Optional[int] = None
    weekly_reset_in_sec: Optional[int] = None
    burn_pct_per_hour: Optional[float] = None
    eta_exhaust_sec: Optional[int] = None
    will_exhaust_before_reset: bool = False
    weekly_burn_pct_per_hour: Optional[float] = None
    weekly_eta_exhaust_sec: Optional[int] = None
    weekly_pace_ratio: Optional[float] = None


@dataclass
class AccountQuotaInfo:
    email_masked: str = ""
    short_label: str = "离线"
    tier: str = ""
    five_hour_pct: Optional[float] = None
    weekly_pct: Optional[float] = None
    quota_family: str = "gemini"  # "gemini" | "3p"
    online: bool = False
    observed_at: float = 0.0
    plan_status: str = ""
    five_hour_reset_at: Optional[str] = None
    weekly_reset_at: Optional[str] = None
    pools: Dict[str, QuotaPoolInfo] = field(default_factory=dict)
    tier_label: str = ""
    tier_short: str = ""
    five_hour_reset_in_sec: Optional[int] = None
    weekly_reset_in_sec: Optional[int] = None
    burn_pct_per_hour: Optional[float] = None
    eta_exhaust_sec: Optional[int] = None
    will_exhaust_before_reset: bool = False
    weekly_pace_ratio: Optional[float] = None


@dataclass
class MonitorSnapshot:
    generated_at: float
    level: str            # "green" | "orange" | "red"
    grade: str            # "IDLE" | "T0" | "WARN" | "T1" | "T2" | "T3"
    headline: str
    sub_headline: str
    active_model: str
    primary_hit_rate: Optional[float]
    primary_hit_classification: str
    primary_tps: Optional[float]
    primary_ttft: Optional[float]
    primary_speed_status: str
    min_freshness_sec: Optional[int]
    min_freshness_conv: str
    min_freshness_ctx: int
    min_freshness_invalid_reason: str
    today_steps: int
    daily_steps_warn: int
    daily_steps_alert: int
    active_conversations: List[ConversationSummary]
    large_freshness_list: List[ConversationSummary]
    recent_503: int
    today_503: int
    recent_timeout: int
    today_timeout: int
    recent_403: int
    today_403: int
    recent_retry: int
    today_retry: int
    recent_events: List[LogEvent]
    wasted_cold_tokens_total: int
    max_consec_miss: int
    account: AccountQuotaInfo
    sliding_window_min: int
    freshness_window_sec: int
    alerts: List[Tuple[str, str, str]] = field(default_factory=list)
    primary_ttft_avg: Optional[float] = None
    primary_ttft_max: Optional[float] = None
    primary_recent_ttfts: List[Optional[float]] = field(default_factory=list)
    account_today_steps: int = 0
    total_today_steps: int = 0
    steps_scope_label: str = "全机"
    max_abnormal_recent10: int = 0
    worst_recent10_hit_ratio: Optional[float] = None
    pressure: str = "normal"  # "normal" | "warn" | "red" | "degraded" | "offline_unknown"
    main_today_steps: int = 0
    subagent_today_steps: int = 0
    total_main_today_steps: int = 0
    total_subagent_today_steps: int = 0
    last_1h_steps: int = 0
    peak_hour_steps_today: int = 0
    peak_hour_label: str = ""
    target_conversation: Optional[ConversationSummary] = None
    target_conversation_query: str = ""
    min_freshness_title: str = ""
    model_stats: List[ModelPerfStats] = field(default_factory=list)
    log_scope_label: str = "全机"
    machine_today_503: int = 0
    machine_today_timeout: int = 0
    machine_today_403: int = 0
    machine_today_retry: int = 0
    last_t2_error_ts: float = 0.0
    t2_recovery_note: str = ""
    available_accounts: List[str] = field(default_factory=list)
    view_account: str = ""
    resolved_account: str = ""
    is_custom_account_view: bool = False
    history_range: str = "30m"
    history_range_label: str = "近 30 分钟"
    is_historical_rating: bool = False
    rating_anchor_ts: float = 0.0
    range_steps: int = 0
    slot_inventory: Optional[SlotInventorySnapshot] = None
    is_host_idle_offline: bool = False
    primary_hit_reason: str = ""
    carryover_conversations: List[ConversationSummary] = field(default_factory=list)
    heavy_media_timeout_recent: int = 0
    proxy_outage_timeout_recent: int = 0
    proxy_outage_recent: int = 0
    proxy_outage_note: str = ""
    daily_steps_limit_mode: str = "default"
    daily_steps_limit_note: str = ""
    daily_steps_base_alert: int = 1200
    account_hist_safe_peak: int = 0
    rolling_24h_steps: Optional[int] = None
    account_24h_steps: Optional[int] = None
    total_24h_steps: Optional[int] = None
    main_24h_steps: int = 0
    subagent_24h_steps: int = 0
    total_main_24h_steps: int = 0
    total_subagent_24h_steps: int = 0
    peak_hour_steps_24h: int = 0
    peak_hour_label_24h: str = ""
    current_24h_has_degradation: bool = False
    hub_pid_alive: bool = False
    primary_hit_is_compact: bool = False
    primary_hit_is_revert: bool = False
    cache_culprit_summary: str = ""
    log_session_start_ts: float = 0.0
    min_freshness_window_sec: int = 210
    min_freshness_zone: str = ""
    expiring_soon_count: int = 0
    recent_events_by_cat: Dict[str, List[LogEvent]] = field(default_factory=dict)
    total_matched_conversations: int = 0
    total_matched_main: int = 0
    total_matched_sub: int = 0
    primary_sustained_slow: bool = False
    primary_effective_slow_tps_th: float = 40.0
    primary_effective_slow_ttft_th: float = 45.0
    primary_media_ttft_exempted: bool = False
    primary_large_ctx_ttft_allowance_sec: float = 0.0
    steps_detail_lines: Tuple[str, ...] = ()
    steps_peer_prior_peak: int = 0
    steps_peer_weight_pct: int = 0
    steps_effective_weighted_24h: int = 0
    steps_pool_24h: int = 0
    steps_gemini_24h: int = 0
    steps_3p_24h: int = 0
    steps_quota_headroom: Optional[int] = None
    steps_soft_over_limit: bool = False
    steps_low_quota_tightened: bool = False
    steps_high_deg_capped: bool = False
    steps_high_deg_ref_steps: int = 0
    account_tier_norm: str = ""
    primary_conversation_id: str = ""
    primary_hit_avg10: Optional[float] = None
    primary_hit_avg10_n: int = 0
    primary_tps_avg10_n: int = 0
    primary_tps_spread_pct: Optional[float] = None
    primary_tps_regime_shift: bool = False
    min_freshness_rescue_sec: int = 90
    min_freshness_expire_sec: int = 0
    min_freshness_hit_prob_pct: Optional[int] = None
    min_freshness_basis: str = ""
    steps_capacity_envelope: int = 0
    steps_adaptive_basis: str = "default"
    steps_throttle_belief_pct: int = 0
    steps_ignored_deg_events: int = 0
    steps_refuted_deg_events: int = 0
    steps_rate_limited_hold: bool = False
