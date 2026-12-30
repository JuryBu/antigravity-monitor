"""Shared constants, regexes, model enum fallback maps, and labels for Antigravity Monitor."""

from __future__ import annotations

import re
import sys
from pathlib import Path
from typing import Any, Dict, Tuple

_DATACLASS_SLOTS: Dict[str, Any] = {"slots": True} if sys.version_info >= (3, 10) else {}


EMAIL_RE = re.compile(
    r"(?<![A-Za-z0-9._%+-])(?<!\*)([A-Za-z0-9._%+-]+)@([A-Za-z0-9.-]+\.[A-Za-z]{2,})(?![A-Za-z0-9.-])",
    re.ASCII,
)


RETRY_RE = re.compile(r"(?:^|[\s\[/\\])(?:run|retry|machine_generate)\.go:\d+\].*attempt\s+\d+\s+failed", re.IGNORECASE)


_PROXY_EOF_RE = re.compile(
    r"(?:\bunexpected\s+eof\b|:\s*eof\b|\bforcibly closed\b|\bconnection reset\b|\bbroken pipe\b|\btls handshake timeout\b)",
    re.IGNORECASE,
)


_PROXY_IGNORED_SOURCES = frozenset({"runner.go", "llm_monitor.go", "extract_searchable_content.go"})


_FAST_CREATED_AT_RE = re.compile(r'"created_at"\s*:\s*"([^"]+)"')


_FAST_STEP_IDX_RE = re.compile(r'"step_index"\s*:\s*(\d+)')


_FAST_MODEL_RE = re.compile(r'"model"\s*:\s*"([^"]*)"')


_FAST_IN_TOK_RE = re.compile(r'"input_tokens"\s*:\s*(\d+)')


_FAST_CR_TOK_RE = re.compile(r'"cache_read_tokens"\s*:\s*(\d+)')


_FAST_OUT_TOK_RE = re.compile(r'"output_tokens"\s*:\s*(\d+)')


# Strip Go/glog wrapper prefix so timestamp microseconds (e.g. .350309) and "ERROR: logging before google.Init:" never false-match!
GLOG_PREFIX_RE = re.compile(
    r"^(?:ERROR:\s+logging before google\.Init:\s+)?([IWEF])(\d{2})(\d{2})\s+(\d{2}:\d{2}:\d{2})(?:\.(\d+))?\s+(\d+)\s+([^\]]+)\]\s*(.*)$"
)


ATTEMPT_NUM_RE = re.compile(r"\battempt\s+(\d+)\b", re.IGNORECASE)


# Supports both ISO-8601 (YYYY-MM-DD...) and Go stdlog slash dates (YYYY/MM/DD HH:MM:SS)
FULL_TS_RE = re.compile(
    r"^.{0,12}?(\d{4})[-/](\d{2})[-/](\d{2})[T ](\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?)\s*(.*)$"
)


# Strict upstream HTTP/gRPC error patterns (evaluated ONLY against stripped message body)
HTTP_503_RE = re.compile(
    r"(?:no capacity|resource_exhausted|\b(?:http(?:\s+status)?|status(?:\s+code)?|error\s+code|code)\s*[:=]?\s*503\b|\b503\s+(?:service\s+)?unavailable\b)",
    re.IGNORECASE,
)


# Explicit HTTP 429 / user model-quota exhaustion markers (NOT server-side 503 / T2 throttling)
_QUOTA_429_RE = re.compile(
    r"(?:\b(?:http(?:\s+status)?|status(?:\s+code)?|error\s+code|code)\s*[:=]?\s*429\b"
    r"|\"code\"\s*:\s*429\b"
    r"|\b429\s+too\s+many\s+requests\b"
    r"|exhausted\s+your\s+capacity\s+on\s+this\s+model"
    r"|your\s+quota\s+will\s+reset\s+after)",
    re.IGNORECASE,
)


_EXPLICIT_HTTP_503_RE = re.compile(
    r"(?:\b(?:http(?:\s+status)?|status(?:\s+code)?|error\s+code|code)\s*[:=]?\s*503\b|\"code\"\s*:\s*503\b|\b503\s+(?:service\s+)?unavailable\b)",
    re.IGNORECASE,
)


STREAM_TIMEOUT_RE = re.compile(
    r"(?:stream idle timeout(?:\s*\((\d+(?:\.\d+)?(?:h|m|s|ms)(?:[0-9.]*(?:h|m|s|ms))*)\))?|timed out after\s+(\d+(?:\.\d+)?(?:h|m|s|ms)(?:[0-9.]*(?:h|m|s|ms))*))",
    re.IGNORECASE,
)


