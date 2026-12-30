//! Atomic configuration store, 47-field schema sanitizer, and sanitized appearance presets.
//! 1:1 compatible with `core/config_store.py`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

pub const APPEARANCE_PRESET_SCHEMA: &str = "antigravity-monitor-appearance-v1";

pub const VALID_THEMES: &[&str] = &[
    "midnight_blue",
    "obsidian_dark",
    "sakura_dusk",
    "emerald_mist",
    "amber_espresso",
    "cyber_slate",
    "nordic_frost",
    "peach_blossom",
];

pub const VALID_WALLPAPER_SOURCES: &[&str] = &["none", "preset", "file"];
pub const VALID_WALLPAPER_PRESETS: &[&str] = &[
    "summer_sky",
    "starlight_aurora",
    "sakura_wash",
    "atelier_grid",
];
pub const VALID_WALLPAPER_MODES: &[&str] = &["banner", "showcase", "backdrop"];
pub const VALID_WALLPAPER_ANCHORS: &[&str] = &["top", "center", "bottom"];
pub const VALID_BORDER_STYLES: &[&str] = &["soft", "accent", "minimal"];
pub const VALID_UI_DENSITIES: &[&str] = &["compact", "normal", "relaxed"];
pub const VALID_CONV_FILTERS: &[&str] = &["main", "subagent", "all"];
pub const VALID_CLEAN_MODES: &[&str] = &["recycle", "archive", "delete"];
pub const VALID_UPDATE_MODES: &[&str] = &["download", "auto_restart", "notify"];

pub const APPEARANCE_PRESET_KEYS: &[&str] = &[
    "theme",
    "accent_color",
    "wallpaper_source",
    "wallpaper_preset",
    "wallpaper_mode",
    "wallpaper_blur",
    "wallpaper_dim",
    "wallpaper_anchor",
    "wallpaper_tint_cards",
    "border_style",
    "ui_density",
    "custom_subtitle",
    "bar_show_tps",
    "bar_show_freshness",
    "bar_show_account",
    "bar_show_steps",
    "window_alpha",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonitorConfig {
    pub theme: String,
    pub accent_color: String,
    pub wallpaper_source: String,
    pub wallpaper_preset: String,
    pub wallpaper_path: String,
    pub wallpaper_mode: String,
    pub wallpaper_blur: i32,
    pub wallpaper_dim: i32,
    pub wallpaper_anchor: String,
    pub wallpaper_tint_cards: bool,
    pub border_style: String,
    pub ui_density: String,
    pub custom_subtitle: String,
    pub bar_show_tps: bool,
    pub bar_show_freshness: bool,
    pub bar_show_account: bool,
    pub bar_show_steps: bool,
    pub poll_interval_ms: i32,
    pub freshness_window_sec: i32,
    pub idle_rewarm_sec: i32,
    pub large_context_threshold: i32,
    pub daily_steps_warn: i32,
    pub daily_steps_alert: i32,
    pub log_sliding_window_min: i32,
    pub slow_tps_threshold: f64,
    pub slow_ttft_threshold_sec: f64,
    pub topmost: bool,
    pub notifications_enabled: bool,
    pub start_minimized: bool,
    pub window_alpha: f64,
    pub window_x: Option<i32>,
    pub window_y: Option<i32>,
    pub conv_filter: String,
    pub conv_list_rows: i32,
    pub slot_cap: i32,
    pub slot_warn_threshold: i32,
    pub slot_alert_threshold: i32,
    pub slot_auto_clean_enabled: bool,
    pub slot_protect_age_min: i32,
    pub slot_auto_trigger_threshold: i32,
    pub slot_clean_mode: String,
    pub slot_archive_dir: String,
    pub update_check_enabled: bool,
    pub update_mode: String,
    pub auto_update_restart: bool,
    pub update_check_interval_min: i32,
    pub update_ignored_version: String,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            theme: "midnight_blue".to_string(),
            accent_color: String::new(),
            wallpaper_source: "none".to_string(),
            wallpaper_preset: "summer_sky".to_string(),
            wallpaper_path: String::new(),
            wallpaper_mode: "banner".to_string(),
            wallpaper_blur: 4,
            wallpaper_dim: 52,
            wallpaper_anchor: "top".to_string(),
            wallpaper_tint_cards: true,
            border_style: "soft".to_string(),
            ui_density: "normal".to_string(),
            custom_subtitle: String::new(),
            bar_show_tps: true,
            bar_show_freshness: true,
            bar_show_account: true,
            bar_show_steps: true,
            poll_interval_ms: 2500,
            freshness_window_sec: 210,
            idle_rewarm_sec: 210,
            large_context_threshold: 100_000,
            daily_steps_warn: 960,
            daily_steps_alert: 1200,
            log_sliding_window_min: 30,
            slow_tps_threshold: 40.0,
            slow_ttft_threshold_sec: 45.0,
            topmost: true,
            notifications_enabled: true,
            start_minimized: false,
            window_alpha: 0.95,
            window_x: None,
            window_y: None,
            conv_filter: "main".to_string(),
            conv_list_rows: 5,
            slot_cap: 0,
            slot_warn_threshold: 380,
            slot_alert_threshold: 450,
            slot_auto_clean_enabled: false,
            slot_protect_age_min: 120,
            slot_auto_trigger_threshold: 420,
            slot_clean_mode: "recycle".to_string(),
            slot_archive_dir: String::new(),
            update_check_enabled: true,
            update_mode: "download".to_string(),
            auto_update_restart: false,
            update_check_interval_min: 30,
            update_ignored_version: String::new(),
        }
    }
}

