//! Shared constants, lazy ASCII-mode regexes (`(?-u)` for minimal RAM), and model maps.

use regex::Regex;
use std::sync::OnceLock;

pub const T1_CONSEC_MISS_THRESHOLD: usize = 3;
pub const FRESHNESS_RESCUE_WINDOW_SEC: i64 = 90;
pub const DIAG_LOG_MAX_BYTES: usize = 64 * 1024;
pub const FIVE_HOUR_MAX_RESET_WINDOW_SEC: f64 = 6.0 * 3600.0;
pub const MIN_PROTECT_AGE_MIN: i32 = 30;
pub const DEFAULT_SLOT_CAP: i32 = 0;
pub const LEGACY_SLOT_CAP: i32 = 500;

/// Independent `helium` model family prior constants (1:1 with `core/monitor/constants.py`).
pub const HELIUM_MAX_PLAUSIBLE_TPS: f64 = 550.0;
pub const HELIUM_DEFAULT_SLOW_TPS: f64 = 50.0;
pub const HELIUM_DEFAULT_SLOW_TTFT_SEC: f64 = 40.0;
pub const HELIUM_DEFAULT_FULL_SPEED_TPS: f64 = 100.0;
pub const HELIUM_DEFAULT_FRESHNESS_WINDOW_SEC: i64 = 150;

/// Exact cross-version Win32 kernel object names (compatible across Python and Rust runtimes).
pub const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\AntigravityMonitorSingleInstanceMutex_v1";
pub const SINGLE_INSTANCE_WAKE_EVENT_NAME: &str = "Local\\AntigravityMonitorWakeupEvent_v1";
pub const SLOT_CLEANUP_MUTEX_NAME: &str = "Local\\AntigravityMonitorSlotCleanupMutex_v1";

pub const HISTORY_RANGE_SPECS: &[(&str, &str, &str)] = &[
    ("30m", "实时30m", "近 30 分钟"),
    ("6h", "近6h", "近 6 小时"),
    ("today", "今日", "今日"),
    ("7d", "近7天", "近 7 天"),
];

pub fn history_range_labels(range: &str) -> (&'static str, &'static str) {
    for &(k, short, long) in HISTORY_RANGE_SPECS {
        if k == range {
            return (short, long);
        }
    }
    ("实时30m", "近 30 分钟")
}

pub const LOG_FAST_KEYWORDS: &[&str] = &[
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
];

pub const PROXY_IGNORED_SOURCES: &[&str] = &[
    "runner.go",
    "llm_monitor.go",
    "extract_searchable_content.go",
];

pub const CONTENT_ECHO_IGNORED_SOURCES: &[&str] = &[
    "extract_searchable_content.go",
    "llm_monitor.go",
    "runner.go",
    "conversationsearch",
];

pub const EXTERNAL_TOOL_IGNORED_SOURCES: &[&str] = &["mcp_manager.go"];

pub const NON_INFERENCE_IGNORED_SOURCES: &[&str] = &[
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
];

/// Canonical alias for Wave A+ diagnostics/tailer modules.
pub const NON_INFERENCE_SOURCES: &[&str] = NON_INFERENCE_IGNORED_SOURCES;

/// Verified LLM inference call-stack sources. Note: `machine_generate.go` / `run.go` / `retry.go`
/// still NEVER bypass `NON_INFERENCE_RPC_MARKERS` (e.g. `loadCodeAssist: EOF`).
pub const VERIFIED_INFERENCE_SOURCES: &[&str] = &[
    "run.go",
    "retry.go",
    "machine_generate.go",
    "http_helpers.go",
    "chat_client.go",
    "stream_client.go",
    "model_client.go",
    "agent_executor.go",
    "executor.go",
];

/// Transport/network disconnect markers that must never promote a retry or timeout into server T2.
pub const NETWORK_DISCONNECT_MARKERS: &[&str] = &[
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
];

pub const NON_INFERENCE_RPC_MARKERS: &[&str] = &[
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
];

pub const NON_INFERENCE_403_POLL_MARKERS: &[&str] = &[
    "cloud projects poll",
    "cloud summaries poll",
    "insufficient authentication scopes",
];

