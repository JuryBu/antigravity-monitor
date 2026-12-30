//! Antigravity Monitor native CLI binary (Console subsystem, UTF-8 stdout, exact CLI 1.0 contract).
//! Default with no arguments is strictly equivalent to `--cli --readonly`.

use monitor_core::config::ConfigStore;
use monitor_core::engine::AntigravityMonitorEngine;
use monitor_core::formatting::{format_bytes_human, mask_email};
use monitor_core::paths::resolve_app_root;
use monitor_core::serializers::{format_json_snapshot, format_text_summary};
use monitor_core::step_classifier::compute_cli_exit_code;
use monitor_core::updater::UpdateManager;
use monitor_core::version::read_local_version_info;
use serde_json::json;
use std::env;
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::ExitCode;

#[cfg(windows)]
fn set_console_utf8() {
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleOutputCP(65001);
        windows_sys::Win32::System::Console::SetConsoleCP(65001);
    }
}

#[derive(Default)]
struct CliArgs {
    version: bool,
    check_update: bool,
    cli: bool,
    json: bool,
    readonly: bool,
    conversation_id: String,
    account: String,
    history_range: String,
    clean_subagents: bool,
    dry_run: bool,
    min_age: i32,
    help: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut out = CliArgs {
        history_range: "30m".to_string(),
        ..Default::default()
    };
    let raw: Vec<String> = env::args().skip(1).collect();
    let is_option_tok = |tok: &str| -> bool {
        matches!(
            tok,
            "-h" | "--help"
                | "--version"
                | "--check-update"
                | "--cli"
                | "--json"
                | "--readonly"
                | "--clean-subagents"
                | "--dry-run"
                | "--conversation-id"
                | "--account"
                | "--range"
                | "--min-age"
        ) || tok.starts_with("--")
    };
    let mut i = 0usize;
    let mut has_explicit_mode = false;
    while i < raw.len() {
        let arg = raw[i].as_str();
        match arg {
            "-h" | "--help" => {
                out.help = true;
                has_explicit_mode = true;
            }
            "--version" => {
                out.version = true;
                has_explicit_mode = true;
            }
            "--check-update" => {
                out.check_update = true;
                has_explicit_mode = true;
            }
            "--cli" => {
                out.cli = true;
                has_explicit_mode = true;
            }
            "--json" => {
                out.json = true;
                has_explicit_mode = true;
            }
            "--readonly" => out.readonly = true,
            "--clean-subagents" => {
                out.clean_subagents = true;
                has_explicit_mode = true;
            }
            "--dry-run" => out.dry_run = true,
            "--conversation-id" => {
                i += 1;
                if i >= raw.len() || is_option_tok(raw[i].as_str()) {
                    return Err("参数 --conversation-id 缺少有效值".to_string());
                }
                out.conversation_id = raw[i].clone();
            }
            "--account" => {
                i += 1;
                if i >= raw.len() || is_option_tok(raw[i].as_str()) {
                    return Err("参数 --account 缺少有效值".to_string());
                }
                out.account = raw[i].clone();
            }
            "--range" => {
                i += 1;
                if i >= raw.len() || is_option_tok(raw[i].as_str()) {
                    return Err("参数 --range 缺少有效值".to_string());
                }
                let v = raw[i].trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "30m" | "6h" | "today" | "7d") {
                    return Err(format!("无效的 --range 值: {}（可选 30m|6h|today|7d）", raw[i]));
                }
                out.history_range = v;
            }
            "--min-age" => {
                i += 1;
                if i >= raw.len() || is_option_tok(raw[i].as_str()) {
                    return Err("参数 --min-age 缺少有效值".to_string());
                }
                out.min_age = raw[i]
                    .trim()
                    .parse::<i32>()
                    .map_err(|_| format!("无效的 --min-age 整数: {}", raw[i]))?;
            }
            other if other.starts_with("--conversation-id=") => {
                let v = &other["--conversation-id=".len()..];
                if v.trim().is_empty() {
                    return Err("参数 --conversation-id 缺少有效值".to_string());
                }
                out.conversation_id = v.to_string();
            }
            other if other.starts_with("--account=") => {
                let v = &other["--account=".len()..];
                if v.trim().is_empty() {
                    return Err("参数 --account 缺少有效值".to_string());
                }
                out.account = v.to_string();
            }
            other if other.starts_with("--range=") => {
                let v = other["--range=".len()..].trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "30m" | "6h" | "today" | "7d") {
                    return Err(format!("无效的 --range 值: {v}"));
                }
                out.history_range = v;
            }
            other if other.starts_with("--min-age=") => {
                let v = &other["--min-age=".len()..];
                out.min_age = v
                    .trim()
                    .parse::<i32>()
                    .map_err(|_| format!("无效的 --min-age 整数: {v}"))?;
            }
            unknown => {
                return Err(format!("未知参数: {unknown}"));
            }
        }
        i += 1;
    }
    if out.clean_subagents && out.readonly && !out.dry_run {
        return Err("参数冲突: --clean-subagents 与 --readonly 不能同时用于实际清理（请加 --dry-run 仅预览）".to_string());
    }
    if !has_explicit_mode {
        out.cli = true;
        out.readonly = true;
    }
    Ok(out)
}