pub fn normalize_hex_color(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let cand = if !s.starts_with('#') && s.len() == 6 {
        format!("#{s}")
    } else {
        s.to_string()
    };
    let b = cand.as_bytes();
    if b.len() == 7 && b[0] == b'#' && b[1..].iter().all(|c| c.is_ascii_hexdigit()) {
        cand.to_ascii_uppercase()
    } else {
        String::new()
    }
}

fn val_as_bool(v: Option<&Value>, default: bool) -> bool {
    let Some(v) = v else {
        return default;
    };
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(default),
        Value::String(s) => {
            let low = s.trim().to_ascii_lowercase();
            match low.as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" | "" => false,
                _ => default,
            }
        }
        _ => default,
    }
}

fn val_as_i32(v: Option<&Value>, default: i32) -> i32 {
    let Some(v) = v else {
        return default;
    };
    match v {
        Value::Bool(_) => default,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.clamp(i32::MIN as i64, i32::MAX as i64) as i32
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc().clamp(i32::MIN as f64, i32::MAX as f64) as i32
                } else {
                    default
                }
            } else {
                default
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if let Ok(i) = t.parse::<i32>() {
                i
            } else if let Ok(f) = t.parse::<f64>() {
                if f.is_finite() {
                    f.trunc().clamp(i32::MIN as f64, i32::MAX as f64) as i32
                } else {
                    default
                }
            } else {
                default
            }
        }
        _ => default,
    }
}

fn val_as_opt_i32(v: Option<&Value>) -> Option<i32> {
    let v = v?;
    if v.is_null() || v.is_boolean() {
        return None;
    }
    match v {
        Value::Number(n) => n
            .as_i64()
            .map(|i| i as i32)
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i32)),
        Value::String(s) => s.trim().parse::<i32>().ok(),
        _ => None,
    }
}

fn val_as_f64(v: Option<&Value>, default: f64) -> f64 {
    let Some(v) = v else {
        return default;
    };
    match v {
        Value::Bool(_) => default,
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(default),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(default),
        _ => default,
    }
}

fn val_as_str<'a>(v: Option<&'a Value>) -> Option<&'a str> {
    v.and_then(|x| x.as_str())
}

fn clamp_enum(raw: Option<&str>, valid: &[&str], default: &str) -> String {
    if let Some(s) = raw {
        let low = s.trim().to_ascii_lowercase();
        if valid.contains(&low.as_str()) {
            return low;
        }
    }
    default.to_string()
}

