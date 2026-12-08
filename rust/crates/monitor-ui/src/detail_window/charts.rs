//! Synchronized 3-chart software renderer for `detail_window`:
//! 1. Context growth curve (cyan line + purple compact / orange revert / blue account-switch markers)
//! 2. TTFT bar chart (green <15s, cyan <45s, orange <90s, red >=90s + 45s dashed reference + long-tail clamp)
//! 3. Cache hit trajectory (green hit, purple compact, orange expected cold, red abnormal miss)
//! Supports hover crosshair, click lock, and left/right keyboard stepping.

use crate::canvas::{DibCanvas, DpiScale, FontCache, HitRect};
use crate::themes::ThemePalette;
use chrono::{Local, TimeZone};
use monitor_core::formatting::{format_tokens, resolve_cache_visual_tier};
use monitor_core::models::DetailPoint;

pub struct ChartPlotGeometry {
    pub plot_x: i32,
    pub plot_w: i32,
    pub chart1_rect: HitRect,
    pub chart2_rect: HitRect,
    pub chart3_rect: HitRect,
    pub bucket_count: usize,
}

impl Default for ChartPlotGeometry {
    fn default() -> Self {
        Self {
            plot_x: 0,
            plot_w: 1,
            chart1_rect: HitRect::new(0, 0, 0, 0),
            chart2_rect: HitRect::new(0, 0, 0, 0),
            chart3_rect: HitRect::new(0, 0, 0, 0),
            bucket_count: 0,
        }
    }
}