fn write_stdout_line(s: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(s.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn write_json_error(err: &str) {
    let payload = json!({
        "schema_version": "1.0",
        "ok": false,
        "pressure": "offline_unknown",
        "exit_code": 2,
        "error": mask_email(err),
    });
    write_stdout_line(&mask_email(
        &serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
    ));
}

fn sanitize_path_for_output(p: &str) -> String {
    monitor_core::formatting::sanitize_local_paths(p)
}

fn run_inner(want_json_early: bool) -> i32 {
    #[cfg(windows)]
    set_console_utf8();

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if want_json_early {
                write_json_error(&e);
            } else {
                eprintln!("参数错误: {}", mask_email(&e));
            }
            return 2;
        }
    };

    if args.help {
        write_stdout_line(
            "Antigravity Monitor CLI (Native Rust)\n\
             用法: antigravity-monitor-cli [选项]\n\
             选项:\n\
               --json                   输出结构化脱敏 JSON 体检快照（默认零写盘）\n\
               --cli                    输出脱敏纯文本体检摘要（无参默认 --cli --readonly）\n\
               --readonly               严格零写盘模式\n\
               --conversation-id <id>   定向附带指定对话（完整 UUID 或前缀）详情\n\
               --account <label>        指定脱敏账号或 __all__\n\
               --range <30m|6h|today|7d> 观测时间范围（默认 30m）\n\
               --clean-subagents        安全清理超保护期已结束子代理\n\
               --dry-run                配合 --clean-subagents 仅预览不删改\n\
               --min-age <分钟>         保护期下限（硬下限 30）\n\
               --version                输出版本号\n\
               --check-update           检查远端版本",
        );
        return 0;
    }

    let app_root = resolve_app_root();

    if args.version {
        let info = read_local_version_info(&app_root);
        if args.json {
            write_stdout_line(&serde_json::to_string_pretty(&info).unwrap_or_else(|_| "{}".to_string()));
        } else {
            write_stdout_line(&format!(
                "Antigravity Monitor v{} ({}@{})",
                info.version, info.repo, info.branch
            ));
        }
        return 0;
    }

    if args.check_update {
        let updater = UpdateManager::new(app_root.clone());
        let res = updater.check_for_update(true);
        if args.json {
            let payload = json!({
                "ok": res.error.is_empty(),
                "local_version": res.local_version,
                "remote_version": res.remote_version,
                "has_update": res.has_update,
                "summary": res.summary,
                "released_at": res.released_at,
                "install_mode": res.install_mode,
                "error": sanitize_path_for_output(&res.error),
            });
            write_stdout_line(&mask_email(&serde_json::to_string_pretty(&payload).unwrap()));
        } else if !res.error.is_empty() {
            eprintln!("{}", sanitize_path_for_output(&res.error));
        } else if res.has_update {
            write_stdout_line(&mask_email(&format!(
                "发现新版本 v{}（当前 v{}，安装模式={}）：{}",
                res.remote_version, res.local_version, res.install_mode, res.summary
            )));
        } else {
            write_stdout_line(&mask_email(&format!(
                "当前已是最新版本 v{}（安装模式={}）",
                res.local_version, res.install_mode
            )));
        }
        return if res.error.is_empty() { 0 } else { 2 };
    }

    let is_oneshot = args.cli || args.json || args.clean_subagents;
    let read_only = args.readonly || (is_oneshot && !args.clean_subagents) || args.dry_run;
    let config_store = ConfigStore::new(app_root.join("config.json"));
    let cfg = config_store.load();
    let mut engine = AntigravityMonitorEngine::new(app_root, cfg.clone(), read_only);

    if args.clean_subagents {
        if args.readonly && !args.dry_run {
            if args.json {
                let payload = json!({
                    "ok": false,
                    "dry_run": false,
                    "exit_code": 2,
                    "error": "readonly_conflicts_with_clean_subagents"
                });
                write_stdout_line(&serde_json::to_string_pretty(&payload).unwrap());
            } else {
                eprintln!("错误: --readonly 与实际清理互斥，如需预览请加 --dry-run");
            }
            return 2;
        }
        let protect_min = if args.min_age > 0 {
            args.min_age
        } else {
            cfg.slot_protect_age_min
        };
        let res = engine.clean_old_subagents(
            protect_min,
            &cfg.slot_clean_mode,
            &cfg.slot_archive_dir,
            "cli",
            args.dry_run,
        );
        if args.json {
            let payload = json!({
                "ok": res.error.is_empty(),
                "dry_run": res.dry_run,
                "mode": res.mode,
                "protect_age_min": res.protect_age_min,
                "candidate_count": res.candidate_count,
                "removed_count": res.removed_count,
                "freed_bytes": res.freed_bytes,
                "skipped_locked_count": res.skipped_locked_count,
                "skipped_changed_count": res.skipped_changed_count,
                "skipped_recycle_unavailable_count": res.skipped_recycle_unavailable_count,
                "remaining_db_count": res.remaining_db_count,
                "archive_path": sanitize_path_for_output(&res.archive_path),
                "error": sanitize_path_for_output(&res.error),
            });
            write_stdout_line(&mask_email(&serde_json::to_string_pretty(&payload).unwrap()));
        } else if !res.error.is_empty() {
            eprintln!("子代理清理中止: {}", sanitize_path_for_output(&res.error));
        } else if res.dry_run {
            write_stdout_line(&mask_email(&format!(
                "[预览模式] 保护期 {}m · 可安全清理 {} 条老旧子代理（约 {}），当前本地会话 {} 条",
                res.protect_age_min,
                res.candidate_count,
                format_bytes_human(res.freed_bytes),
                res.remaining_db_count
            )));
        } else {
            write_stdout_line(&mask_email(&format!(
                "清理完成（模式={}，保护期={}m）：移出 {}/{} 条，释放 {}，跳过占用 {} / 变动 {}，当前剩余 {} 条会话",
                res.mode,
                res.protect_age_min,
                res.removed_count,
                res.candidate_count,
                format_bytes_human(res.freed_bytes),
                res.skipped_locked_count,
                res.skipped_changed_count,
                res.remaining_db_count
            )));
        }
        return if res.error.is_empty() { 0 } else { 2 };
    }

    let snap = engine.poll(
        None,
        true,
        &args.conversation_id,
        &args.account,
        &args.history_range,
    );
    if args.json {
        write_stdout_line(&format_json_snapshot(&snap));
    } else {
        write_stdout_line(&format_text_summary(&snap));
    }
    compute_cli_exit_code(&snap)
}

fn run() -> i32 {
    let want_json_early = env::args().skip(1).any(|a| a == "--json");
    match catch_unwind(AssertUnwindSafe(|| run_inner(want_json_early))) {
        Ok(code) => code,
        Err(_) => {
            if want_json_early {
                write_json_error("internal_cli_panic");
            } else {
                eprintln!("监控器 CLI 内部异常中止");
            }
            2
        }
    }
}

fn main() -> ExitCode {
    let code = run();
    ExitCode::from((code.clamp(0, 255)) as u8)
}