_DURATION_TOKEN_RE = re.compile(r"(\d+(?:\.\d+)?)(ms|h|m|s)", re.IGNORECASE)


T1_CONSEC_MISS_THRESHOLD = 3


_CONSEC_INVALID_RE = re.compile(r"连掉\s*(\d+)\s*步")


_DEG_KIND_RANK: Dict[str, int] = {
    "": 0,
    "t1_single": 1,
    "t1_multi": 2,
    "t2": 3,
    "t3": 4,
}


TOS_403_RE = re.compile(
    r"(?:"
    r"tos_violation"
    r"|account[\s_]+(?:suspended|disabled|banned)"
    r"|permission_denied[^a-z0-9]{0,48}(?:code\s*[:=]?\s*)?403\b"
    r"|(?:status|http|code)[^0-9]{0,16}403\b.{0,48}permission_denied"
    r"|(?:streamgeneratecontent|generatecontent)\b.{0,80}(?:permission_denied|(?:http(?:\s+status)?|status(?:\s+code)?|error\s+code|code)\s*[:=]?\s*403\b|\b403\s+forbidden\b)"
    r")",
    re.IGNORECASE,
)


# Content-echo / safety-commentary & external-tool sources must NEVER trigger model 503 OR account-ban 403
CONTENT_ECHO_IGNORED_SOURCES = (
    "extract_searchable_content.go",
    "llm_monitor.go",
    "runner.go",
    "conversationsearch",
)


EXTERNAL_TOOL_IGNORED_SOURCES = (
    "mcp_manager.go",
)


# Non-inference internal RPC & auxiliary tool sources (e.g. image generator, plugin watchers):
# ignore non-inference 503/429/timeout/retry, only allow strict error-context hard-ban 403
NON_INFERENCE_IGNORED_SOURCES = (
    "code_assist_client.go",
    "telemetry.go",
    "mesh_routing.go",
    "remote_control.go",
    "remote_control_v2.go",
    "generate_image.go",
    "remote_plugin_watch.go",
    "remote_plugin.go",
    "plugin_watch.go",
    "plugin_manager.go",
    "marketplace.go",
    "cloud_sync.go",
    "watcher.go",
    "file_watch.go",
    "sync_client.go",
    "notification.go",
    "updater.go",
    "ls_client.go",
    "analytics.go",
)

# Canonical alias aligned with Rust `constants.rs`.
NON_INFERENCE_SOURCES = NON_INFERENCE_IGNORED_SOURCES

# Verified LLM inference call-stack sources (never bypass NON_INFERENCE_RPC_MARKERS).
VERIFIED_INFERENCE_SOURCES = (
    "run.go",
    "retry.go",
    "machine_generate.go",
    "http_helpers.go",
    "chat_client.go",
    "stream_client.go",
    "model_client.go",
    "agent_executor.go",
    "executor.go",
)

# Transport/network disconnect markers isolated from server-side T2 throttling.
NETWORK_DISCONNECT_MARKERS = (
    "unexpected eof",
    ": eof",
    "(eof)",
    "eof)",
    "eof,",
    "forcibly closed",
    "connection reset",
    "broken pipe",
    "wsarecv",
    "wsasend",
    "tls handshake timeout",
    "i/o timeout",
    "dial tcp",
    "no such host",
    "proxyconnect",
    "502 bad gateway",
    "504 gateway timeout",
    "bad gateway",
    "gateway timeout",
)

# Independent `helium` model family prior constants (1:1 with Rust `constants.rs`).
HELIUM_MAX_PLAUSIBLE_TPS: float = 550.0
HELIUM_DEFAULT_SLOW_TPS: float = 50.0
HELIUM_DEFAULT_SLOW_TTFT_SEC: float = 40.0
HELIUM_DEFAULT_FULL_SPEED_TPS: float = 100.0
HELIUM_DEFAULT_FRESHNESS_WINDOW_SEC: int = 150


IGNORED_LOG_SOURCES = (
    CONTENT_ECHO_IGNORED_SOURCES + EXTERNAL_TOOL_IGNORED_SOURCES + NON_INFERENCE_IGNORED_SOURCES
)