pub const MODEL_ENUM_FALLBACK_MAP: &[(&str, &str)] = &[
    ("MODEL_PLACEHOLDER_M559", "Gemini Helium (XHigh)"),
    ("MODEL_PLACEHOLDER_M556", "Gemini Helium (High)"),
    ("MODEL_PLACEHOLDER_M557", "Gemini Helium (Medium)"),
    ("MODEL_PLACEHOLDER_M558", "Gemini Helium (Low)"),
    ("MODEL_PLACEHOLDER_M535", "Gemini 4 Neon (XHigh)"),
    ("MODEL_PLACEHOLDER_M532", "Gemini 4 Neon (High)"),
    ("MODEL_PLACEHOLDER_M533", "Gemini 4 Neon (Medium)"),
    ("MODEL_PLACEHOLDER_M534", "Gemini 4 Neon (Low)"),
    ("MODEL_PLACEHOLDER_M427", "Gemini 4 Carbon (High)"),
    ("MODEL_PLACEHOLDER_M437", "Gemini 4 Carbon (Medium)"),
    ("MODEL_PLACEHOLDER_M438", "Gemini 4 Carbon (Low)"),
    ("MODEL_PLACEHOLDER_M417", "Gemini 4 Argon (High)"),
    ("MODEL_PLACEHOLDER_M418", "Gemini 4 Argon (Medium)"),
    ("MODEL_PLACEHOLDER_M419", "Gemini 4 Argon (Low)"),
    ("MODEL_PLACEHOLDER_M528", "Gemini 4 Hydrogen (XHigh)"),
    ("MODEL_PLACEHOLDER_M525", "Gemini 4 Hydrogen (High)"),
    ("MODEL_PLACEHOLDER_M530", "Gemini 4 Hydrogen (High)"),
    ("MODEL_PLACEHOLDER_M526", "Gemini 4 Hydrogen (Medium)"),
    ("MODEL_PLACEHOLDER_M527", "Gemini 4 Hydrogen (Low)"),
    ("MODEL_PLACEHOLDER_M537", "Orchestrator (Neon)"),
    ("MODEL_PLACEHOLDER_M667", "Orchestrator (Carbon)"),
    ("MODEL_PLACEHOLDER_M681", "Orchestrator (Argon)"),
    ("MODEL_PLACEHOLDER_M318", "Gemini 3.8 Flash (High)"),
    ("MODEL_PLACEHOLDER_M319", "Gemini 3.8 Flash (Medium)"),
    ("MODEL_PLACEHOLDER_M320", "Gemini 3.8 Flash (Low)"),
    ("MODEL_PLACEHOLDER_M26", "Claude Opus 4.6 (Thinking)"),
    ("MODEL_PLACEHOLDER_M35", "Claude Sonnet 4.6 (Thinking)"),
    ("MODEL_PLACEHOLDER_M400", "Claude Opus 5.5 (Low)"),
    ("MODEL_PLACEHOLDER_M401", "Claude Opus 5.5 (Medium)"),
    ("MODEL_PLACEHOLDER_M402", "Claude Opus 5.5 (High)"),
    ("MODEL_PLACEHOLDER_M403", "Claude Sonnet 5.5 (Low)"),
    ("MODEL_PLACEHOLDER_M404", "Claude Sonnet 5.5 (Medium)"),
    ("MODEL_PLACEHOLDER_M405", "Claude Sonnet 5.5 (High)"),
    ("MODEL_OPENAI_GPT_OSS_120B_MEDIUM", "GPT-OSS 120B (Medium)"),
];

pub const MODEL_SHORT_MAP: &[(&str, &str)] = &[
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
];

pub fn cache_reason_cn(reason: &str) -> &str {
    match reason {
        "cached" => "命中",
        "cached_diluted" => "命中·新输入稀释",
        "compact_reset" => "压缩重热",
        "revert_reset" => "回溯重热",
        "first_turn" => "首轮冷启",
        "account_switch" => "换号待启",
        "idle_rewarm" => "闲置重热",
        "model_switch" => "切模冷启",
        "small_ctx" => "<32K免缓",
        "first_cacheable" => "入32K首建",
        "rule_change" => "改规冷启",
        "abnormal_zero" => "异常掉缓存",
        "partial_miss" => "部分失效",
        other => other,
    }
}

pub fn cold_short_badge(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "small_ctx" => "<32K",
        "first_cacheable" => "首建缓",
        "account_switch" => "切号冷",
        "model_switch" => "切模冷",
        "compact_reset" => "压缩冷",
        "revert_reset" => "回溯冷",
        "first_turn" => "首轮冷",
        "idle_rewarm" => "闲置冷",
        "rule_change" => "规则冷",
        "partial_miss" => "部分失",
        _ => return None,
    })
}

pub fn deg_kind_rank(kind: &str) -> u8 {
    match kind {
        "t1_single" => 1,
        "t1_multi" => 2,
        "t2" => 3,
        "t3" => 4,
        _ => 0,
    }
}

// Lazy `(?-u)` ASCII regexes: zero Unicode DFA table bloat, compiled only when used.
pub fn email_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?-u)\b([A-Za-z0-9._%+-]+)@([A-Za-z0-9.-]+\.[A-Za-z]{2,})\b").unwrap())
}

