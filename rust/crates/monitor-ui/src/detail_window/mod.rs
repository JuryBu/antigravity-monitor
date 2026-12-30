//! Native opaque borderless Conversation Detail Window with 3 synchronized charts,
//! range filters (`recent60`, `recent180`, `abnormal`, `all`), hover crosshair, click lock,
//! Left/Right keyboard stepping, and copyable full long-line report.
//! 1:1 port of `ui/detail_window.py`.

pub mod charts;

use crate::app_state::{copy_text_to_clipboard, SharedUiState, UiAction};
use crate::canvas::{DibCanvas, DpiScale, FontCache, HitRect};
use crate::detail_window::charts::{draw_three_charts, ChartPlotGeometry};
use crate::themes::Rgb;
use crate::topmost::{get_monitor_work_area_for_point, get_virtual_screen_bounds};
use chrono::{Local, TimeZone};
use monitor_core::constants::{cache_reason_cn, cold_short_badge};
use monitor_core::formatting::{
    compute_scope_avg_tps, format_countdown, format_delta_tokens, format_media_tag, format_tokens,
    TpsStepSample,
};
use monitor_core::models::{ConversationDetailReport, DetailPoint};
use monitor_core::serializers::format_detail_text_report;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailHit {
    None,
    HeaderDrag,
    CloseBtn,
    RangeTab(&'static str),
    BtnPin,
    BtnCopyReport,
    BtnRefresh,
    BtnCloseBottom,
}

#[derive(Debug, Clone)]
pub struct DetailHitZone {
    pub hit: DetailHit,
    pub rect: HitRect,
}

pub struct DetailWindowView {
    pub hwnd: HWND,
    pub visible: bool,
    pub conv_id: String,
    pub range_mode: &'static str, // "recent60" | "recent180" | "abnormal" | "all"
    pub hover_idx: Option<usize>,
    pub locked_idx: Option<usize>,
    pub chart_geom: ChartPlotGeometry,
    pub canvas: DibCanvas,
    pub fonts: FontCache,
    pub hit_zones: Vec<DetailHitZone>,
    pub hover_hit: DetailHit,
    pub last_width: i32,
    pub last_height: i32,
    pub dragging: bool,
    pub drag_armed: bool,
    pub pressed_hit: DetailHit,
    pub drag_start_screen: (i32, i32),
    pub drag_win_start: (i32, i32),
    pub copy_feedback_ticks: u8,
    /// Queue of conversation IDs whose cached detail reports should be dropped from `SharedUiState`.
    pub pending_release_cids: Vec<String>,
}

impl Default for DetailWindowView {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            visible: false,
            conv_id: String::new(),
            range_mode: "recent60",
            hover_idx: None,
            locked_idx: None,
            chart_geom: ChartPlotGeometry::default(),
            canvas: DibCanvas::default(),
            fonts: FontCache::default(),
            hit_zones: Vec::new(),
            hover_hit: DetailHit::None,
            last_width: 0,
            last_height: 0,
            dragging: false,
            drag_armed: false,
            pressed_hit: DetailHit::None,
            drag_start_screen: (0, 0),
            drag_win_start: (0, 0),
            copy_feedback_ticks: 0,
            pending_release_cids: Vec::new(),
        }
    }
}

impl DetailWindowView {
    pub fn release_resources(&mut self) {
        self.canvas.release();
        self.fonts.clear();
        self.hit_zones.clear();
        self.hit_zones.shrink_to_fit();
        if !self.conv_id.is_empty() && !self.pending_release_cids.contains(&self.conv_id) {
            self.pending_release_cids.push(self.conv_id.clone());
        }
        self.visible = false;
        self.dragging = false;
        self.drag_armed = false;
        self.pressed_hit = DetailHit::None;
        self.hover_idx = None;
        self.locked_idx = None;
    }

    pub fn has_active_capture(&self) -> bool {
        self.dragging || self.drag_armed || self.pressed_hit != DetailHit::None
    }

    pub fn cancel_interaction(&mut self) {
        self.dragging = false;
        self.drag_armed = false;
        self.pressed_hit = DetailHit::None;
    }

