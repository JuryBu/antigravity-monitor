//! Synchronized 3-chart software renderer for `detail_window`:
//! 1. Context growth curve (cyan line + purple compact / orange revert / blue account-switch markers)
//! 2. TTFT bar chart (green <15s, cyan <45s, orange <90s, red >=90s + 45s dashed reference + long-tail clamp)
//! 3. Cache hit trajectory (green hit, purple compact, orange expected cold, red abnormal miss)
//! Supports full DPI scaling, high-density extremum bucketing (no buried red anomalies),
//! hover crosshair, click lock, and left/right keyboard stepping.

use crate::canvas::{DibCanvas, DpiScale, FontCache, HitRect};
use crate::themes::{Rgb, ThemePalette};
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
    /// When dense bucketing is active (`n > plot_w`), maps each pixel bucket to its most salient point index.
    pub bucket_to_point: Vec<usize>,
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
            bucket_to_point: Vec::new(),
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
        let b_idx = ((rel * self.bucket_count as f64).floor() as usize).min(self.bucket_count - 1);
        if let Some(&pt_idx) = self.bucket_to_point.get(b_idx) {
            Some(pt_idx)
        } else {
            Some(b_idx)
        }
    }
}

fn cache_tier_rank(tier: &str) -> u8 {
    match tier {
        "red" => 3,
        "purple" => 2,
        "orange" => 1,
        _ => 0,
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

    let scale_f = (dpi.dpi as f32 / 96.0).max(1.0);
    let pad_l = dpi.px(52);
    let pad_r = dpi.px(12);
    let hdr_h = dpi.px(20);
    let foot_h = dpi.px(18);
    let lbl_h = dpi.px(15);
    let pad_4 = dpi.px(4);
    let plot_x = x + pad_l;
    let plot_w = (w - pad_l - pad_r).max(40);
    let plot_h = (h_each - hdr_h - foot_h - dpi.px(6)).max(24);

    let y1 = y;
    let y2 = y1 + h_each + gap;
    let y3 = y2 + h_each + gap;

    // Exact inner plot rects so hovering Y-axis ticks or card titles never locks point 0 / N-1
    let mut geom = ChartPlotGeometry {
        plot_x,
        plot_w,
        chart1_rect: HitRect::new(plot_x, y1 + hdr_h, plot_w, plot_h),
        chart2_rect: HitRect::new(plot_x, y2 + hdr_h, plot_w, plot_h),
        chart3_rect: HitRect::new(plot_x, y3 + hdr_h, plot_w, plot_h),
        bucket_count: points.len(),
        bucket_to_point: Vec::new(),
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
        canvas.draw_text_single(
            plot_x + dpi.px(12),
            y1 + hdr_h + dpi.px(12),
            plot_w - dpi.px(24),
            dpi.px(20),
            "当前范围暂无步骤样本",
            f_small,
            t.text_muted,
            false,
        );
        return geom;
    }

    let n = points.len();
    let max_buckets = (plot_w as usize).max(1);
    let dense_mode = n > max_buckets;
    let b_cnt = if dense_mode { max_buckets } else { n };
    geom.bucket_count = b_cnt;

    // Distinct blue for account switch markers (visibly distinct from cyan context curve)
    let switch_blue = if t.is_light {
        Rgb::new(37, 99, 235)
    } else {
        Rgb::new(96, 165, 250)
    };

    let x_for_bucket = |bi: usize| -> f32 {
        if b_cnt <= 1 {
            plot_x as f32 + plot_w as f32 * 0.5
        } else {
            plot_x as f32 + ((bi as f32 + 0.5) / b_cnt as f32) * plot_w as f32
        }
    };
    let bar_w = if dense_mode {
        1
    } else {
        ((plot_w as f32 / n as f32) * 0.72)
            .clamp(dpi.px(2).max(1) as f32, dpi.px(14).max(2) as f32) as i32
    };

    // 1. Context Growth Curve
    let max_ctx = points
        .iter()
        .map(|p| p.total_tokens.max(0))
        .max()
        .unwrap_or(100_000)
        .max(32_000);
    let p1_top = y1 + hdr_h;
    canvas.draw_text_single(x + pad_4, p1_top, pad_l - pad_4 * 2, lbl_h, &format_tokens(max_ctx), f_mono, t.text_muted, true);
    canvas.draw_text_single(x + pad_4, p1_top + plot_h / 2 - lbl_h / 2, pad_l - pad_4 * 2, lbl_h, &format_tokens(max_ctx / 2), f_mono, t.text_muted, true);
    canvas.draw_text_single(x + pad_4, p1_top + plot_h - lbl_h, pad_l - pad_4 * 2, lbl_h, "0", f_mono, t.text_muted, true);

    // 2. TTFT scale (filter out non-finite / negative values!)
    let raw_max_ttft = points
        .iter()
        .filter_map(|p| p.ttft_sec.filter(|v| v.is_finite() && *v >= 0.0))
        .fold(0.0_f64, f64::max);
    let max_ttft = raw_max_ttft.clamp(30.0, 120.0);
    let p2_top = y2 + hdr_h;
    canvas.draw_text_single(x + pad_4, p2_top, pad_l - pad_4 * 2, lbl_h, &format!("{max_ttft:.0}s"), f_mono, t.text_muted, true);
    canvas.draw_text_single(x + pad_4, p2_top + plot_h - lbl_h, pad_l - pad_4 * 2, lbl_h, "0s", f_mono, t.text_muted, true);
    if max_ttft >= 45.0 {
        let ref_y = p2_top as f32 + plot_h as f32 * (1.0 - (45.0 / max_ttft) as f32);
        canvas.draw_line(plot_x as f32, ref_y, (plot_x + plot_w) as f32, ref_y, t.orange, 1.0 * scale_f, true);
        // Only draw "45s" tick text when it won't collide with the top peak tick label
        let lbl_y = ref_y as i32 - lbl_h / 2;
        if lbl_y >= p2_top + lbl_h + dpi.px(2) && lbl_y + lbl_h <= p2_top + plot_h - lbl_h {
            canvas.draw_text_single(x + pad_4, lbl_y, pad_l - pad_4 * 2, lbl_h, "45s", f_mono, t.orange, true);
        }
    }

    // 3. Cache Hit Y-axis
    let p3_top = y3 + hdr_h;
    canvas.draw_text_single(x + pad_4, p3_top, pad_l - pad_4 * 2, lbl_h, "100%", f_mono, t.text_muted, true);
    canvas.draw_text_single(x + pad_4, p3_top + plot_h / 2 - lbl_h / 2, pad_l - pad_4 * 2, lbl_h, "50%", f_mono, t.text_muted, true);
    canvas.draw_text_single(x + pad_4, p3_top + plot_h - lbl_h, pad_l - pad_4 * 2, lbl_h, "0%", f_mono, t.text_muted, true);

    let mut switch_drawn_cols: Vec<i32> = Vec::new();
    let mut prev_pt: Option<(f32, f32)> = None;
    if dense_mode {
        geom.bucket_to_point = Vec::with_capacity(b_cnt);
    }

    for bi in 0..b_cnt {
        let (s_idx, e_excl) = if dense_mode {
            ((bi * n) / b_cnt, (((bi + 1) * n) / b_cnt).max((bi * n) / b_cnt + 1).min(n))
        } else {
            (bi, bi + 1)
        };
        let px = x_for_bucket(bi);

        // Aggregate extremums across [s_idx, e_excl) so single-step red anomalies are NEVER buried!
        let mut ctx_min = i64::MAX;
        let mut ctx_max = 0i64;
        let mut has_compact = false;
        let mut has_revert = false;
        let mut has_switch = false;
        let mut worst_ttft: Option<f64> = None;
        let mut worst_tier: &str = "green";
        let mut worst_tier_rank: u8 = 0;
        let mut worst_hit_rate: f64 = 100.0;
        let mut salient_idx = e_excl - 1;
        let mut salient_score: i32 = -1;

        for idx in s_idx..e_excl {
            let pt = points[idx];
            let tok = pt.total_tokens.max(0);
            if tok < ctx_min {
                ctx_min = tok;
            }
            if tok > ctx_max {
                ctx_max = tok;
            }
            if pt.is_compact {
                has_compact = true;
            }
            if pt.is_revert {
                has_revert = true;
            }
            if pt.is_account_switch {
                has_switch = true;
            }
            if let Some(tf) = pt.ttft_sec.filter(|v| v.is_finite() && *v >= 0.0) {
                worst_ttft = Some(worst_ttft.map_or(tf, |w| w.max(tf)));
            }
            let tier = resolve_cache_visual_tier(&pt.classification, &pt.reason, pt.is_compact, pt.is_revert);
            let tr = cache_tier_rank(tier);
            let hr = if pt.hit_rate.is_finite() { pt.hit_rate.clamp(0.0, 100.0) } else { 0.0 };
            if tr > worst_tier_rank || (tr == worst_tier_rank && hr < worst_hit_rate) {
                worst_tier = tier;
                worst_tier_rank = tr;
                worst_hit_rate = hr;
            }
            let mut score = (tr as i32) * 100;
            if pt.ttft_sec.is_some_and(|v| v.is_finite() && v >= 90.0) {
                score += 60;
            } else if pt.ttft_sec.is_some_and(|v| v.is_finite() && v >= 45.0) {
                score += 30;
            }
            if score >= salient_score {
                salient_score = score;
                salient_idx = idx;
            }
        }
        if dense_mode {
            geom.bucket_to_point.push(salient_idx);
        }

        // Chart 1 markers (independent offsets so co-occurring events never swallow each other)
        let mut mark_off = 0.0_f32;
        if has_compact {
            canvas.draw_line(px + mark_off, p1_top as f32, px + mark_off, (p1_top + plot_h) as f32, t.purple, 1.0 * scale_f, true);
            mark_off += scale_f;
        }
        if has_revert {
            canvas.draw_line(px + mark_off, p1_top as f32, px + mark_off, (p1_top + plot_h) as f32, t.orange, 1.0 * scale_f, true);
            mark_off += scale_f;
        }
        if has_switch {
            canvas.draw_line(px + mark_off, p1_top as f32, px + mark_off, (p1_top + plot_h) as f32, switch_blue, 1.0 * scale_f, true);
            switch_drawn_cols.push(px.round() as i32);
        }

        // Chart 1 curve (draw min-max vertical span in dense mode so peaks/dips stay crisp)
        let ratio_max = (ctx_max as f32 / max_ctx as f32).clamp(0.0, 1.0);
        let py_max = p1_top as f32 + plot_h as f32 * (1.0 - ratio_max);
        if dense_mode && ctx_min < ctx_max {
            let ratio_min = (ctx_min as f32 / max_ctx as f32).clamp(0.0, 1.0);
            let py_min = p1_top as f32 + plot_h as f32 * (1.0 - ratio_min);
            canvas.draw_line(px, py_max, px, py_min, t.cyan, 1.2 * scale_f, false);
        }
        if let Some((ox, oy)) = prev_pt {
            canvas.draw_line(ox, oy, px, py_max, t.cyan, 1.8 * scale_f, false);
        }
        prev_pt = Some((px, py_max));

        // Chart 2 TTFT bar
        if let Some(tf) = worst_ttft {
            let bx = px as i32 - bar_w / 2;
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
            canvas.fill_rect(bx, p2_top + plot_h - bh, bar_w, bh, col);
        }

        // Chart 3 Cache bar
        let bx = px as i32 - bar_w / 2;
        let col = match worst_tier {
            "red" => t.red,
            "purple" => t.purple,
            "orange" => t.orange,
            _ => t.green,
        };
        let frac = if worst_hit_rate < 1.0 {
            0.14
        } else {
            (worst_hit_rate / 100.0).clamp(0.14, 1.0)
        };
        let bh = (frac * plot_h as f64).round() as i32;
        canvas.fill_rect(bx, p3_top + plot_h - bh, bar_w, bh, col);
    }

    if let Some((lx, ly)) = prev_pt {
        canvas.fill_circle(lx, ly, 3.0 * scale_f, t.cyan);
    }

    // Explicit account switch vertical markers (inclusive bounds, deduped against point markers)
    if let (Some(first), Some(last)) = (points.first(), points.last()) {
        for &sw in account_switches {
            if sw >= first.timestamp && sw <= last.timestamp {
                if let Some(pos) = points.iter().position(|p| p.timestamp >= sw) {
                    let bi = if dense_mode {
                        ((pos * b_cnt) / n).min(b_cnt - 1)
                    } else {
                        pos
                    };
                    let sx = x_for_bucket(bi);
                    let col_i = sx.round() as i32;
                    if !switch_drawn_cols.iter().any(|&c| (c - col_i).abs() <= 1) {
                        canvas.draw_line(sx, p1_top as f32, sx, (p1_top + plot_h) as f32, switch_blue, 1.0 * scale_f, true);
                        switch_drawn_cols.push(col_i);
                    }
                }
            }
        }
    }

    // X-axis labels (deduped for n == 1 / n == 2, centered middle label for n >= 3)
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
        let fy = cy + hdr_h + plot_h + dpi.px(2);
        if n == 1 {
            canvas.draw_text_centered(plot_x, fy, plot_w, foot_h, &s_lbl, f_mono, t.text_muted);
        } else if n == 2 {
            canvas.draw_text_single(plot_x, fy, plot_w / 2, foot_h, &s_lbl, f_mono, t.text_muted, false);
            canvas.draw_text_single(plot_x + plot_w / 2, fy, plot_w / 2, foot_h, &e_lbl, f_mono, t.text_muted, true);
        } else {
            canvas.draw_text_single(plot_x, fy, plot_w / 3, foot_h, &s_lbl, f_mono, t.text_muted, false);
            canvas.draw_text_centered(plot_x + plot_w / 3, fy, plot_w / 3, foot_h, &m_lbl, f_mono, t.text_muted);
            canvas.draw_text_single(plot_x + (plot_w * 2) / 3, fy, plot_w / 3, foot_h, &e_lbl, f_mono, t.text_muted, true);
        }
    }

    // Synchronized crosshair across all 3 charts
    if let Some(ai) = active_idx.filter(|&i| i < n) {
        let bi = if dense_mode {
            ((ai * b_cnt) / n).min(b_cnt - 1)
        } else {
            ai
        };
        let ax = x_for_bucket(bi);
        for &ptop in &[p1_top, p2_top, p3_top] {
            canvas.draw_line(ax, ptop as f32, ax, (ptop + plot_h) as f32, t.text_primary, 1.0 * scale_f, false);
        }
    }

    geom
}