# Non-inference background RPCs (analytics, telemetry, experiments, profile, metadata, remote-control signaling, oauth) must never trigger model 503/T2 alerts
NON_INFERENCE_RPC_MARKERS = (
    "recordtrajectoryanalytics",
    "recording trajectory segment analytics",
    "writetrajectoryacls",
    "readtrajectoryacls",
    "trajectoryacls",
    "conversationgrants",
    "listexperiments",
    "fetchconfig",
    "loadcodeassist",
    "fetchavailablemodels",
    "retrieveuserquota",
    "recordsidecarevent",
    "counttokens",
    "clearcut",
    "peopleinfo",
    "pollsignalingmessages",
    "signaling poll",
    "[remote-control-",
    "jetski-webchannel.googleapis.com",
    "v1internal:notifyuser",
    "getcascadenuxes",
    "cascadenuxes",
    "fetchuserinfo",
    "oauth2/v2/userinfo",
    "play.googleapis.com/log",
    "failed to get profile picture",
    "googleusercontent.com",
    "remote:listprojects",
    "remote:listconversations",
    "getconversationmetadata",
    "oauth2.googleapis.com/token",
    "failed to get oauth token",
    "remote plugin watch",
    "remotepluginwatch",
    "watchplugins",
    "streampluginupdates",
    "plugin watch",
    "remote_plugin",
    "watchconversations",
    "watchprojects",
    "watchsummaries",
    "watchworkspaces",
    "watchtrajectories",
    "watchstate",
    "streamchanges",
    "eventsubscription",
    "keepalive",
    "heartbeat",
    "getchangelog",
    "checkforupdate",
    "fetchprompts",
    "listplugins",
    "getplugin",
    "listmcpservers",
    "listworkspace",
)


# Narrow cloud-sync poll 403 markers on poll.go (missing optional aicode OAuth scope on older tokens, NOT account TOS ban)
NON_INFERENCE_403_POLL_MARKERS = (
    "cloud projects poll",
    "cloud summaries poll",
    "insufficient authentication scopes",
)


# Hard ban / real inference 403 markers that MUST NEVER be muted by poll.go / errorreport.go 403 filters
_HARD_403_RE = re.compile(
    r"(?:tos_violation|account[\s_]+(?:suspended|disabled|banned)|streamgeneratecontent|generatecontent)",
    re.I,
)


# Strict account-ban 403 pattern (excludes boolean config fields like account_disabled=false)
_ACCOUNT_BAN_403_RE = re.compile(
    r"(?:tos_violation|account[\s_]+(?:suspended|disabled|banned)(?!\s*[:=]\s*false\b))",
    re.I,
)

# Google account verification challenge 403 pattern (distinct from permanent TOS ban)
_VERIFY_CHALLENGE_403_RE = re.compile(
    r"(?:verify[ \t]+your[ \t]+account|verification[ \t]+required|validation[_\t ]+required|validate[ \t]+your[ \t]+account)",
    re.I,
)


# Narrow pattern for an OAuth token endpoint 503 wrapped inside an inference URL error (never mutes 403/retry/goroutine)
_OAUTH_TOKEN_503_RE = re.compile(
    r"oauth2\.googleapis\.com/token[\"']?\s*:\s*[^\r\n]{0,120}(?:503|service\s+unavailable)",
    re.I,
)


# Static offline fallback for Antigravity protobuf model_enum values (merged with live GetUserStatus clientModelConfigs)
MODEL_ENUM_FALLBACK_MAP: Dict[str, str] = {
    "MODEL_PLACEHOLDER_M559": "Gemini Helium (XHigh)",
    "MODEL_PLACEHOLDER_M556": "Gemini Helium (High)",
    "MODEL_PLACEHOLDER_M557": "Gemini Helium (Medium)",
    "MODEL_PLACEHOLDER_M558": "Gemini Helium (Low)",
    "MODEL_PLACEHOLDER_M535": "Gemini 4 Neon (XHigh)",
    "MODEL_PLACEHOLDER_M532": "Gemini 4 Neon (High)",
    "MODEL_PLACEHOLDER_M533": "Gemini 4 Neon (Medium)",
    "MODEL_PLACEHOLDER_M534": "Gemini 4 Neon (Low)",
    "MODEL_PLACEHOLDER_M427": "Gemini 4 Carbon (High)",
    "MODEL_PLACEHOLDER_M437": "Gemini 4 Carbon (Medium)",
    "MODEL_PLACEHOLDER_M438": "Gemini 4 Carbon (Low)",
    "MODEL_PLACEHOLDER_M417": "Gemini 4 Argon (High)",
    "MODEL_PLACEHOLDER_M418": "Gemini 4 Argon (Medium)",
    "MODEL_PLACEHOLDER_M419": "Gemini 4 Argon (Low)",
    "MODEL_PLACEHOLDER_M528": "Gemini 4 Hydrogen (XHigh)",
    "MODEL_PLACEHOLDER_M525": "Gemini 4 Hydrogen (High)",
    "MODEL_PLACEHOLDER_M530": "Gemini 4 Hydrogen (High)",
    "MODEL_PLACEHOLDER_M526": "Gemini 4 Hydrogen (Medium)",
    "MODEL_PLACEHOLDER_M527": "Gemini 4 Hydrogen (Low)",
    "MODEL_PLACEHOLDER_M537": "Orchestrator (Neon)",
    "MODEL_PLACEHOLDER_M667": "Orchestrator (Carbon)",
    "MODEL_PLACEHOLDER_M681": "Orchestrator (Argon)",
    "MODEL_PLACEHOLDER_M318": "Gemini 3.8 Flash (High)",
    "MODEL_PLACEHOLDER_M319": "Gemini 3.8 Flash (Medium)",
    "MODEL_PLACEHOLDER_M320": "Gemini 3.8 Flash (Low)",
    "MODEL_PLACEHOLDER_M26": "Claude Opus 4.6 (Thinking)",
    "MODEL_PLACEHOLDER_M35": "Claude Sonnet 4.6 (Thinking)",
    "MODEL_PLACEHOLDER_M400": "Claude Opus 5.5 (Low)",
    "MODEL_PLACEHOLDER_M401": "Claude Opus 5.5 (Medium)",
    "MODEL_PLACEHOLDER_M402": "Claude Opus 5.5 (High)",
    "MODEL_PLACEHOLDER_M403": "Claude Sonnet 5.5 (Low)",
    "MODEL_PLACEHOLDER_M404": "Claude Sonnet 5.5 (Medium)",
    "MODEL_PLACEHOLDER_M405": "Claude Sonnet 5.5 (High)",
    "MODEL_OPENAI_GPT_OSS_120B_MEDIUM": "GPT-OSS 120B (Medium)",
}


