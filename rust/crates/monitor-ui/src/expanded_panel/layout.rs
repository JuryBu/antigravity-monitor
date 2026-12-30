//! 5-card diagnostics dashboard layout & DIBSection painter (banner/showcase/backdrop wallpaper,
//! health header, throughput + freshness mid-cards, 9-column scrollable conversation table with
//! TTFT & cache 10-step micro-bars, 4-cell log monitor, alert banner & bottom action bar).

use super::{filtered_conversations, ExpandedPanelView, PanelHit, PanelHitZone};
use crate::app_state::SharedUiState;
use crate::canvas::{DpiScale, HitRect};
use crate::focus::resolve_focus;
use crate::themes::{compute_steps_color, Rgb, ThemePalette};
use chrono::{Local, TimeZone};
use monitor_core::constants::{cold_short_badge, HISTORY_RANGE_SPECS};
use monitor_core::formatting::{
    format_bytes_human, format_tokens, resolve_cache_visual_tier,
    truncate_display_width,
};
use monitor_core::models::{ConversationSummary, MonitorSnapshot};

fn level_color(snap: &MonitorSnapshot, t: &ThemePalette) -> Rgb {
    if matches!(snap.grade.as_str(), "IDLE" | "WAIT") || snap.level == "cyan" {
        t.cyan
    } else if snap.level == "green" {
        t.green
    } else if snap.level == "orange" {
        t.orange
    } else {
        t.red
    }
}

fn format_cache_culprit_banner(snap: &MonitorSnapshot) -> String {
    let culprit = snap.cache_culprit_summary.trim();
    if culprit.is_empty() {
        return String::new();
    }
    let waste_part = if snap.wasted_cold_tokens_total > 0 {
        format!(" · 多耗冷算 {}", format_tokens(snap.wasted_cold_tokens_total))
    } else {
        String::new()
    };
    if snap.max_consec_miss >= 3 {
        format!("连续 {} 步异常掉缓存：{culprit}{waste_part}", snap.max_consec_miss)
    } else if snap.max_consec_miss == 2 {
        format!("连续 2 步异常掉缓存(观察中)：{culprit}{waste_part}")
    } else if snap.max_abnormal_recent10 >= 4 {
        format!(
            "近 10 步频繁掉缓存 ({} 次)：{culprit}{waste_part}",
            snap.max_abnormal_recent10
        )
    } else if snap.is_historical_rating || snap.history_range != "30m" {
        let win_lbl = if snap.history_range_label.trim().is_empty() {
            "历史窗口"
        } else {
            snap.history_range_label.trim()
        };
        format!("{win_lbl}内曾掉缓存：{culprit}{waste_part}")
    } else {
        format!("单步异常掉缓存：{culprit}{waste_part}")
    }
}