impl ChartPlotGeometry {
    pub fn index_from_x(&self, x: i32, y: i32) -> Option<usize> {
        if self.bucket_count == 0 || self.plot_w <= 4 {
            return None;
        }
        let in_chart = self.chart1_rect.contains(x, y)
            || self.chart2_rect.contains(x, y)
            || self.chart3_rect.contains(x, y);
        if !in_chart {
            return None;
        }
        let rel = ((x - self.plot_x) as f64 / (self.plot_w as f64)).clamp(0.0, 0.9999);
        Some(((rel * self.bucket_count as f64).floor() as usize).min(self.bucket_count - 1))
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_three_charts(
    canvas: &mut DibCanvas,
    fonts: &mut FontCache,
    dpi: DpiScale,
    t: &ThemePalette,
    points: &[&DetailPoint],
    account_switches: &[f64],
    x: i32,
    y: i32,
    w: i32,
    h_each: i32,
    gap: i32,
    active_idx: Option<usize>,
) -> ChartPlotGeometry {
    let f_bold = fonts.get(dpi, false, 86, true);
    let f_small = fonts.get(dpi, false, 78, false);
    let f_mono = fonts.get(dpi, true, 78, false);

    let pad_l = dpi.px(48);
    let pad_r = dpi.px(12);
    let hdr_h = dpi.px(20);
    let foot_h = dpi.px(18);
    let plot_x = x + pad_l;
    let plot_w = (w - pad_l - pad_r).max(40);
    let plot_h = (h_each - hdr_h - foot_h - dpi.px(6)).max(24);

    let y1 = y;
    let y2 = y1 + h_each + gap;
    let y3 = y2 + h_each + gap;

    let geom = ChartPlotGeometry {
        plot_x,
        plot_w,
        chart1_rect: HitRect::new(x, y1, w, h_each),
        chart2_rect: HitRect::new(x, y2, w, h_each),
        chart3_rect: HitRect::new(x, y3, w, h_each),
        bucket_count: points.len(),
    };

    // Draw 3 card containers
    let titles = [
        (y1, "请求体 / 上下文增长曲线", "青线=上下文 · 紫虚=压缩 · 橙虚=回溯 · 蓝虚=换号"),
        (y2, "首字延迟 TTFT 趋势", "绿<15s · 青<45s · 橙<90s · 红≥90s"),
        (y3, "缓存命中率长线轨迹", "绿命中 · 紫压缩重热 · 橙正常冷启 · 红异常掉缓存"),
    ];
    for &(cy, title, legend) in &titles {
        canvas.fill_round_rect(x, cy, w, h_each, dpi.px(6), t.card_bg, Some(t.border_soft));
        canvas.draw_text_single(x + dpi.px(10), cy + dpi.px(2), w / 2, hdr_h, title, f_bold, t.text_primary, false);
        canvas.draw_text_single(x + w / 2, cy + dpi.px(2), w / 2 - dpi.px(10), hdr_h, legend, f_small, t.text_muted, true);
        let py = cy + hdr_h;
        canvas.fill_rect(plot_x, py, plot_w, plot_h, t.card_alt_bg);
        canvas.fill_rect(plot_x, py + plot_h / 2, plot_w, 1, t.divider);
    }

    if points.is_empty() {
        canvas.draw_text_single(plot_x + 12, y1 + hdr_h + 12, plot_w - 24, 20, "当前范围暂无步骤样本", f_small, t.text_muted, false);
        return geom;
    }

    let n = points.len();
    let x_for = |i: usize| -> f32 {
        if n <= 1 {
            plot_x as f32 + plot_w as f32 * 0.5
        } else {
            plot_x as f32 + ((i as f32 + 0.5) / n as f32) * plot_w as f32
        }
    };
    let bar_w = ((plot_w as f32 / n as f32) * 0.72).clamp(2.0, 14.0) as i32;

    // 1. Context Growth Curve
    let max_ctx = points
        .iter()
        .map(|p| p.total_tokens)
        .max()
        .unwrap_or(100_000)
        .max(32_000);
    let p1_top = y1 + hdr_h;
    canvas.draw_text_single(x + 4, p1_top, pad_l - 8, 14, &format_tokens(max_ctx), f_mono, t.text_muted, true);
    canvas.draw_text_single(x + 4, p1_top + plot_h / 2 - 7, pad_l - 8, 14, &format_tokens(max_ctx / 2), f_mono, t.text_muted, true);
    canvas.draw_text_single(x + 4, p1_top + plot_h - 14, pad_l - 8, 14, "0", f_mono, t.text_muted, true);

    let mut prev_pt: Option<(f32, f32)> = None;
    for (i, pt) in points.iter().enumerate() {
        let px = x_for(i);
        let ratio = (pt.total_tokens as f32 / max_ctx as f32).clamp(0.0, 1.0);
        let py = p1_top as f32 + plot_h as f32 * (1.0 - ratio);
        if pt.is_compact {
            canvas.draw_line(px, p1_top as f32, px, (p1_top + plot_h) as f32, t.purple, 1.0, true);
        } else if pt.is_revert {
            canvas.draw_line(px, p1_top as f32, px, (p1_top + plot_h) as f32, t.orange, 1.0, true);
        } else if pt.is_account_switch {
            canvas.draw_line(px, p1_top as f32, px, (p1_top + plot_h) as f32, t.cyan, 1.0, true);
        }
        if let Some((ox, oy)) = prev_pt {
            canvas.draw_line(ox, oy, px, py, t.cyan, 1.8, false);
        }
        prev_pt = Some((px, py));
    }
    if let Some((lx, ly)) = prev_pt {
        canvas.fill_circle(lx, ly, 3.0, t.cyan);
    }

    // Also render explicit account switch vertical markers
    if let (Some(first), Some(last)) = (points.first(), points.last()) {
        for &sw in account_switches {
            if sw > first.timestamp && sw < last.timestamp {
                if let Some(pos) = points.iter().position(|p| p.timestamp >= sw) {
                    let sx = x_for(pos);
                    canvas.draw_line(sx, p1_top as f32, sx, (p1_top + plot_h) as f32, t.cyan, 1.0, true);
                }
            }
        }
    }

    // 2. TTFT Bar Chart (with long-tail clamp at 120s so spikes don't crush normal bars)
    let raw_max_ttft = points
        .iter()
        .filter_map(|p| p.ttft_sec)
        .fold(0.0_f64, f64::max);
    let max_ttft = raw_max_ttft.clamp(30.0, 120.0);
    let p2_top = y2 + hdr_h;
    canvas.draw_text_single(x + 4, p2_top, pad_l - 8, 14, &format!("{max_ttft:.0}s"), f_mono, t.text_muted, true);
    canvas.draw_text_single(x + 4, p2_top + plot_h - 14, pad_l - 8, 14, "0s", f_mono, t.text_muted, true);
    if max_ttft >= 45.0 {
        let ref_y = p2_top as f32 + plot_h as f32 * (1.0 - (45.0 / max_ttft) as f32);
        canvas.draw_line(plot_x as f32, ref_y, (plot_x + plot_w) as f32, ref_y, t.orange, 1.0, true);
        canvas.draw_text_single(x + 4, ref_y as i32 - 7, pad_l - 8, 14, "45s", f_mono, t.orange, true);
    }
    for (i, pt) in points.iter().enumerate() {
        if let Some(tf) = pt.ttft_sec {
            let px = x_for(i) as i32 - bar_w / 2;
            let bh = (((tf / max_ttft).clamp(0.05, 1.0)) * (plot_h as f64)).round() as i32;
            let col = if tf >= 90.0 {
                t.red
            } else if tf >= 45.0 {
                t.orange
            } else if tf >= 15.0 {
                t.cyan
            } else {
                t.green
            };
            canvas.fill_rect(px, p2_top + plot_h - bh, bar_w, bh, col);
        }
    }

    // 3. Cache Hit Trajectory
    let p3_top = y3 + hdr_h;
    canvas.draw_text_single(x + 4, p3_top, pad_l - 8, 14, "100%", f_mono, t.text_muted, true);
    canvas.draw_text_single(x + 4, p3_top + plot_h / 2 - 7, pad_l - 8, 14, "50%", f_mono, t.text_muted, true);
    canvas.draw_text_single(x + 4, p3_top + plot_h - 14, pad_l - 8, 14, "0%", f_mono, t.text_muted, true);
    for (i, pt) in points.iter().enumerate() {
        let px = x_for(i) as i32 - bar_w / 2;
        let tier = resolve_cache_visual_tier(&pt.classification, &pt.reason, pt.is_compact, pt.is_revert);
        let col = match tier {
            "red" => t.red,
            "purple" => t.purple,
            "orange" => t.orange,
            _ => t.green,
        };
        let frac = if pt.hit_rate < 1.0 { 0.14 } else { (pt.hit_rate / 100.0).clamp(0.14, 1.0) };
        let bh = (frac * plot_h as f64).round() as i32;
        canvas.fill_rect(px, p3_top + plot_h - bh, bar_w, bh, col);
    }

    // X-axis labels (start, mid, end) on each chart
    let fmt_pt_axis = |p: &DetailPoint| -> String {
        let hm = Local
            .timestamp_opt(p.timestamp as i64, 0)
            .single()
            .map(|dt| dt.format("%m-%d %H:%M").to_string())
            .unwrap_or_default();
        format!("#{} {hm}", p.step_index)
    };
    let s_lbl = fmt_pt_axis(points[0]);
    let m_lbl = fmt_pt_axis(points[n / 2]);
    let e_lbl = fmt_pt_axis(points[n - 1]);
    for &cy in &[y1, y2, y3] {
        let fy = cy + hdr_h + plot_h + 2;
        canvas.draw_text_single(plot_x, fy, plot_w / 3, foot_h, &s_lbl, f_mono, t.text_muted, false);
        canvas.draw_text_single(plot_x + plot_w / 3, fy, plot_w / 3, foot_h, &m_lbl, f_mono, t.text_muted, false);
        canvas.draw_text_single(plot_x + (plot_w * 2) / 3, fy, plot_w / 3, foot_h, &e_lbl, f_mono, t.text_muted, true);
    }

    // Synchronized crosshair across all 3 charts
    if let Some(ai) = active_idx.filter(|&i| i < n) {
        let ax = x_for(ai);
        for &ptop in &[p1_top, p2_top, p3_top] {
            canvas.draw_line(ax, ptop as f32, ax, (ptop + plot_h) as f32, t.text_primary, 1.0, false);
        }
    }

    geom
}