MODEL_SHORT_MAP = (
    ("gemini-4-helium-xhigh", "Helium XHigh"),
    ("gemini-helium-xhigh", "Helium XHigh"),
    ("gemini-4-helium-high", "Helium High"),
    ("gemini-helium-high", "Helium High"),
    ("gemini-4-helium-medium", "Helium Med"),
    ("gemini-helium-medium", "Helium Med"),
    ("gemini-4-helium-low", "Helium Low"),
    ("gemini-helium-low", "Helium Low"),
    ("gemini-4-helium", "Helium"),
    ("gemini-helium", "Helium"),
    ("gemini-4-neon-xhigh", "Neon XHigh"),
    ("gemini-neon-xhigh", "Neon XHigh"),
    ("gemini-4-neon-high", "Neon High"),
    ("gemini-neon-high", "Neon High"),
    ("gemini-4-neon-medium", "Neon Med"),
    ("gemini-neon-medium", "Neon Med"),
    ("gemini-4-neon-low", "Neon Low"),
    ("gemini-neon-low", "Neon Low"),
    ("gemini-4-neon", "Neon"),
    ("gemini-neon", "Neon"),
    ("gemini-4-carbon-high", "Carbon High"),
    ("gemini-carbon-high", "Carbon High"),
    ("gemini-4-carbon-medium", "Carbon Med"),
    ("gemini-carbon-medium", "Carbon Med"),
    ("gemini-4-carbon-low", "Carbon Low"),
    ("gemini-carbon-low", "Carbon Low"),
    ("gemini-4-carbon", "Carbon"),
    ("gemini-carbon", "Carbon"),
    ("gemini-4-hydrogen-tiered-xhigh", "Hydrogen XH"),
    ("gemini-hydrogen-tiered-xhigh", "Hydrogen XH"),
    ("gemini-4-hydrogen-xhigh", "Hydrogen XH"),
    ("gemini-hydrogen-xhigh", "Hydrogen XH"),
    ("gemini-4-hydrogen-tiered-high", "Hydrogen H"),
    ("gemini-hydrogen-tiered-high", "Hydrogen H"),
    ("gemini-4-hydrogen-high", "Hydrogen H"),
    ("gemini-hydrogen-high", "Hydrogen H"),
    ("gemini-4-hydrogen-tiered-medium", "Hydrogen M"),
    ("gemini-hydrogen-tiered-medium", "Hydrogen M"),
    ("gemini-4-hydrogen-medium", "Hydrogen M"),
    ("gemini-hydrogen-medium", "Hydrogen M"),
    ("gemini-4-hydrogen-tiered-low", "Hydrogen L"),
    ("gemini-hydrogen-tiered-low", "Hydrogen L"),
    ("gemini-4-hydrogen-low", "Hydrogen L"),
    ("gemini-hydrogen-low", "Hydrogen L"),
    ("gemini-4-hydrogen", "Hydrogen"),
    ("gemini-hydrogen", "Hydrogen"),
    ("gemini-4-argon-high", "Argon High"),
    ("gemini-argon-high", "Argon High"),
    ("gemini-4-argon-medium", "Argon Med"),
    ("gemini-argon-medium", "Argon Med"),
    ("gemini-4-argon-low", "Argon Low"),
    ("gemini-argon-low", "Argon Low"),
    ("gemini-4-argon", "Argon"),
    ("gemini-argon", "Argon"),
    ("gemini-3-8-flash-high", "3.8 Flash H"),
    ("gemini-3-8-flash-medium", "3.8 Flash M"),
    ("gemini-3-8-flash-low", "3.8 Flash L"),
    ("gemini-3-8-flash", "3.8 Flash"),
    ("gemini-pro-orchestrator-helium", "Orch Helium"),
    ("orchestrator-helium", "Orch Helium"),
    ("gemini-pro-orchestrator-neon", "Orch Neon"),
    ("orchestrator-neon", "Orch Neon"),
    ("gemini-pro-orchestrator-carbon", "Orch Carbon"),
    ("orchestrator-carbon", "Orch Carbon"),
    ("gemini-pro-orchestrator-argon", "Orch Argon"),
    ("orchestrator-argon", "Orch Argon"),
    ("gemini-pro-orchestrator", "Orchestrator"),
    ("claude-opus-5-5", "Opus 5.5"),
    ("claude-sonnet-5-5", "Sonnet 5.5"),
    ("claude-opus-4-6", "Opus 4.6"),
    ("claude-sonnet-4-6", "Sonnet 4.6"),
    ("claude-fable", "Fable"),
    ("gpt-oss-120b", "GPT-OSS 120B"),
)