pub fn glog_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:ERROR:[ \t]+logging before google\.Init:[ \t]+)?([IWEF])([0-9]{2})([0-9]{2})[ \t]+([0-9]{2}:[0-9]{2}:[0-9]{2})(?:\.([0-9]+))?[ \t]+([0-9]+)[ \t]+([^\]]+)\][ \t]*(.*)$").unwrap()
    })
}

pub fn full_ts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^.{0,12}?([0-9]{4})[-/]([0-9]{2})[-/]([0-9]{2})[T ]([0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?(?:Z|[+-][0-9]{2}:?[0-9]{2})?)[ \t]*(.*)$").unwrap()
    })
}

pub fn retry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[\s\[/\\])(?:run|retry|machine_generate)\.go:[0-9]+\].*attempt[ \t]+[0-9]+[ \t]+failed").unwrap())
}

pub fn attempt_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i-u)\battempt\s+(\d+)\b").unwrap())
}

pub fn proxy_eof_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i-u)(?:\bunexpected\s+eof\b|:\s*eof\b|\bforcibly closed\b|\bconnection reset\b|\bbroken pipe\b|\btls handshake timeout\b)").unwrap()
    })
}

pub fn http_503_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i-u)(?:no capacity|resource_exhausted|\b(?:http(?:\s+status)?|status(?:\s+code)?|error\s+code|code)\s*[:=]?\s*503\b|\b503\s+(?:service\s+)?unavailable\b)").unwrap()
    })
}

pub fn explicit_http_503_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i-u)(?:\b(?:http(?:\s+status)?|status(?:\s+code)?|error\s+code|code)\s*[:=]?\s*503\b|"code"\s*:\s*503\b|\b503\s+(?:service\s+)?unavailable\b)"#).unwrap()
    })
}

pub fn quota_429_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i-u)(?:\b(?:http(?:\s+status)?|status(?:\s+code)?|error\s+code|code)\s*[:=]?\s*429\b|"code"\s*:\s*429\b|\b429\s+too\s+many\s+requests\b|exhausted\s+your\s+capacity\s+on\s+this\s+model|your\s+quota\s+will\s+reset\s+after)"#).unwrap()
    })
}

pub fn stream_timeout_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i-u)(?:stream idle timeout(?:\s*\((\d+(?:\.\d+)?(?:ms|h|m|s)(?:[0-9.]*(?:ms|h|m|s))*)\))?|timed out after\s+(\d+(?:\.\d+)?(?:ms|h|m|s)(?:[0-9.]*(?:ms|h|m|s))*))").unwrap()
    })
}

pub fn duration_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i-u)(\d+(?:\.\d+)?)(ms|h|m|s)").unwrap())
}

pub fn tos_403_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:tos_violation|account[ \t_]+(?:suspended|disabled|banned)|permission_denied[^a-z0-9]{0,48}(?:code[ \t]*[:=]?[ \t]*)?403\b|(?:status|http|code)[^0-9]{0,16}403\b.{0,48}permission_denied|(?:streamgeneratecontent|generatecontent)\b.{0,80}(?:permission_denied|(?:http(?:[ \t]+status)?|status(?:[ \t]+code)?|error[ \t]+code|code)[ \t]*[:=]?[ \t]*403\b|\b403[ \t]+forbidden\b))").unwrap()
    })
}

pub fn hard_403_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i-u)(?:tos_violation|account[\s_]+(?:suspended|disabled|banned)|streamgeneratecontent|generatecontent)").unwrap()
    })
}

pub fn verify_challenge_403_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i-u)(?:verify[ \t]+your[ \t]+account|verification[ \t]+required|validation[_\t ]+required|validate[ \t]+your[ \t]+account)").unwrap()
    })
}

pub fn oauth_token_503_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)oauth2\.googleapis\.com/token["']?[ \t]*:[ \t]*[^\r\n]{0,120}(?:503|service[ \t]+unavailable)"#).unwrap()
    })
}

pub fn account_ban_403_matches(body: &str) -> bool {
    let low = body.to_ascii_lowercase();
    if low.contains("tos_violation") {
        return true;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i-u)account[\s_]+(?:suspended|disabled|banned)").unwrap());
    for m in re.find_iter(body) {
        let rest = body[m.end()..].trim_start();
        if let Some(after_sep) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('=')) {
            let val = after_sep.trim_start();
            if val.len() >= 5 && val[..5].eq_ignore_ascii_case("false") {
                let next_is_word = val
                    .as_bytes()
                    .get(5)
                    .map(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .unwrap_or(false);
                if !next_is_word {
                    continue;
                }
            }
        }
        return true;
    }
    false
}