fn sanitize_subtitle(raw: &str) -> String {
    let collapsed = raw
        .replace(['\r', '\n'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    collapsed.chars().take(28).collect()
}

/// Sanitize an arbitrary JSON object into a strictly clamped `MonitorConfig`.
pub fn sanitize_config_value(raw: &Value) -> MonitorConfig {
    let def = MonitorConfig::default();
    let Some(obj) = raw.as_object() else {
        return def;
    };
    let mut cfg = def.clone();

    cfg.theme = clamp_enum(val_as_str(obj.get("theme")), VALID_THEMES, &def.theme);
    cfg.accent_color = val_as_str(obj.get("accent_color"))
        .map(normalize_hex_color)
        .unwrap_or_default();
    cfg.wallpaper_source = clamp_enum(
        val_as_str(obj.get("wallpaper_source")),
        VALID_WALLPAPER_SOURCES,
        &def.wallpaper_source,
    );
    cfg.wallpaper_preset = clamp_enum(
        val_as_str(obj.get("wallpaper_preset")),
        VALID_WALLPAPER_PRESETS,
        &def.wallpaper_preset,
    );
    cfg.wallpaper_path = val_as_str(obj.get("wallpaper_path"))
        .map(|s| s.trim().chars().take(512).collect())
        .unwrap_or_default();
    cfg.wallpaper_mode = clamp_enum(
        val_as_str(obj.get("wallpaper_mode")),
        VALID_WALLPAPER_MODES,
        &def.wallpaper_mode,
    );
    cfg.wallpaper_blur = val_as_i32(obj.get("wallpaper_blur"), def.wallpaper_blur).clamp(0, 16);
    cfg.wallpaper_dim = val_as_i32(obj.get("wallpaper_dim"), def.wallpaper_dim).clamp(15, 88);
    cfg.wallpaper_anchor = clamp_enum(
        val_as_str(obj.get("wallpaper_anchor")),
        VALID_WALLPAPER_ANCHORS,
        &def.wallpaper_anchor,
    );
    cfg.wallpaper_tint_cards =
        val_as_bool(obj.get("wallpaper_tint_cards"), def.wallpaper_tint_cards);
    cfg.border_style = clamp_enum(
        val_as_str(obj.get("border_style")),
        VALID_BORDER_STYLES,
        &def.border_style,
    );
    cfg.ui_density = clamp_enum(
        val_as_str(obj.get("ui_density")),
        VALID_UI_DENSITIES,
        &def.ui_density,
    );
    cfg.custom_subtitle = val_as_str(obj.get("custom_subtitle"))
        .map(sanitize_subtitle)
        .unwrap_or_default();

    cfg.bar_show_tps = val_as_bool(obj.get("bar_show_tps"), def.bar_show_tps);
    cfg.bar_show_freshness = val_as_bool(obj.get("bar_show_freshness"), def.bar_show_freshness);
    cfg.bar_show_account = val_as_bool(obj.get("bar_show_account"), def.bar_show_account);
    cfg.bar_show_steps = val_as_bool(obj.get("bar_show_steps"), def.bar_show_steps);

    cfg.poll_interval_ms =
        val_as_i32(obj.get("poll_interval_ms"), def.poll_interval_ms).clamp(1000, 30_000);
    cfg.freshness_window_sec =
        val_as_i32(obj.get("freshness_window_sec"), def.freshness_window_sec).clamp(60, 900);
    cfg.idle_rewarm_sec =
        val_as_i32(obj.get("idle_rewarm_sec"), def.idle_rewarm_sec).clamp(60, 900);
    cfg.large_context_threshold = val_as_i32(
        obj.get("large_context_threshold"),
        def.large_context_threshold,
    )
    .clamp(16_000, 1_000_000);

    cfg.daily_steps_warn =
        val_as_i32(obj.get("daily_steps_warn"), def.daily_steps_warn).clamp(50, 20_000);
    cfg.daily_steps_alert = val_as_i32(obj.get("daily_steps_alert"), def.daily_steps_alert)
        .clamp(cfg.daily_steps_warn + 1, 50_000);
    cfg.log_sliding_window_min =
        val_as_i32(obj.get("log_sliding_window_min"), def.log_sliding_window_min).clamp(5, 240);
    cfg.slow_tps_threshold =
        val_as_f64(obj.get("slow_tps_threshold"), def.slow_tps_threshold).clamp(5.0, 200.0);
    cfg.slow_ttft_threshold_sec = val_as_f64(
        obj.get("slow_ttft_threshold_sec"),
        def.slow_ttft_threshold_sec,
    )
    .clamp(10.0, 300.0);

    cfg.topmost = val_as_bool(obj.get("topmost"), def.topmost);
    cfg.notifications_enabled =
        val_as_bool(obj.get("notifications_enabled"), def.notifications_enabled);
    cfg.start_minimized = val_as_bool(obj.get("start_minimized"), def.start_minimized);
    cfg.window_alpha =
        (val_as_f64(obj.get("window_alpha"), def.window_alpha).clamp(0.72, 1.0) * 1000.0).round()
            / 1000.0;
    cfg.window_x = val_as_opt_i32(obj.get("window_x"));
    cfg.window_y = val_as_opt_i32(obj.get("window_y"));

    cfg.conv_filter = clamp_enum(
        val_as_str(obj.get("conv_filter")),
        VALID_CONV_FILTERS,
        &def.conv_filter,
    );
    cfg.conv_list_rows = val_as_i32(obj.get("conv_list_rows"), def.conv_list_rows).clamp(3, 12);

    let raw_cap = val_as_i32(obj.get("slot_cap"), def.slot_cap);
    cfg.slot_cap = if raw_cap <= 0 {
        0
    } else {
        raw_cap.clamp(100, 5000)
    };
    if cfg.slot_cap > 0 {
        cfg.slot_warn_threshold = val_as_i32(
            obj.get("slot_warn_threshold"),
            def.slot_warn_threshold,
        )
        .clamp(50, (cfg.slot_cap - 20).max(50));
        cfg.slot_alert_threshold = val_as_i32(
            obj.get("slot_alert_threshold"),
            def.slot_alert_threshold,
        )
        .clamp(cfg.slot_warn_threshold + 1, cfg.slot_cap);
        let trig_hi = (cfg.slot_cap - 10).max(50);
        let trig_lo = ((cfg.slot_cap as f64 * 0.5) as i32).max(50).min(trig_hi);
        cfg.slot_auto_trigger_threshold = val_as_i32(
            obj.get("slot_auto_trigger_threshold"),
            def.slot_auto_trigger_threshold,
        )
        .clamp(trig_lo, trig_hi);
    } else {
        cfg.slot_warn_threshold = val_as_i32(
            obj.get("slot_warn_threshold"),
            def.slot_warn_threshold,
        )
        .clamp(50, 4980);
        cfg.slot_alert_threshold = val_as_i32(
            obj.get("slot_alert_threshold"),
            def.slot_alert_threshold,
        )
        .clamp(cfg.slot_warn_threshold + 1, 5000);
        cfg.slot_auto_trigger_threshold = val_as_i32(
            obj.get("slot_auto_trigger_threshold"),
            def.slot_auto_trigger_threshold,
        )
        .clamp(50, 4990);
    }
    cfg.slot_auto_clean_enabled = val_as_bool(
        obj.get("slot_auto_clean_enabled"),
        def.slot_auto_clean_enabled,
    );
    cfg.slot_protect_age_min =
        val_as_i32(obj.get("slot_protect_age_min"), def.slot_protect_age_min).clamp(30, 10_080);
    cfg.slot_clean_mode = clamp_enum(
        val_as_str(obj.get("slot_clean_mode")),
        VALID_CLEAN_MODES,
        &def.slot_clean_mode,
    );
    cfg.slot_archive_dir = val_as_str(obj.get("slot_archive_dir"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    cfg.update_check_enabled =
        val_as_bool(obj.get("update_check_enabled"), def.update_check_enabled);
    let legacy_auto = val_as_bool(obj.get("auto_update_restart"), def.auto_update_restart);
    let raw_mode = val_as_str(obj.get("update_mode")).map(|s| s.trim().to_ascii_lowercase());
    cfg.update_mode = match raw_mode.as_deref() {
        Some(m) if VALID_UPDATE_MODES.contains(&m) => m.to_string(),
        _ => {
            if legacy_auto {
                "auto_restart".to_string()
            } else {
                def.update_mode.clone()
            }
        }
    };
    cfg.auto_update_restart = cfg.update_check_enabled && cfg.update_mode == "auto_restart";
    cfg.update_check_interval_min = val_as_i32(
        obj.get("update_check_interval_min"),
        def.update_check_interval_min,
    )
    .clamp(10, 1440);
    cfg.update_ignored_version = val_as_str(obj.get("update_ignored_version"))
        .map(|s| s.trim().chars().take(32).collect())
        .unwrap_or_default();

    cfg
}

/// Export privacy-safe appearance preset JSON (`wallpaper_path` excluded; `file` downgraded to `preset`).
pub fn export_appearance_preset(cfg: &MonitorConfig) -> Value {
    let full = serde_json::to_value(cfg).unwrap_or(Value::Null);
    let mut out = Map::new();
    out.insert(
        "preset_schema".to_string(),
        Value::String(APPEARANCE_PRESET_SCHEMA.to_string()),
    );
    if let Some(obj) = full.as_object() {
        for &k in APPEARANCE_PRESET_KEYS {
            if let Some(v) = obj.get(k) {
                if k == "wallpaper_source" && v.as_str() == Some("file") {
                    out.insert(k.to_string(), Value::String("preset".to_string()));
                } else if k == "custom_subtitle" {
                    let s = v.as_str().unwrap_or("");
                    out.insert(
                        k.to_string(),
                        Value::String(crate::formatting::mask_email(s)),
                    );
                } else {
                    out.insert(k.to_string(), v.clone());
                }
            }
        }
    }
    Value::Object(out)
}

/// Extract sanitized appearance preset patch from untrusted JSON (strips `wallpaper_path` & downgrades `file`).
pub fn import_appearance_preset(raw: &Value) -> Result<Map<String, Value>, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "预设文件不是有效的 JSON 对象".to_string())?;
    let mut candidate = Map::new();
    let mut matched = 0usize;
    for &k in APPEARANCE_PRESET_KEYS {
        if let Some(v) = obj.get(k) {
            matched += 1;
            if k == "wallpaper_source" && v.as_str() == Some("file") {
                candidate.insert(k.to_string(), Value::String("preset".to_string()));
            } else {
                candidate.insert(k.to_string(), v.clone());
            }
        }
    }
    if matched == 0 {
        return Err("预设中未包含有效的外观配置字段".to_string());
    }
    let clean_cfg = sanitize_config_value(&Value::Object(candidate.clone()));
    let clean_val = serde_json::to_value(&clean_cfg).unwrap_or(Value::Null);
    let mut patch = Map::new();
    if let Some(clean_obj) = clean_val.as_object() {
        for k in candidate.keys() {
            if let Some(v) = clean_obj.get(k) {
                patch.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(patch)
}

/// Atomic file replace with 4×15ms retry for transient Windows sharing/AV locks.
pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let pid = std::process::id();
    let tid = format!("{:?}", thread::current().id())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>();
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file.json");
    let tmp = path.with_file_name(format!("{fname}.tmp.{pid}.{tid}"));
    fs::write(&tmp, data)?;

    let mut last_err = None;
    for attempt in 0..4 {
        match replace_file_atomic(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let retryable = matches!(e.raw_os_error(), Some(5 | 32 | 33))
                    || e.kind() == std::io::ErrorKind::PermissionDenied;
                last_err = Some(e);
                if retryable && attempt < 3 {
                    thread::sleep(Duration::from_millis(15));
                    continue;
                }
                break;
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "replace failed")))
}

#[cfg(windows)]
fn replace_file_atomic(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn replace_file_atomic(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    fs::rename(tmp, dst)
}

pub struct ConfigStore {
    path: PathBuf,
    inner: Mutex<Option<MonitorConfig>>,
}

impl ConfigStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_disk(&self) -> Result<Option<Value>, ()> {
        if !self.path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&self.path).map_err(|_| ())?;
        let trimmed = text.trim_start_matches('\u{feff}');
        serde_json::from_str::<Value>(trimmed).map(Some).map_err(|_| ())
    }

    pub fn load(&self) -> MonitorConfig {
        let mut guard = self.inner.lock().unwrap();
        match self.read_disk() {
            Ok(Some(v)) => {
                let clean = sanitize_config_value(&v);
                *guard = Some(clean.clone());
                clean
            }
            Ok(None) => MonitorConfig::default(),
            Err(()) => guard.clone().unwrap_or_default(),
        }
    }

    pub fn save_patch(&self, patch: &Map<String, Value>) -> std::io::Result<MonitorConfig> {
        let mut guard = self.inner.lock().unwrap();
        let base_cfg = match self.read_disk() {
            Ok(Some(v)) => {
                let c = sanitize_config_value(&v);
                *guard = Some(c.clone());
                c
            }
            Ok(None) => guard.clone().unwrap_or_default(),
            Err(()) => match guard.clone() {
                Some(cached) => cached,
                None => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "refusing to overwrite unreadable existing config without cached baseline",
                    ));
                }
            },
        };
        let mut merged = serde_json::to_value(&base_cfg)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();

        for (k, v) in patch {
            merged.insert(k.clone(), v.clone());
        }
        // Keep update_mode & auto_update_restart synchronized on one-sided patches
        if patch.contains_key("update_mode") && !patch.contains_key("auto_update_restart") {
            let enabled = val_as_bool(merged.get("update_check_enabled"), true);
            let is_auto = val_as_str(merged.get("update_mode"))
                .map(|s| s.eq_ignore_ascii_case("auto_restart"))
                .unwrap_or(false);
            merged.insert("auto_update_restart".to_string(), Value::Bool(enabled && is_auto));
        } else if patch.contains_key("auto_update_restart") && !patch.contains_key("update_mode") {
            let auto_r = val_as_bool(merged.get("auto_update_restart"), false);
            if auto_r {
                merged.insert("update_mode".to_string(), Value::String("auto_restart".to_string()));
            } else if val_as_str(merged.get("update_mode")) == Some("auto_restart") {
                merged.insert("update_mode".to_string(), Value::String("download".to_string()));
            }
        }

        let clean = sanitize_config_value(&Value::Object(merged));
        let mut serialized = serde_json::to_string_pretty(&clean).unwrap_or_else(|_| "{}".to_string());
        serialized.push('\n');
        atomic_write_bytes(&self.path, serialized.as_bytes())?;
        *guard = Some(clean.clone());
        Ok(clean)
    }

    pub fn save(&self, cfg: &MonitorConfig) -> std::io::Result<MonitorConfig> {
        let mut guard = self.inner.lock().unwrap();
        let clean = sanitize_config_value(&serde_json::to_value(cfg).unwrap_or(Value::Null));
        let mut serialized = serde_json::to_string_pretty(&clean).unwrap_or_else(|_| "{}".to_string());
        serialized.push('\n');
        atomic_write_bytes(&self.path, serialized.as_bytes())?;
        *guard = Some(clean.clone());
        Ok(clean)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_and_preset_privacy_guards() {
        let raw = serde_json::json!({
            "theme": "invalid_theme",
            "accent_color": "60d5fa",
            "wallpaper_source": "file",
            "wallpaper_path": "C:/secret/avatar.png",
            "slot_protect_age_min": 5,
            "daily_steps_warn": 1000,
            "daily_steps_alert": 900,
            "window_alpha": 0.2
        });
        let cfg = sanitize_config_value(&raw);
        assert_eq!(cfg.theme, "midnight_blue");
        assert_eq!(cfg.accent_color, "#60D5FA");
        assert_eq!(cfg.slot_protect_age_min, 30);
        assert_eq!(cfg.daily_steps_alert, 1001);
        assert!((cfg.window_alpha - 0.72).abs() < 1e-6);

        let exported = export_appearance_preset(&cfg);
        assert_eq!(exported.get("preset_schema").unwrap(), APPEARANCE_PRESET_SCHEMA);
        assert_eq!(exported.get("wallpaper_source").unwrap(), "preset");
        assert!(exported.get("wallpaper_path").is_none());
    }
}