pub fn render_expanded_panel(
    view: &mut ExpandedPanelView,
    dpi: DpiScale,
    state: &mut SharedUiState,
    min_width: i32,
) -> (i32, i32) {
    let cfg = state.active_config().clone();
    let t = state.theme.clone();
    let wp_active = cfg.wallpaper_source != "none";
    let wp_mode = cfg.wallpaper_mode.as_str();
    let density = cfg.ui_density.as_str();

    let (card_px, card_py, gap, mut outer_px) = match density {
        "compact" => (dpi.px(8), dpi.px(6), dpi.px(6), dpi.px(8)),
        "relaxed" => (dpi.px(12), dpi.px(10), dpi.px(10), dpi.px(12)),
        _ => (dpi.px(10), dpi.px(8), dpi.px(8), dpi.px(10)),
    };
    if wp_active && matches!(wp_mode, "backdrop" | "showcase") {
        outer_px = outer_px.max(dpi.px(14));
    }

    let (vx, vy, vr, vb) = crate::topmost::get_virtual_screen_bounds();
    let max_screen_w = (vr - vx - 8).max(dpi.px(560));
    let panel_w = dpi.px(650).max(min_width).min(max_screen_w);
    let inner_w = panel_w - outer_px * 2;
    let banner_h = if wp_active && wp_mode == "banner" {
        match density {
            "compact" => dpi.px(98),
            "relaxed" => dpi.px(124),
            _ => dpi.px(110),
        }
    } else if wp_active && wp_mode == "showcase" {
        match density {
            "compact" => dpi.px(88),
            "relaxed" => dpi.px(108),
            _ => dpi.px(96),
        }
    } else {
        0
    };

    let desired_conv_rows = cfg.conv_list_rows.clamp(3, 12) as i32;
    let row_h = dpi.px(24);
    let has_update_banner = state
        .latest_update
        .as_ref()
        .map(|u| u.has_update && u.remote_version != cfg.update_ignored_version)
        .unwrap_or(false);
    // Single Instant::now() capture eliminates TOCTOU empty toast frame between sizing and painting
    let now_inst = std::time::Instant::now();
    let active_toast_msg: Option<String> = state
        .toast_banner
        .as_ref()
        .and_then(|(msg, _, exp)| if *exp > now_inst { Some(msg.clone()) } else { None });
    let has_alert_banner = state
        .snapshot
        .as_ref()
        .map(|s| !s.proxy_outage_note.is_empty() || !s.cache_culprit_summary.is_empty() || !s.t2_recovery_note.is_empty())
        .unwrap_or(false)
        || active_toast_msg.is_some();

    // Compute exact deterministic heights derived from `card_py` so no card ever overflows at any DPI/density
    let head_h = card_py * 2
        + dpi.px(138)
        + if has_update_banner { dpi.px(26) } else { 0 }
        + if !cfg.custom_subtitle.is_empty() && banner_h == 0 { dpi.px(18) } else { 0 };
    let mid_h = card_py * 2 + dpi.px(76);
    let log_cell_h = dpi.px(44);
    let log_card_h = card_py * 2 + dpi.px(20) + log_cell_h;
    let alert_h = if has_alert_banner { dpi.px(28) + gap } else { 0 };
    let footer_h = dpi.px(32);

    // Clamp rendered conversation rows against screen height so bottom cards & buttons stay reachable on high-DPI 1080p
    let fixed_h = outer_px * 2
        + if banner_h > 0 { banner_h + gap } else { 0 }
        + head_h
        + gap
        + mid_h
        + gap
        + (card_py + dpi.px(41) + dpi.px(16))
        + gap
        + log_card_h
        + gap
        + alert_h
        + footer_h;
    let max_panel_h = ((vb - vy) - dpi.px(44)).max(dpi.px(420));
    let max_fit_rows = ((max_panel_h - fixed_h) / row_h.max(1)).clamp(3, 12);
    let conv_rows = desired_conv_rows.min(max_fit_rows);
    let conv_card_h = card_py + dpi.px(41) + conv_rows * row_h + dpi.px(16);
    let total_h = fixed_h + conv_rows * row_h;

    view.canvas.ensure_size(panel_w, total_h);
    view.canvas.clear(t.panel_bg);
    view.hit_zones.clear();

    // 1. Background / Banner Wallpaper Compositing
    if wp_active {
        if wp_mode == "backdrop" || wp_mode == "showcase" {
            let sw_h = if wp_mode == "showcase" {
                (outer_px + banner_h + dpi.px(8)) as u32
            } else {
                0
            };
            if let Some(wp_buf) = state.wallpaper_mgr.render_composed(
                &cfg.wallpaper_source,
                &cfg.wallpaper_preset,
                &cfg.wallpaper_path,
                wp_mode,
                panel_w as u32,
                total_h as u32,
                cfg.wallpaper_blur,
                cfg.wallpaper_dim,
                &cfg.wallpaper_anchor,
                &t,
                sw_h,
            ) {
                view.canvas.blit_rgb_buffer(0, 0, wp_buf);
            }
        } else if banner_h > 0 {
            if let Some(wp_buf) = state.wallpaper_mgr.render_composed(
                &cfg.wallpaper_source,
                &cfg.wallpaper_preset,
                &cfg.wallpaper_path,
                "banner",
                inner_w as u32,
                banner_h as u32,
                cfg.wallpaper_blur,
                cfg.wallpaper_dim,
                &cfg.wallpaper_anchor,
                &t,
                0,
            ) {
                view.canvas.blit_rgb_buffer(outer_px, outer_px, wp_buf);
                view.canvas
                    .stroke_rect(outer_px, outer_px, inner_w, banner_h, t.border_soft);
            }
        }
    }

    let f_title = view.fonts.get(dpi, false, 108, true);
    let f_bold = view.fonts.get(dpi, false, 92, true);
    let f_ui = view.fonts.get(dpi, false, 88, false);
    let f_small = view.fonts.get(dpi, false, 80, false);
    let f_mono = view.fonts.get(dpi, true, 86, false);
    let f_mono_b = view.fonts.get(dpi, true, 92, true);
    let f_big = view.fonts.get(dpi, true, 145, true);

    let mut y = outer_px;

    // Optional banner / showcase top window overlay
    if banner_h > 0 {
        if wp_mode == "showcase" {
            view.canvas
                .stroke_rect(outer_px, y, inner_w, banner_h, t.border_soft);
        }
        if !cfg.custom_subtitle.is_empty() {
            let sub = cfg.custom_subtitle.as_str();
            let (sw, _) = view.canvas.measure_text(sub, f_small);
            let max_pill_w = (inner_w - dpi.px(16)).max(dpi.px(48));
            let pill_w = (sw + dpi.px(16)).min(max_pill_w);
            let pill_h = dpi.px(20);
            let px = outer_px + inner_w - pill_w - dpi.px(8);
            let py = y + banner_h - pill_h - dpi.px(6);
            view.canvas.fill_round_rect(px, py, pill_w, pill_h, dpi.px(6), t.card_bg, Some(t.border_soft));
            view.canvas
                .draw_text_single(px + dpi.px(8), py, pill_w - dpi.px(16), pill_h, sub, f_small, t.text_primary, false);
        }
        y += banner_h + gap;
    }

    let Some(snap) = state.snapshot.as_ref() else {
        view.canvas
            .fill_round_rect(outer_px, y, inner_w, dpi.px(80), dpi.px(8), t.card_bg, Some(t.border_soft));
        view.canvas.draw_text_single(
            outer_px + card_px,
            y + dpi.px(26),
            inner_w - card_px * 2,
            dpi.px(26),
            "正在采集 Antigravity 实时遥测数据…",
            f_title,
            t.cyan,
            false,
        );
        view.canvas.stroke_rect(0, 0, panel_w, total_h, t.border);
        view.last_width = panel_w;
        view.last_height = total_h;
        return (panel_w, total_h);
    };

    let lvl_col = level_color(snap, &t);

    // ================= CARD 1: HEALTH HEADER & QUOTA & STEPS & SLOTS =================
    view.canvas
        .fill_round_rect(outer_px, y, inner_w, head_h, dpi.px(8), t.card_bg, Some(t.border_soft));
    let cx = outer_px + card_px;
    let cw = inner_w - card_px * 2;
    let mut cy = y + card_py;

    // Row 1: Headline + Clock (advances smoothly every 1s between 2.5s engine polls)
    let live_clock_ts = (snap.generated_at as i64).saturating_add(crate::focus::live_snap_elapsed_sec(snap));
    let clock_s = Local
        .timestamp_opt(live_clock_ts, 0)
        .single()
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_default();
    view.canvas
        .draw_text_single(cx, cy, cw - dpi.px(75), dpi.px(22), &snap.headline, f_title, lvl_col, false);
    view.canvas
        .draw_text_single(cx + cw - dpi.px(72), cy, dpi.px(72), dpi.px(22), &clock_s, f_mono, t.text_muted, true);
    view.hit_zones.push(PanelHitZone {
        hit: PanelHit::HeaderStatus,
        rect: HitRect::new(cx, cy, cw - dpi.px(75), dpi.px(22)),
    });
    cy += dpi.px(24);

    if !cfg.custom_subtitle.is_empty() && banner_h == 0 {
        view.canvas
            .draw_text_single(cx, cy, cw, dpi.px(16), &cfg.custom_subtitle, f_small, t.cyan, false);
        cy += dpi.px(18);
    }

    // Row 2: Account pill + Tier badge + Back-to-live + History Range tabs (width-budgeted to prevent collisions)
    let pill_h = dpi.px(20);
    let mut tabs_total_w = 0;
    for &(_, rshort, _) in HISTORY_RANGE_SPECS.iter() {
        let (rw, _) = view.canvas.measure_text(rshort, f_small);
        tabs_total_w += rw + dpi.px(10) + dpi.px(4);
    }
    let show_tier_pill = !snap.is_custom_account_view && snap.account.online && !snap.account.tier_label.is_empty();
    let tier_pill_w = if show_tier_pill {
        view.canvas.measure_text(&snap.account.tier_label, f_small).0 + dpi.px(16)
    } else {
        0
    };
    let show_back_pill = snap.is_custom_account_view || snap.history_range != "30m";
    let back_pill_w = if show_back_pill {
        view.canvas.measure_text("返实时", f_small).0 + dpi.px(16)
    } else {
        0
    };
    let max_ap_w = (cw - tabs_total_w - tier_pill_w - back_pill_w - dpi.px(8)).max(dpi.px(76));

    let acc_pill_txt = if snap.is_custom_account_view {
        format!("{} ▾", if snap.resolved_account.is_empty() { "全机" } else { &snap.resolved_account })
    } else if !snap.account.online && snap.hub_pid_alive {
        "连接中 ▾".to_string()
    } else {
        format!("{} ▾", if snap.account.short_label.is_empty() { "离线" } else { &snap.account.short_label })
    };
    let (apw, _) = view.canvas.measure_text(&acc_pill_txt, f_bold);
    let ap_box_w = (apw + dpi.px(22)).min(max_ap_w);
    let ap_bg = if snap.is_custom_account_view { t.btn_hover } else { t.card_alt_bg };
    let ap_fg = if snap.is_custom_account_view { t.cyan } else { t.text_primary };
    view.canvas
        .fill_round_rect(cx, cy, ap_box_w, pill_h, dpi.px(4), ap_bg, Some(t.border_soft));
    view.canvas
        .draw_text_single(cx + dpi.px(7), cy, (ap_box_w - dpi.px(10)).max(dpi.px(24)), pill_h, &acc_pill_txt, f_bold, ap_fg, false);
    view.hit_zones.push(PanelHitZone {
        hit: PanelHit::AccountDropdown,
        rect: HitRect::new(cx, cy, ap_box_w, pill_h),
    });

    let mut rx = cx + ap_box_w + dpi.px(6);
    if show_tier_pill {
        let (tbg, tfg) = match snap.account.tier_label.as_str() {
            "Ultra" => (t.purple_bg, t.purple),
            "Pro" => (t.btn_hover, t.cyan),
            _ => (t.card_alt_bg, t.text_secondary),
        };
        let (tw, _) = view.canvas.measure_text(&snap.account.tier_label, f_small);
        let tbw = tw + dpi.px(10);
        view.canvas.fill_round_rect(rx, cy, tbw, pill_h, dpi.px(4), tbg, None);
        view.canvas
            .draw_text_single(rx + dpi.px(5), cy, tw + 2, pill_h, &snap.account.tier_label, f_small, tfg, false);
        rx += tbw + dpi.px(6);
    }
    if show_back_pill {
        let btxt = "返实时";
        let (bw, _) = view.canvas.measure_text(btxt, f_small);
        let bbw = bw + dpi.px(10);
        view.canvas
            .fill_round_rect(rx, cy, bbw, pill_h, dpi.px(4), t.btn_bg, Some(t.cyan));
        view.canvas
            .draw_text_single(rx + dpi.px(5), cy, bw + 2, pill_h, btxt, f_small, t.cyan, false);
        view.hit_zones.push(PanelHitZone {
            hit: PanelHit::BackToLive,
            rect: HitRect::new(rx, cy, bbw, pill_h),
        });
    }

    // Right-aligned range tabs
    let mut tab_x = cx + cw;
    for &(rkey, rshort, _) in HISTORY_RANGE_SPECS.iter().rev() {
        let (rw, _) = view.canvas.measure_text(rshort, f_small);
        let bw = rw + dpi.px(10);
        tab_x -= bw;
        let active = snap.history_range == rkey;
        let bg = if active { t.btn_active } else { t.btn_bg };
        let fg = if active { t.cyan } else { t.text_secondary };
        view.canvas.fill_round_rect(tab_x, cy, bw, pill_h, dpi.px(4), bg, None);
        view.canvas
            .draw_text_single(tab_x + dpi.px(5), cy, rw + 2, pill_h, rshort, f_small, fg, false);
        view.hit_zones.push(PanelHitZone {
            hit: PanelHit::RangeTab(rkey.to_string()),
            rect: HitRect::new(tab_x, cy, bw, pill_h),
        });
        tab_x -= dpi.px(4);
    }
    cy += dpi.px(25);

    // Row 3: Sub-headline
    view.canvas
        .draw_text_single(cx, cy, cw, dpi.px(18), &snap.sub_headline, f_ui, t.text_secondary, false);
    cy += dpi.px(21);

    // Row 4: Quota pools summary + G/3P quick switch
    let active_fam = if snap.account.quota_family.eq_ignore_ascii_case("3p") { "3p" } else { "gemini" };
    let p5_s = snap
        .account
        .five_hour_pct
        .map(|v| format!("{v:.1}%"))
        .unwrap_or_else(|| "—".to_string());
    let pw_s = snap
        .account
        .weekly_pct
        .map(|v| format!("{v:.0}%"))
        .unwrap_or_else(|| "—".to_string());
    let burn_s = snap
        .account
        .burn_pct_per_hour
        .filter(|b| *b > 0.05)
        .map(|b| format!(" · 燃速 {b:.1}%/h"))
        .unwrap_or_default();
    let quota_line = if snap.is_custom_account_view {
        format!(
            "历史独立视角 · {} · {} 步",
            snap.history_range_label, snap.range_steps
        )
    } else {
        format!(
            "{} 5h额度 {}  │  周额度 {}{}",
            if active_fam == "3p" { "3P池" } else { "Gemini池" },
            p5_s,
            pw_s,
            burn_s
        )
    };
    view.canvas
        .draw_text_single(cx, cy, cw - dpi.px(94), dpi.px(18), &quota_line, f_ui, t.text_primary, false);
    // Pool pills G / 3P
    let p3_w = dpi.px(40);
    let pg_w = dpi.px(46);
    let p3_x = cx + cw - p3_w;
    let pg_x = p3_x - dpi.px(4) - pg_w;
    for &(fam, lbl, px, pw) in &[("gemini", "Gemini", pg_x, pg_w), ("3p", "3P", p3_x, p3_w)] {
        let act = active_fam == fam;
        view.canvas.fill_round_rect(
            px,
            cy,
            pw,
            dpi.px(18),
            dpi.px(4),
            if act { t.btn_active } else { t.btn_bg },
            None,
        );
        let (lw, _) = view.canvas.measure_text(lbl, f_small);
        view.canvas.draw_text_single(
            px + (pw - lw) / 2,
            cy,
            lw + 2,
            dpi.px(18),
            lbl,
            f_small,
            if act { t.cyan } else { t.text_muted },
            false,
        );
        view.hit_zones.push(PanelHitZone {
            hit: PanelHit::PoolSwitch(fam.to_string()),
            rect: HitRect::new(px, cy, pw, dpi.px(18)),
        });
    }
    cy += dpi.px(23);

    // Row 5: 24h steps progress bar
    let eff_steps = snap.rolling_24h_steps.unwrap_or(snap.today_steps);
    let step_col = compute_steps_color(
        eff_steps,
        snap.daily_steps_warn,
        snap.daily_steps_alert,
        t.green,
        t.red,
        t.is_light,
    );
    let steps_lbl = format!(
        "近24h步数({}): {}/{} (主{}/子{} · 近1h {})",
        snap.steps_scope_label,
        eff_steps,
        snap.daily_steps_alert,
        snap.main_24h_steps,
        snap.subagent_24h_steps,
        snap.last_1h_steps
    );
    view.canvas
        .draw_text_single(cx, cy, cw, dpi.px(16), &steps_lbl, f_small, t.text_secondary, false);
    cy += dpi.px(17);
    let bar_h = dpi.px(6);
    view.canvas
        .fill_round_rect(cx, cy, cw, bar_h, dpi.px(3), t.bar_track, None);
    let frac = ((eff_steps as f64) / (snap.daily_steps_alert.max(1) as f64)).clamp(0.0, 1.0);
    let fill_w = ((cw as f64) * frac).round() as i32;
    if fill_w > 0 {
        view.canvas
            .fill_round_rect(cx, cy, fill_w.max(dpi.px(4)), bar_h, dpi.px(3), step_col, None);
    }
    view.hit_zones.push(PanelHitZone {
        hit: PanelHit::StepsBar,
        rect: HitRect::new(cx, cy - dpi.px(17), cw, dpi.px(25)),
    });
    cy += dpi.px(11);

    // Row 6: Local slots bar
    let slot_txt = if let Some(ref si) = snap.slot_inventory {
        if si.cap <= 0 {
            format!(
                "本地会话: {} 条 ({} · 无限历史) │ 主 {} / 可清子 {} ({})",
                si.total_db,
                format_bytes_human(si.total_bytes),
                si.main_count,
                si.cleanable_sub_count,
                format_bytes_human(si.cleanable_bytes)
            )
        } else {
            format!(
                "本地槽位: {}/{} ({:.0}% · 余 {}) │ 主 {} / 可清子 {}",
                si.total_db,
                si.cap,
                si.usage_pct(),
                si.remaining_slots,
                si.main_count,
                si.cleanable_sub_count
            )
        }
    } else {
        "本地会话盘点中…".to_string()
    };
    let slot_col = snap
        .slot_inventory
        .as_ref()
        .map(|si| {
            if si.main_at_risk || si.status == "danger" {
                t.red
            } else if si.status == "warn" {
                t.orange
            } else {
                t.text_secondary
            }
        })
        .unwrap_or(t.text_secondary);
    view.canvas
        .draw_text_single(cx, cy, cw - dpi.px(66), dpi.px(18), &slot_txt, f_small, slot_col, false);
    view.canvas
        .draw_text_single(cx + cw - dpi.px(64), cy, dpi.px(64), dpi.px(18), "管理清理 ▸", f_small, t.cyan, true);
    view.hit_zones.push(PanelHitZone {
        hit: PanelHit::SlotsBar,
        rect: HitRect::new(cx, cy, cw, dpi.px(18)),
    });
    cy += dpi.px(20);

    if has_update_banner {
        if let Some(ref u) = state.latest_update {
            let msg = format!(
                "↑ 发现新版本 v{}：{}（点击打开 Releases · 运行 scripts/build_rust.ps1 更新）",
                u.remote_version, u.summary
            );
            view.canvas.fill_round_rect(
                cx,
                cy,
                cw,
                dpi.px(22),
                dpi.px(4),
                t.btn_active,
                Some(t.cyan),
            );
            view.canvas
                .draw_text_single(cx + dpi.px(8), cy, cw - dpi.px(16), dpi.px(22), &msg, f_small, t.cyan, false);
            view.hit_zones.push(PanelHitZone {
                hit: PanelHit::UpdateBanner,
                rect: HitRect::new(cx, cy, cw, dpi.px(22)),
            });
        }
    }

    y += head_h + gap;

    // ================= CARD 2 & 3: THROUGHPUT + FRESHNESS (SIDE BY SIDE) =================
    let half_w = (inner_w - gap) / 2;
    let right_x = outer_px + half_w + gap;
    let right_w = inner_w - half_w - gap;

    // Card 2: Speed (single focus source shared with the capsule bar and tooltips)
    let focus = resolve_focus(snap, state.pinned_conv_id.as_deref());
    view.canvas
        .fill_round_rect(outer_px, y, half_w, mid_h, dpi.px(8), t.card_bg, Some(t.border_soft));
    let scx = outer_px + card_px;
    let scw = half_w - card_px * 2;
    view.canvas.draw_text_single(
        scx,
        y + card_py,
        scw,
        dpi.px(16),
        &focus.speed_card_title(),
        f_small,
        t.text_muted,
        false,
    );
    let (tps_big, tps_col) = focus.speed_text_and_color(&t);
    let tps_font = if view.canvas.measure_text(&tps_big, f_big).0 <= scw {
        f_big
    } else {
        f_title
    };
    view.canvas
        .draw_text_single(scx, y + card_py + dpi.px(20), scw, dpi.px(28), &tps_big, tps_font, tps_col, false);
    let ttft_sub = match (focus.ttft, focus.ttft_avg, focus.ttft_max) {
        (Some(cur), Some(avg), Some(mx)) => format!("TTFT {cur:.1}s · 近10步均 {avg:.1}s / 峰 {mx:.1}s"),
        (Some(cur), _, _) => format!("首字延迟 TTFT {cur:.1}s"),
        _ => "首字延迟等待采样".to_string(),
    };
    view.canvas.draw_text_single(
        scx,
        y + card_py + dpi.px(54),
        scw,
        dpi.px(18),
        &ttft_sub,
        f_small,
        t.text_secondary,
        false,
    );
    view.hit_zones.push(PanelHitZone {
        hit: PanelHit::SpeedCard,
        rect: HitRect::new(outer_px, y, half_w, mid_h),
    });

    // Card 3: Freshness
    view.canvas
        .fill_round_rect(right_x, y, right_w, mid_h, dpi.px(8), t.card_bg, Some(t.border_soft));
    let fcx = right_x + card_px;
    let fcw = right_w - card_px * 2;
    view.canvas.draw_text_single(
        fcx,
        y + card_py,
        fcw,
        dpi.px(16),
        &focus.freshness_header(),
        f_small,
        t.text_muted,
        false,
    );
    let (fresh_big, f_col) = {
        let (txt, ck) = focus.freshness_card();
        let c = match ck {
            "green" => t.green,
            "orange" => t.orange,
            "red" => t.red,
            _ => t.text_secondary,
        };
        (txt, c)
    };
    let fresh_font = if view.canvas.measure_text(&fresh_big, f_big).0 <= fcw {
        f_big
    } else {
        f_title
    };
    view.canvas
        .draw_text_single(fcx, y + card_py + dpi.px(20), fcw, dpi.px(28), &fresh_big, fresh_font, f_col, false);
    let fresh_sub = if let Some(fc) = focus.fresh_conv {
        let nm = if fc.title.is_empty() {
            fc.short_id.clone()
        } else {
            truncate_display_width(&fc.title, 18)
        };
        format!(
            "{nm} ({}) · 队列 {} 条",
            format_tokens(fc.context_tokens),
            snap.large_freshness_list.len()
        )
    } else if !snap.min_freshness_conv.is_empty() {
        let nm = if snap.min_freshness_title.is_empty() {
            snap.min_freshness_conv.clone()
        } else {
            truncate_display_width(&snap.min_freshness_title, 18)
        };
        format!(
            "{nm} ({}) · 队列 {} 条",
            format_tokens(snap.min_freshness_ctx),
            snap.large_freshness_list.len()
        )
    } else {
        "暂无活跃大上下文主对话 (≥100K)".to_string()
    };
    view.canvas.draw_text_single(
        fcx,
        y + card_py + dpi.px(54),
        fcw,
        dpi.px(18),
        &fresh_sub,
        f_small,
        t.text_secondary,
        false,
    );
    view.hit_zones.push(PanelHitZone {
        hit: PanelHit::FreshnessCard,
        rect: HitRect::new(right_x, y, right_w, mid_h),
    });

    y += mid_h + gap;

    // ================= CARD 4: 9-COLUMN SCROLLABLE CONVERSATION TABLE =================
    view.canvas
        .fill_round_rect(outer_px, y, inner_w, conv_card_h, dpi.px(8), t.card_bg, Some(t.border_soft));
    let mut ty = y + card_py;
    let convs = filtered_conversations(snap, &cfg.conv_filter);
    let max_off = convs.len().saturating_sub(conv_rows as usize);
    if state.conv_scroll_offset > max_off {
        state.conv_scroll_offset = max_off;
    }
    let slice_start = state.conv_scroll_offset;
    let shown_cnt = convs.len().saturating_sub(slice_start).min(conv_rows as usize);
    let need_scrollbar = convs.len() > conv_rows as usize;
    let header_title = if need_scrollbar && shown_cnt > 0 {
        format!(
            "活跃对话 (主 {} / 子 {} · 展示 {}-{}/{})",
            snap.total_matched_main,
            snap.total_matched_sub,
            slice_start + 1,
            slice_start + shown_cnt,
            convs.len()
        )
    } else {
        format!(
            "活跃对话 (主 {} / 子 {} · 展示 {}/{})",
            snap.total_matched_main,
            snap.total_matched_sub,
            shown_cnt,
            convs.len()
        )
    };
    view.canvas
        .draw_text_single(cx, ty, cw - dpi.px(170), dpi.px(20), &header_title, f_bold, t.text_primary, false);

    // Filter buttons: 主对话 / 子代理 / 全部
    let mut fx = cx + cw;
    for &(fkey, flbl) in &[("all", "全部"), ("subagent", "子代理"), ("main", "主对话")] {
        let (lw, _) = view.canvas.measure_text(flbl, f_small);
        let bw = lw + dpi.px(10);
        fx -= bw;
        let act = cfg.conv_filter == fkey;
        view.canvas.fill_round_rect(
            fx,
            ty,
            bw,
            dpi.px(18),
            dpi.px(4),
            if act { t.btn_active } else { t.btn_bg },
            None,
        );
        view.canvas.draw_text_single(
            fx + dpi.px(5),
            ty,
            lw + 2,
            dpi.px(18),
            flbl,
            f_small,
            if act { t.cyan } else { t.text_muted },
            false,
        );
        view.hit_zones.push(PanelHitZone {
            hit: PanelHit::ConvFilter(fkey.to_string()),
            rect: HitRect::new(fx, ty, bw, dpi.px(18)),
        });
        fx -= dpi.px(4);
    }
    ty += dpi.px(23);

    // Reserve right scrollbar gutter when overflowing; tuned columns keep TTFT/TPS comfortably spacious
    let sb_gutter = if need_scrollbar { dpi.px(8) } else { 0 };
    let table_w = cw - sb_gutter;
    let col_role_w = dpi.px(24);
    let col_model_w = dpi.px(90);
    let col_ctx_w = dpi.px(54);
    let col_ttft_bar_w = dpi.px(58);
    let col_ttft_val_w = dpi.px(46);
    let col_cache_bar_w = dpi.px(74);
    let col_hit_w = dpi.px(52);
    let col_tps_min = dpi.px(54);
    let fixed_other = col_role_w + col_model_w + col_ctx_w + col_ttft_bar_w + col_ttft_val_w + col_cache_bar_w + col_hit_w;
    let col_title_w = dpi.px(132).min((table_w - fixed_other - col_tps_min).max(dpi.px(84)));
    let col_tps_w = (table_w - fixed_other - col_title_w).max(dpi.px(46));

    let hdrs = [
        (0, col_role_w, "类"),
        (col_role_w, col_title_w, "对话 ID / 标题"),
        (col_role_w + col_title_w, col_model_w, "模型"),
        (col_role_w + col_title_w + col_model_w, col_ctx_w, "上下文"),
        (col_role_w + col_title_w + col_model_w + col_ctx_w, col_ttft_bar_w, "TTFT轨"),
        (col_role_w + col_title_w + col_model_w + col_ctx_w + col_ttft_bar_w, col_ttft_val_w, "首字"),
        (col_role_w + col_title_w + col_model_w + col_ctx_w + col_ttft_bar_w + col_ttft_val_w, col_cache_bar_w, "近10步缓存"),
        (col_role_w + col_title_w + col_model_w + col_ctx_w + col_ttft_bar_w + col_ttft_val_w + col_cache_bar_w, col_hit_w, "平均命中"),
        (table_w - col_tps_w, col_tps_w, "平均速度"),
    ];
    for &(ox, ow, label) in &hdrs {
        view.canvas
            .draw_text_single(cx + ox, ty, ow, dpi.px(16), label, f_small, t.text_muted, false);
    }
    ty += dpi.px(18);
    view.canvas.fill_rect(cx, ty - 1, cw, 1, t.divider);

    let list_top = ty;
    let list_h = conv_rows * row_h;

    if convs.is_empty() {
        view.canvas.draw_text_single(
            cx,
            ty + dpi.px(16),
            table_w,
            dpi.px(20),
            "当前视角下暂无活跃对话记录",
            f_ui,
            t.text_muted,
            false,
        );
    } else {
        for (i, c) in convs.iter().skip(slice_start).take(conv_rows as usize).enumerate() {
            let ry = ty + (i as i32) * row_h;
            let row_rect = HitRect::new(cx, ry, table_w, row_h);
            let is_hover = matches!(&view.hover, PanelHit::ConvRow(id) if id == &c.conversation_id);
            let is_pin = state.pinned_conv_id.as_deref() == Some(c.conversation_id.as_str());
            if is_hover {
                view.canvas.fill_round_rect(cx, ry, table_w, row_h - 1, dpi.px(4), t.btn_hover, None);
            } else if i % 2 == 1 {
                view.canvas.fill_rect(cx, ry, table_w, row_h - 1, t.card_alt_bg);
            }
            draw_conv_row(
                view,
                dpi,
                c,
                cx,
                ry,
                row_h,
                &[
                    col_role_w,
                    col_title_w,
                    col_model_w,
                    col_ctx_w,
                    col_ttft_bar_w,
                    col_ttft_val_w,
                    col_cache_bar_w,
                    col_hit_w,
                    col_tps_w,
                ],
                is_pin,
                &t,
                f_small,
                f_mono,
            );
            view.hit_zones.push(PanelHitZone {
                hit: PanelHit::ConvRow(c.conversation_id.clone()),
                rect: row_rect,
            });
        }
        // Custom theme-adaptive vertical scrollbar when list overflows
        if need_scrollbar {
            let sb_w = dpi.px(5).max(3);
            let sb_x = cx + cw - sb_w;
            let track_y = list_top + dpi.px(2);
            let track_h = (list_h - dpi.px(4)).max(dpi.px(24));
            view.canvas.fill_round_rect(sb_x, track_y, sb_w, track_h, sb_w / 2, t.bar_track, None);
            let thumb_h = (((track_h as f64) * (conv_rows as f64) / (convs.len() as f64)).round() as i32)
                .clamp(dpi.px(18), track_h);
            let travel = (track_h - thumb_h).max(0);
            let thumb_y = if max_off > 0 {
                track_y + (((travel as f64) * (slice_start as f64) / (max_off as f64)).round() as i32)
            } else {
                track_y
            };
            view.canvas.fill_round_rect(sb_x, thumb_y, sb_w, thumb_h, sb_w / 2, t.border, None);
        }
    }
    view.conv_list_rect = HitRect::new(cx, list_top, cw, list_h);

    // Resize grip bar at bottom of Card 4
    let grip_y = y + conv_card_h - dpi.px(12);
    let grip_w = dpi.px(46);
    view.canvas.fill_round_rect(
        outer_px + (inner_w - grip_w) / 2,
        grip_y + dpi.px(4),
        grip_w,
        dpi.px(3),
        dpi.px(2),
        t.bar_dim,
        None,
    );
    view.hit_zones.push(PanelHitZone {
        hit: PanelHit::ResizeGrip,
        rect: HitRect::new(outer_px, grip_y, inner_w, dpi.px(12)),
    });

    y += conv_card_h + gap;

    // ================= CARD 5: 4-CELL LOG MONITOR =================
    view.canvas
        .fill_round_rect(outer_px, y, inner_w, log_card_h, dpi.px(8), t.card_bg, Some(t.border_soft));
    let log_title = format!(
        "底层日志监控 ({} · {} / 今日) — 单击格子复制明细",
        snap.log_scope_label, snap.history_range_label
    );
    view.canvas
        .draw_text_single(cx, y + card_py, cw, dpi.px(16), &log_title, f_small, t.text_muted, false);

    let cell_y = y + card_py + dpi.px(20);
    let cell_h = log_card_h - card_py * 2 - dpi.px(20);
    let cell_gap = dpi.px(8);
    let cell_w = (cw - cell_gap * 3) / 4;
    let cells = [
        ("503", "503 繁忙", snap.recent_503, snap.today_503, t.red),
        ("timeout", "请求超时", snap.recent_timeout, snap.today_timeout, t.orange),
        ("403", "403 权限", snap.recent_403, snap.today_403, t.red),
        ("retry", "网络重试", snap.recent_retry, snap.today_retry, t.cyan),
    ];
    for (idx, &(cat, title, rec, tod, active_col)) in cells.iter().enumerate() {
        let bx = cx + (idx as i32) * (cell_w + cell_gap);
        let is_h = matches!(&view.hover, PanelHit::LogCell(c) if c == cat);
        view.canvas.fill_round_rect(
            bx,
            cell_y,
            cell_w,
            cell_h,
            dpi.px(6),
            if is_h { t.btn_hover } else { t.card_alt_bg },
            Some(t.border_soft),
        );
        view.canvas.draw_text_single(
            bx + dpi.px(8),
            cell_y + dpi.px(4),
            cell_w - dpi.px(16),
            dpi.px(15),
            title,
            f_small,
            t.text_muted,
            false,
        );
        let val_s = format!("{rec} / {tod}");
        let vcol = if rec > 0 { active_col } else { t.text_primary };
        view.canvas.draw_text_single(
            bx + dpi.px(8),
            cell_y + dpi.px(20),
            cell_w - dpi.px(16),
            dpi.px(20),
            &val_s,
            f_mono_b,
            vcol,
            false,
        );
        view.hit_zones.push(PanelHitZone {
            hit: PanelHit::LogCell(cat.to_string()),
            rect: HitRect::new(bx, cell_y, cell_w, cell_h),
        });
    }

    y += log_card_h + gap;

    // ================= ALERT / TOAST BANNER =================
    if has_alert_banner {
        // Real outages / alerts always take precedence over transient copy toasts
        let banner_txt = if !snap.proxy_outage_note.is_empty() {
            snap.proxy_outage_note.clone()
        } else if !snap.cache_culprit_summary.is_empty() {
            format_cache_culprit_banner(snap)
        } else if !snap.t2_recovery_note.is_empty() {
            snap.t2_recovery_note.clone()
        } else if let Some(ref msg) = active_toast_msg {
            msg.clone()
        } else {
            String::new()
        };
        view.canvas.fill_round_rect(
            outer_px,
            y,
            inner_w,
            dpi.px(28),
            dpi.px(6),
            t.alert_banner_bg,
            Some(t.alert_banner_border),
        );
        view.canvas.draw_text_single(
            outer_px + dpi.px(10),
            y,
            inner_w - dpi.px(20),
            dpi.px(28),
            &banner_txt,
            f_small,
            t.alert_banner_text,
            false,
        );
        y += dpi.px(28) + gap;
    }

    // ================= BOTTOM ACTION BUTTONS =================
    let buttons = [
        (PanelHit::BtnTopmost, if cfg.topmost { "置顶:开" } else { "置顶:关" }),
        (PanelHit::BtnNotify, if cfg.notifications_enabled { "通知:开" } else { "通知:关" }),
        (PanelHit::BtnAppearance, "外观壁纸"),
        (PanelHit::BtnSettings, "参数设置"),
        (PanelHit::BtnCopySummary, "复制摘要"),
        (PanelHit::BtnOpenLogs, "日志目录"),
        (PanelHit::BtnQuit, "退出"),
    ];
    let bgap = dpi.px(6);
    let bw = (inner_w - bgap * (buttons.len() as i32 - 1)) / buttons.len() as i32;
    for (idx, (hit_k, label)) in buttons.iter().enumerate() {
        let bx = outer_px + (idx as i32) * (bw + bgap);
        let is_h = &view.hover == hit_k;
        let bg = if is_h { t.btn_hover } else { t.btn_bg };
        let fg = if matches!(hit_k, PanelHit::BtnQuit) { t.red } else { t.btn_text };
        view.canvas
            .fill_round_rect(bx, y, bw, footer_h, dpi.px(6), bg, Some(t.border_soft));
        let (lw, _) = view.canvas.measure_text(label, f_small);
        view.canvas
            .draw_text_single(bx + (bw - lw) / 2, y, lw + 2, footer_h, label, f_small, fg, false);
        view.hit_zones.push(PanelHitZone {
            hit: hit_k.clone(),
            rect: HitRect::new(bx, y, bw, footer_h),
        });
    }

    view.canvas.stroke_rect(0, 0, panel_w, total_h, t.border);
    view.last_width = panel_w;
    view.last_height = total_h;
    (panel_w, total_h)
}