CACHE_REASON_CN_MAP: Dict[str, str] = {
    "cached": "命中",
    "cached_diluted": "命中·新输入稀释",
    "compact_reset": "压缩重热",
    "revert_reset": "回溯重热",
    "first_turn": "首轮冷启",
    "account_switch": "换号待启",
    "idle_rewarm": "闲置重热",
    "model_switch": "切模冷启",
    "small_ctx": "<32K免缓",
    "first_cacheable": "入32K首建",
    "rule_change": "改规冷启",
    "abnormal_zero": "异常掉缓存",
    "partial_miss": "部分失效",
}


COLD_SHORT_BADGE_MAP: Dict[str, str] = {
    "small_ctx": "<32K",
    "first_cacheable": "首建缓",
    "account_switch": "切号冷",
    "model_switch": "切模冷",
    "compact_reset": "压缩冷",
    "revert_reset": "回溯冷",
    "first_turn": "首轮冷",
    "idle_rewarm": "闲置冷",
    "rule_change": "规则冷",
    "partial_miss": "部分失",
}


_NORM_MODEL_RE = re.compile(r"[^a-z0-9]+")


FRESHNESS_RESCUE_WINDOW_SEC: int = 90  # 临界抢救窗: 0s 到 -90s


APP_ROOT = Path(__file__).resolve().parent.parent.parent


_DIAG_LOG_MAX_BYTES = 64 * 1024


_FIVE_HOUR_MAX_RESET_WINDOW_SEC: float = 6.0 * 3600.0  # 5h window + 1h clock-skew guard


HISTORY_RANGE_SPECS: Dict[str, Tuple[str, str]] = {
    "30m": ("实时30m", "近 30 分钟"),
    "6h": ("近6h", "近 6 小时"),
    "today": ("今日", "今日"),
    "7d": ("近7天", "近 7 天"),
}


_PBTXT_TITLE_RE = re.compile(rb'(?:^|[\s{])title\s*:\s*"((?:\\.|[^"\\])*)"')


# Fast O(1) lowercase substring pre-filter covering every necessary literal of TOS_403_RE,
# STREAM_TIMEOUT_RE, HTTP_503_RE, RETRY_RE, proxy-EOF capture, and non-inference error guards.
_LOG_FAST_KEYWORDS: Tuple[str, ...] = (
    "503",
    "429",
    "403",
    "timed out",
    "timeout",
    "attempt ",
    "eof",
    "broken pipe",
    "forcibly closed",
    "connection reset",
    "unavailable",
    "no capacity",
    "exhausted your capacity",
    "quota will reset",
    "resource_exhausted",
    "resourceexhausted",
    "permission_denied",
    "tos_violation",
    "suspended",
    "disabled",
    "banned",
    "bad gateway",
    "gateway timeout",
    "dial tcp",
    "proxyconnect",
    "no such host",
    "wsarecv",
    "wsasend",
    "502",
    "504",
    "error",
    "failed",
)