    /// Conversation id whose cached detail report can now be dropped (call after hiding/switching).
    pub fn take_pending_release(&mut self) -> Option<String> {
        self.pending_release_cids.pop()
    }

    pub fn open_for(&mut self, conv_id: &str) {
        if self.conv_id != conv_id {
            if !self.conv_id.is_empty() && !self.pending_release_cids.contains(&self.conv_id) {
                self.pending_release_cids.push(self.conv_id.clone());
            }
            self.conv_id = conv_id.to_string();
            self.hover_idx = None;
            self.locked_idx = None;
        }
        self.pending_release_cids.retain(|id| id != conv_id);
        self.visible = true;
    }

    pub fn filtered_points<'a>(&self, report: &'a ConversationDetailReport) -> Vec<&'a DetailPoint> {
        let all = &report.points;
        match self.range_mode {
            "recent60" => all.iter().rev().take(60).collect::<Vec<_>>().into_iter().rev().collect(),
            "recent180" => all.iter().rev().take(180).collect::<Vec<_>>().into_iter().rev().collect(),
            "abnormal" => all
                .iter()
                .filter(|p| {
                    p.classification == "abnormal_miss"
                        || p.is_compact
                        || p.is_revert
                        || p.is_account_switch
                        || p.ttft_sec.is_some_and(|t| t >= 45.0)
                })
                .collect(),
            _ => all.iter().collect(),
        }
    }

    pub fn active_point_index(&self, count: usize) -> Option<usize> {
        if count == 0 {
            return None;
        }
        self.hover_idx
            .or(self.locked_idx)
            .map(|i| i.min(count - 1))
    }

    pub fn step_selection(&mut self, delta: isize, report: Option<&ConversationDetailReport>) -> bool {
        let Some(rep) = report else {
            return false;
        };
        let pts = self.filtered_points(rep);
        if pts.is_empty() {
            return false;
        }
        let cur = self
            .locked_idx
            .or(self.hover_idx)
            .unwrap_or(pts.len() - 1) as isize;
        let next = (cur + delta).clamp(0, (pts.len() - 1) as isize) as usize;
        self.locked_idx = Some(next);
        self.hover_idx = None;
        true
    }

    pub fn hit_test(&self, x: i32, y: i32) -> DetailHit {
        for z in self.hit_zones.iter().rev() {
            if z.rect.contains(x, y) {
                return z.hit.clone();
            }
        }
        DetailHit::None
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32, screen_x: i32, screen_y: i32) -> bool {
        if (self.dragging || self.drag_armed) && !self.hwnd.is_null() {
            let dx = screen_x - self.drag_start_screen.0;
            let dy = screen_y - self.drag_start_screen.1;
            let dpi = DpiScale::for_hwnd(self.hwnd);
            if !self.dragging {
                let thresh = dpi.px(4).max(3);
                if dx.abs() < thresh && dy.abs() < thresh {
                    return false;
                }
                self.dragging = true;
            }
            let (vx0, vy0, vx1, vy1) = get_monitor_work_area_for_point(screen_x, screen_y);
            let keep_x = dpi.px(140).max(80);
            let keep_y = dpi.px(48).max(40);
            let hi_x = vx1 - keep_x;
            let lo_x = (vx0 - self.last_width + keep_x).min(hi_x);
            let hi_y = vy1 - keep_y;
            let lo_y = vy0.min(hi_y);
            let nx = (self.drag_win_start.0 + dx).clamp(lo_x, hi_x);
            let ny = (self.drag_win_start.1 + dy).clamp(lo_y, hi_y);
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    std::ptr::null_mut(),
                    nx,
                    ny,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
            return false;
        }
        let mut changed = false;
        let hit = self.hit_test(x, y);
        if hit != self.hover_hit {
            self.hover_hit = hit;
            changed = true;
        }
        let chart_idx = self.chart_geom.index_from_x(x, y);
        if chart_idx != self.hover_idx {
            self.hover_idx = chart_idx;
            changed = true;
        }
        changed
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, screen_x: i32, screen_y: i32) -> bool {
        let hit = self.hit_test(x, y);
        self.pressed_hit = hit.clone();
        if hit == DetailHit::HeaderDrag && !self.hwnd.is_null() {
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe {
                GetWindowRect(self.hwnd, &mut rc);
            }
            self.drag_armed = true;
            self.dragging = false;
            self.drag_start_screen = (screen_x, screen_y);
            self.drag_win_start = (rc.left, rc.top);
            return true;
        }
        if let Some(idx) = self.chart_geom.index_from_x(x, y) {
            if self.locked_idx == Some(idx) {
                self.locked_idx = None;
            } else {
                self.locked_idx = Some(idx);
            }
            return true;
        }
        hit != DetailHit::None
    }

    pub fn on_mouse_up(
        &mut self,
        x: i32,
        y: i32,
        state: &SharedUiState,
    ) -> (Option<UiAction>, bool) {
        let was_dragging = self.dragging;
        self.dragging = false;
        self.drag_armed = false;
        let down_hit = std::mem::replace(&mut self.pressed_hit, DetailHit::None);
        if was_dragging {
            return (None, false);
        }
        let hit = self.hit_test(x, y);
        if hit == DetailHit::None || hit != down_hit {
            return (None, false);
        }
        match hit {
            DetailHit::CloseBtn | DetailHit::BtnCloseBottom => {
                self.release_resources();
                (None, true)
            }
            DetailHit::RangeTab(mode) => {
                if self.range_mode != mode {
                    self.range_mode = mode;
                    self.hover_idx = None;
                    self.locked_idx = None;
                    return (None, true);
                }
                (None, false)
            }
            DetailHit::BtnPin => {
                let target = if state.pinned_conv_id.as_deref() == Some(self.conv_id.as_str()) {
                    None
                } else {
                    Some(self.conv_id.clone())
                };
                (Some(UiAction::PinConversation(target)), true)
            }
            DetailHit::BtnCopyReport => {
                if let Some(rep) = state.detail_reports.get(&self.conv_id) {
                    let txt = format_detail_text_report(rep);
                    copy_text_to_clipboard(self.hwnd, &txt);
                    self.copy_feedback_ticks = 3;
                    return (None, true);
                }
                (None, false)
            }
            DetailHit::BtnRefresh => (Some(UiAction::RefreshDetail(self.conv_id.clone())), false),
            _ => (None, false),
        }
    }

    pub fn render(&mut self, dpi: DpiScale, state: &SharedUiState) -> (i32, i32) {
        // Bound window dimensions to the host monitor's work area so 175%-250% DPI on 1080p
        // NEVER pushes the inspector strip & bottom 4 buttons off-screen!
        let (wx0, wy0, wx1, wy1) = if !self.hwnd.is_null() {
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            if unsafe { GetWindowRect(self.hwnd, &mut rc) } != 0 {
                get_monitor_work_area_for_point((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2)
            } else {
                get_virtual_screen_bounds()
            }
        } else {
            get_virtual_screen_bounds()
        };
        let work_w = (wx1 - wx0).max(640);
        let work_h = (wy1 - wy0).max(480);
        let w = dpi.px(880).min((work_w - dpi.px(24)).max(dpi.px(580)));
        let h = dpi.px(650).min((work_h - dpi.px(24)).max(dpi.px(460)));
        self.last_width = w;
        self.last_height = h;
        self.canvas.ensure_size(w, h);
        self.hit_zones.clear();

        let t = &state.theme;
        self.canvas.clear(t.window_bg);
        self.canvas.stroke_rect(0, 0, w, h, t.border);

        let pad = dpi.px(14);
        let f_title = self.fonts.get(dpi, false, 102, true);
        let f_bold = self.fonts.get(dpi, false, 88, true);
        let f_reg = self.fonts.get(dpi, false, 84, false);
        let f_small = self.fonts.get(dpi, false, 78, false);
        let f_mono = self.fonts.get(dpi, true, 82, false);
        let f_kpi = self.fonts.get(dpi, true, 128, true);

        let report = state.detail_reports.get(&self.conv_id);
        let mut y = dpi.px(10);

        // Header bar
        let hdr_h = dpi.px(30);
        self.hit_zones.push(DetailHitZone {
            hit: DetailHit::HeaderDrag,
            rect: HitRect::new(pad, y, w - pad * 2, hdr_h),
        });

        let badge_txt = if report.is_some_and(|r| r.is_subagent) {
            "子代理"
        } else {
            "主对话"
        };
        let badge_col = if report.is_some_and(|r| r.is_subagent) {
            t.purple
        } else {
            t.green
        };
        let badge_bg = if report.is_some_and(|r| r.is_subagent) {
            t.purple_bg
        } else {
            t.green_bg
        };
        let bw = dpi.px(52);
        self.canvas.fill_round_rect(pad, y + dpi.px(4), bw, dpi.px(22), dpi.px(5), badge_bg, Some(badge_col));
        self.canvas.draw_text_single(pad + dpi.px(6), y + dpi.px(4), bw - dpi.px(8), dpi.px(22), badge_txt, f_small, badge_col, false);

        let title_str = report
            .map(|r| {
                let mut s = format!("{}  {} · {}", r.title, r.short_id, r.model);
                if r.total_steps > 0 {
                    s.push_str(&format!(" · {}步", r.total_steps));
                }
                s
            })
            .unwrap_or_else(|| format!("正在加载对话详情 {} ...", &self.conv_id.chars().take(6).collect::<String>()));
        self.canvas.draw_text_single(
            pad + bw + dpi.px(8),
            y + dpi.px(2),
            w - dpi.px(380),
            hdr_h,
            &title_str,
            f_title,
            t.text_primary,
            false,
        );

        // Close button + range tabs on right side of header
        let close_w = dpi.px(26);
        let close_rect = HitRect::new(w - pad - close_w, y + dpi.px(3), close_w, dpi.px(24));
        let close_bg = if self.hover_hit == DetailHit::CloseBtn { t.red_bg } else { t.btn_bg };
        let close_fg = if self.hover_hit == DetailHit::CloseBtn { t.red } else { t.text_secondary };
        self.canvas.fill_round_rect(close_rect.x, close_rect.y, close_rect.w, close_rect.h, dpi.px(5), close_bg, Some(t.border_soft));
        self.canvas.draw_text_single(close_rect.x + dpi.px(7), close_rect.y, close_rect.w - dpi.px(10), close_rect.h, "✕", f_bold, close_fg, false);
        self.hit_zones.push(DetailHitZone { hit: DetailHit::CloseBtn, rect: close_rect });

        let tabs: &[(&'static str, &str, i32)] = &[
            ("all", "全部步数", 66),
            ("abnormal", "仅异常", 54),
            ("recent180", "近180步", 60),
            ("recent60", "近60步", 54),
        ];
        let mut rx = close_rect.x - dpi.px(8);
        for &(key, label, lw) in tabs {
            let tw = dpi.px(lw);
            rx -= tw;
            let tr = HitRect::new(rx, y + dpi.px(3), tw, dpi.px(24));
            let active = self.range_mode == key;
            let bg = if active { t.btn_active } else if self.hover_hit == DetailHit::RangeTab(key) { t.btn_hover } else { t.btn_bg };
            let fg = if active { t.cyan } else { t.text_secondary };
            let bc = if active { t.cyan } else { t.border_soft };
            self.canvas.fill_round_rect(tr.x, tr.y, tr.w, tr.h, dpi.px(5), bg, Some(bc));
            self.canvas.draw_text_single(tr.x + dpi.px(6), tr.y, tr.w - dpi.px(8), tr.h, label, f_small, fg, false);
            self.hit_zones.push(DetailHitZone { hit: DetailHit::RangeTab(key), rect: tr });
            rx -= dpi.px(5);
        }

        y += hdr_h + dpi.px(8);

        let Some(rep) = report else {
            self.canvas.fill_round_rect(pad, y, w - pad * 2, dpi.px(120), dpi.px(8), t.card_bg, Some(t.border_soft));
            self.canvas.draw_text_single(pad + dpi.px(16), y + dpi.px(44), w - pad * 2 - dpi.px(32), dpi.px(28), "正在读取该对话完整轨迹与缓存样本，请稍候...", f_reg, t.text_secondary, false);
            return (w, h);
        };

        let pts = self.filtered_points(rep);

        // Compute scoped KPIs over filtered points
        let scope_label = match self.range_mode {
            "recent60" => "近60步",
            "recent180" => "近180步",
            "abnormal" => "异常步",
            _ => "全部",
        };
        let has_pts = !pts.is_empty();
        let last_ctx = pts.last().map(|p| p.total_tokens);
        let last_delta = pts.last().map(|p| p.context_delta).unwrap_or(0);
        let peak_ctx = pts.iter().map(|p| p.total_tokens).max();
        let compacts = pts.iter().filter(|p| p.is_compact).count();

        let hit_n = pts.iter().filter(|p| p.classification == "hit").count();
        let abn_n = pts.iter().filter(|p| p.classification == "abnormal_miss").count();
        let cold_n = pts.iter().filter(|p| p.classification == "expected_cold").count();
        let cacheable_n = hit_n + abn_n;
        // Token-weighted over cacheable steps (same definition as the panel "平均命中").
        let (mut cr_sum, mut tot_sum) = (0i64, 0i64);
        for p in pts.iter().filter(|p| p.classification == "hit" || p.classification == "abnormal_miss") {
            let cr = p.cache_read_tokens.max(0);
            let tot = if p.total_tokens > 0 {
                p.total_tokens
            } else {
                cr.saturating_add(p.input_tokens.max(0))
            };
            cr_sum = cr_sum.saturating_add(cr);
            tot_sum = tot_sum.saturating_add(tot.max(0));
        }
        let hit_pct_opt: Option<f64> = if tot_sum > 0 {
            Some(((cr_sum as f64) / (tot_sum as f64) * 100.0).clamp(0.0, 100.0))
        } else if cacheable_n > 0 {
            Some((hit_n as f64 / cacheable_n as f64) * 100.0)
        } else {
            None
        };

        let mut ttfts: Vec<f64> = pts
            .iter()
            .filter_map(|p| p.ttft_sec.filter(|v| v.is_finite() && *v >= 0.0))
            .collect();
        ttfts.sort_by(|a, b| a.total_cmp(b));
        let ttft_avg = if ttfts.is_empty() {
            None
        } else {
            Some(ttfts.iter().sum::<f64>() / ttfts.len() as f64)
        };
        let ttft_p95 = if ttfts.is_empty() {
            None
        } else {
            let idx = ((ttfts.len() as f64 * 0.95).ceil() as usize).saturating_sub(1).min(ttfts.len() - 1);
            Some(ttfts[idx])
        };
        let ttft_max = ttfts.last().copied();

        let tps_samples: Vec<TpsStepSample> = pts
            .iter()
            .map(|p| TpsStepSample {
                tps: p.tps.filter(|v| v.is_finite() && *v > 0.0),
                streaming_sec: p.streaming_sec.filter(|v| v.is_finite() && *v >= 0.0),
                output_tokens: p.output_tokens,
            })
            .collect();
        let tps_stats = compute_scope_avg_tps(&tps_samples, 0.0);
        drop(tps_samples);
        let tps_avg = tps_stats.value;

        // 4 KPI Cards Row
        let kpi_h = dpi.px(74);
        let kpi_gap = dpi.px(8);
        let kpi_w = (w - pad * 2 - kpi_gap * 3) / 4;

        let draw_kpi = |canvas: &mut DibCanvas, kx: i32, label: &str, big: &str, big_col: Rgb, sub: &str, sub_col: Rgb| {
            canvas.fill_round_rect(kx, y, kpi_w, kpi_h, dpi.px(6), t.card_bg, Some(t.border_soft));
            canvas.draw_text_single(kx + dpi.px(10), y + dpi.px(6), kpi_w - dpi.px(16), dpi.px(16), label, f_small, t.text_muted, false);
            canvas.draw_text_single(kx + dpi.px(10), y + dpi.px(24), kpi_w - dpi.px(16), dpi.px(26), big, f_kpi, big_col, false);
            canvas.draw_text_single(kx + dpi.px(10), y + dpi.px(52), kpi_w - dpi.px(16), dpi.px(16), sub, f_small, sub_col, false);
        };

        let (ctx_big, ctx_col, ctx_sub) = if has_pts {
            (
                format!("{} ({})", format_tokens(last_ctx.unwrap_or(0)), format_delta_tokens(last_delta)),
                t.cyan,
                format!("峰值 {} · 压缩 {}", format_tokens(peak_ctx.unwrap_or(0)), compacts),
            )
        } else {
            ("—".to_string(), t.text_muted, "当前筛选范围无样本".to_string())
        };
        draw_kpi(&mut self.canvas, pad, &format!("请求体规模 ({scope_label})"), &ctx_big, ctx_col, &ctx_sub, t.text_secondary);

        let (cache_big, cache_col) = match hit_pct_opt {
            Some(hp) => (
                format!("{hp:.1}%"),
                if abn_n > 0 && hp < 70.0 {
                    t.red
                } else if abn_n > 0 {
                    t.orange
                } else {
                    t.green
                },
            ),
            None if cold_n > 0 => ("冷启".to_string(), t.orange),
            None => ("—".to_string(), t.text_muted),
        };
        let cache_sub = format!("中{hit_n} 异{abn_n} 冷{cold_n}");
        draw_kpi(&mut self.canvas, pad + (kpi_w + kpi_gap), &format!("{scope_label}平均命中"), &cache_big, cache_col, &cache_sub, if abn_n > 0 { t.red } else { t.text_secondary });

        let ttft_big = ttft_avg.map(|v| format!("均 {v:.1}s")).unwrap_or_else(|| "—".into());
        let ttft_col = match ttft_avg {
            Some(v) if v >= 45.0 => t.orange,
            Some(v) if v >= 15.0 => t.cyan,
            Some(_) => t.green,
            None => t.text_muted,
        };
        let ttft_sub = match (ttft_p95, ttft_max) {
            (Some(p), Some(m)) => format!("P95 {p:.1}s · 峰 {m:.1}s"),
            _ => "暂无延迟样本".to_string(),
        };
        draw_kpi(&mut self.canvas, pad + (kpi_w + kpi_gap) * 2, &format!("首字延迟 TTFT ({scope_label})"), &ttft_big, ttft_col, &ttft_sub, t.text_secondary);

        let tps_big = tps_avg.map(|v| format!("均 {v:.0} t/s")).unwrap_or_else(|| "—".into());
        let fresh_sub = if let Some(sec) = rep.freshness_remaining_sec {
            format!("保鲜剩 {}", format_countdown(Some(sec)))
        } else if !rep.freshness_invalid_reason.is_empty() {
            format!("保鲜失效({})", rep.freshness_invalid_reason)
        } else {
            "保鲜空闲".to_string()
        };
        let fresh_col = if rep.freshness_remaining_sec.is_some() { t.green } else if !rep.freshness_invalid_reason.is_empty() { t.orange } else { t.text_muted };
        draw_kpi(&mut self.canvas, pad + (kpi_w + kpi_gap) * 3, &format!("平均速度 / 保鲜 ({scope_label})"), &tps_big, t.text_primary, &fresh_sub, fresh_col);

        y += kpi_h + dpi.px(10);

        // 3 Synchronized Charts
        let active_idx = self.active_point_index(pts.len());
        let chart_gap = dpi.px(8);
        let footer_h = dpi.px(92);
        let avail_chart_h = (h - y - footer_h - dpi.px(12)).max(dpi.px(180));
        let h_each = (avail_chart_h - chart_gap * 2) / 3;
        self.chart_geom = draw_three_charts(
            &mut self.canvas,
            &mut self.fonts,
            dpi,
            t,
            &pts,
            &rep.account_switch_timestamps,
            pad,
            y,
            w - pad * 2,
            h_each,
            chart_gap,
            active_idx,
        );

        y += h_each * 3 + chart_gap * 2 + dpi.px(8);

        // Inspector Strip for active/latest point
        let insp_h = dpi.px(44);
        self.canvas.fill_round_rect(pad, y, w - pad * 2, insp_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        if let Some(pt) = active_idx.and_then(|i| pts.get(i).copied()).or_else(|| pts.last().copied()) {
            let prefix = if self.hover_idx.is_some() {
                "悬停"
            } else if self.locked_idx.is_some() {
                "锁定"
            } else {
                "最新"
            };
            let ts_s = Local
                .timestamp_opt(pt.timestamp as i64, 0)
                .single()
                .map(|dt| dt.format("%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            let badge = if pt.classification == "hit" {
                "命中".to_string()
            } else {
                cold_short_badge(&pt.reason)
                    .unwrap_or_else(|| cache_reason_cn(&pt.reason))
                    .to_string()
            };
            let ttft_s = pt.ttft_sec.map(|v| format!("首字 {v:.1}s")).unwrap_or_else(|| "首字 —".into());
            let tps_s = pt.tps.map(|v| format!("{v:.0} t/s")).unwrap_or_else(|| "—".into());
            let line1 = format!(
                "{prefix} #{} {ts_s}  [{}]  上下文 {} ({})  |  缓存 {:.1}% [{}]  |  {ttft_s}  |  {tps_s}",
                pt.step_index,
                pt.model,
                format_tokens(pt.total_tokens),
                format_delta_tokens(pt.context_delta),
                pt.hit_rate,
                badge
            );
            let mut line2 = format!(
                "构成: 缓存命中 {} · 新输入 {} · 输出 {}",
                format_tokens(pt.cache_read_tokens),
                format_tokens(pt.input_tokens),
                format_tokens(pt.output_tokens)
            );
            if pt.active_media_count > 0 {
                let tag = format_media_tag(
                    pt.active_media_count,
                    pt.active_media_images,
                    pt.active_media_videos,
                    pt.active_media_audios,
                    pt.active_media_docs,
                    pt.active_media_bytes,
                );
                line2.push_str(&format!(" · 多模态 {tag}"));
            }
            let c1 = if pt.classification == "abnormal_miss" { t.red } else if pt.classification == "expected_cold" { t.orange } else { t.green };
            self.canvas.draw_text_single(pad + dpi.px(10), y + dpi.px(4), w - pad * 2 - dpi.px(20), dpi.px(18), &line1, f_mono, c1, false);
            self.canvas.draw_text_single(pad + dpi.px(10), y + dpi.px(23), w - pad * 2 - dpi.px(20), dpi.px(16), &line2, f_small, t.text_secondary, false);
        } else {
            self.canvas.draw_text_single(pad + dpi.px(10), y + dpi.px(13), w - pad * 2 - dpi.px(20), dpi.px(18), "暂无步骤详情（左右方向键可逐格巡检）", f_small, t.text_muted, false);
        }

        y += insp_h + dpi.px(8);

        // Bottom 4 Action Buttons
        let btn_h = dpi.px(28);
        let btn_gap = dpi.px(10);
        let btn_w = (w - pad * 2 - btn_gap * 3) / 4;
        let is_pinned = state.pinned_conv_id.as_deref() == Some(self.conv_id.as_str());
        let copy_lbl = if self.copy_feedback_ticks > 0 { "已复制长线详报 ✓" } else { "复制长线详报" };
        let actions = [
            (DetailHit::BtnPin, if is_pinned { "取消面板聚焦" } else { "聚焦到主面板" }, is_pinned),
            (DetailHit::BtnCopyReport, copy_lbl, self.copy_feedback_ticks > 0),
            (DetailHit::BtnRefresh, "刷新数据", false),
            (DetailHit::BtnCloseBottom, "关闭窗口", false),
        ];
        for (i, (hit, lbl, accent)) in actions.into_iter().enumerate() {
            let bx = pad + (btn_w + btn_gap) * i as i32;
            let br = HitRect::new(bx, y, btn_w, btn_h);
            let hovered = self.hover_hit == hit;
            let bg = if accent { t.green_bg } else if hovered { t.btn_hover } else { t.btn_bg };
            let fg = if accent { t.green } else { t.btn_text };
            let bc = if accent { t.green } else { t.border_soft };
            self.canvas.fill_round_rect(br.x, br.y, br.w, br.h, dpi.px(6), bg, Some(bc));
            self.canvas.draw_text_single(br.x + dpi.px(10), br.y, br.w - dpi.px(20), br.h, lbl, f_bold, fg, false);
            self.hit_zones.push(DetailHitZone { hit, rect: br });
        }

        (w, h)
    }
}