#[allow(clippy::too_many_arguments)]
fn draw_conv_row(
    view: &mut ExpandedPanelView,
    dpi: DpiScale,
    c: &ConversationSummary,
    x0: i32,
    y: i32,
    h: i32,
    cols: &[i32; 9],
    is_pinned: bool,
    t: &ThemePalette,
    f_small: windows_sys::Win32::Graphics::Gdi::HFONT,
    f_mono: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    let mut x = x0;
    // 1. Role badge
    let rtxt = if is_pinned { "★" } else if c.is_subagent { "子" } else { "主" };
    let rcol = if is_pinned { t.cyan } else if c.is_subagent { t.purple } else { t.green };
    view.canvas.draw_text_single(x + 2, y, cols[0] - 2, h, rtxt, f_small, rcol, false);
    x += cols[0];

    // 2. Short ID + title
    let title_s = if c.title.is_empty() {
        c.short_id.clone()
    } else {
        format!("{} {}", c.short_id, truncate_display_width(&c.title, 18))
    };
    view.canvas
        .draw_text_single(x, y, cols[1] - 4, h, &title_s, f_small, t.text_primary, false);
    x += cols[1];

    // 3. Model
    view.canvas
        .draw_text_single(x, y, cols[2] - 4, h, &c.model, f_small, t.text_secondary, false);
    x += cols[2];

    // 4. Context tokens
    let ctx_s = format_tokens(c.context_tokens);
    view.canvas
        .draw_text_single(x, y, cols[3] - 4, h, &ctx_s, f_mono, t.text_secondary, false);
    x += cols[3];

    // 5. TTFT 10-step micro-bars
    let slot_w = dpi.px(4);
    let slot_gap = dpi.px(1);
    let bar_max_h = h - dpi.px(8);
    let base_y = y + h - dpi.px(4);
    let placeholder_h = dpi.px(2).max(1);
    for (idx, tf_opt) in c.recent_ttfts.iter().rev().take(10).rev().enumerate() {
        let bx = x + (idx as i32) * (slot_w + slot_gap);
        if let Some(tf) = tf_opt.filter(|v| v.is_finite() && *v >= 0.0) {
            let bh = (((tf / 60.0).clamp(0.12, 1.0)) * (bar_max_h as f64)).round() as i32;
            let bc = if tf >= 90.0 {
                t.red
            } else if tf >= 45.0 {
                t.orange
            } else if tf >= 15.0 {
                t.cyan
            } else {
                t.green
            };
            view.canvas.fill_rect(bx, base_y - bh, slot_w, bh, bc);
        } else {
            view.canvas.fill_rect(bx, base_y - placeholder_h, slot_w, placeholder_h, t.bar_dim);
        }
    }
    x += cols[4];

    // 6. Latest TTFT value
    let ttft_s = c.ttft_sec.map(|v| format!("{v:.1}s")).unwrap_or_else(|| "—".to_string());
    let ttft_col = match c.ttft_sec {
        Some(v) if v >= 45.0 => t.orange,
        Some(_) => t.text_secondary,
        None => t.text_muted,
    };
    view.canvas
        .draw_text_single(x, y, cols[5] - 2, h, &ttft_s, f_mono, ttft_col, false);
    x += cols[5];

    // 7. Cache 10-step micro-blocks
    let blk_w = dpi.px(5);
    let blk_gap = dpi.px(2);
    let blk_h = dpi.px(10);
    let by = y + (h - blk_h) / 2;
    for (idx, st) in c.recent_steps.iter().rev().take(10).rev().enumerate() {
        let bx = x + (idx as i32) * (blk_w + blk_gap);
        let tier = resolve_cache_visual_tier(&st.classification, &st.reason, st.is_compact, st.is_revert);
        let bc = match tier {
            "red" => t.red,
            "purple" => t.purple,
            "orange" => t.orange,
            _ => t.green,
        };
        view.canvas.fill_rect(bx, by, blk_w, blk_h, bc);
    }
    x += cols[6];

    // 8. Hit rate: 10-step cacheable average, color = latest step tier
    let last_st = c.recent_steps.last();
    let tier = resolve_cache_visual_tier(
        last_st.map(|s| s.classification.as_str()).unwrap_or(""),
        &c.latest_cache_reason,
        last_st.map(|s| s.is_compact).unwrap_or(false),
        last_st.map(|s| s.is_revert).unwrap_or(false),
    );
    let hit_col = match tier {
        "red" => t.red,
        "purple" => t.purple,
        "orange" => t.orange,
        _ => t.green,
    };
    let (hit_s, hit_col) = match c.hit_avg10 {
        Some(avg) => (format!("{avg:.1}%"), hit_col),
        None => (
            cold_short_badge(&c.latest_cache_reason).unwrap_or("冷启").to_string(),
            if tier == "green" { t.orange } else { hit_col },
        ),
    };
    view.canvas
        .draw_text_single(x, y, cols[7] - 2, h, &hit_s, f_mono, hit_col, false);
    x += cols[7];

    // 9. Average speed (robust 10-step)
    let tps_s = c
        .tps
        .map(|v| {
            if v >= 1000.0 {
                format!("{:.1}k/s", v / 1000.0)
            } else {
                format!("{v:.0}t/s")
            }
        })
        .unwrap_or_else(|| "—".to_string());
    let tps_col = if c.speed_status == "slow" { t.orange } else { t.cyan };
    view.canvas
        .draw_text_single(x, y, cols[8] - 2, h, &tps_s, f_mono, tps_col, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_culprit_banner_includes_human_readable_prefix_and_waste() {
        let mut snap = MonitorSnapshot::default();
        snap.history_range = "30m".to_string();
        snap.cache_culprit_summary = "feb5f8 (12-12)".to_string();
        snap.wasted_cold_tokens_total = 379_667;
        let single = format_cache_culprit_banner(&snap);
        assert!(single.starts_with("单步异常掉缓存：feb5f8 (12-12)"), "got: {single}");
        assert!(single.contains("多耗冷算 379.7K"), "got: {single}");

        snap.max_consec_miss = 3;
        let consec = format_cache_culprit_banner(&snap);
        assert!(consec.starts_with("连续 3 步异常掉缓存：feb5f8 (12-12)"), "got: {consec}");

        snap.max_consec_miss = 0;
        snap.is_historical_rating = true;
        snap.history_range = "6h".to_string();
        snap.history_range_label = "近 6 小时".to_string();
        let hist = format_cache_culprit_banner(&snap);
        assert!(hist.starts_with("近 6 小时内曾掉缓存：feb5f8 (12-12)"), "got: {hist}");
    }
}
