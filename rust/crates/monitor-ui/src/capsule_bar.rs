//! Single-HWND zero-child collapsed capsule bar with 1:1 visual parity, native zero-lag
//! `SetCapture` + `SetWindowPos` dragging (zero white proxy, zero double cursor, zero flash),
//! dynamic width auto-sizing, 4-segment visibility toggles, and per-segment tooltip hit areas.

use crate::app_state::{SharedUiState, UiAction};
use crate::canvas::{DibCanvas, DpiScale, FontCache, HitRect};
use crate::themes::{compute_steps_color, Rgb, ThemePalette};
use crate::tooltip_text::{
    build_account_tooltip, build_cache_tooltip, build_freshness_tooltip, build_slots_tooltip,
    build_speed_tooltip, build_status_tooltip, build_steps_tooltip, TipLines,
};
use crate::topmost::get_virtual_screen_bounds;
use monitor_core::constants::{cold_short_badge, history_range_labels};
use monitor_core::formatting::{
    format_freshness_status, is_severe_freshness_invalid, resolve_cache_visual_tier,
};
use monitor_core::models::MonitorSnapshot;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapsuleHitKind {
    None,
    Status,
    Cache,
    Tps,
    Freshness,
    Account,
    Steps,
    Slots,
    UpdateBadge,
    ToggleExpandBtn,
    MinimizeBtn,
}

#[derive(Debug, Clone)]
pub struct CapsuleHitZone {
    pub kind: CapsuleHitKind,
    pub rect: HitRect,
}

pub struct CapsuleDragState {
    pub mouse_down: bool,
    pub dragging: bool,
    pub start_screen_x: i32,
    pub start_screen_y: i32,
    pub win_start_x: i32,
    pub win_start_y: i32,
    pub last_x: i32,
    pub last_y: i32,
    pub hit_on_down: CapsuleHitKind,
}

impl Default for CapsuleDragState {
    fn default() -> Self {
        Self {
            mouse_down: false,
            dragging: false,
            start_screen_x: 0,
            start_screen_y: 0,
            win_start_x: 0,
            win_start_y: 0,
            last_x: 0,
            last_y: 0,
            hit_on_down: CapsuleHitKind::None,
        }
    }
}

pub struct CapsuleBarView {
    pub canvas: DibCanvas,
    pub fonts: FontCache,
    pub hit_zones: Vec<CapsuleHitZone>,
    pub hover_kind: CapsuleHitKind,
    pub drag: CapsuleDragState,
    pub last_width: i32,
    pub last_height: i32,
}

impl Default for CapsuleBarView {
    fn default() -> Self {
        Self {
            canvas: DibCanvas::default(),
            fonts: FontCache::default(),
            hit_zones: Vec::new(),
            hover_kind: CapsuleHitKind::None,
            drag: CapsuleDragState::default(),
            last_width: 0,
            last_height: 0,
        }
    }
}

struct BarSegment {
    kind: CapsuleHitKind,
    text: String,
    color: Rgb,
    bold: bool,
    mono: bool,
    prefix_label: Option<&'static str>,
}

fn short_grade_text(snap: &MonitorSnapshot) -> String {
    let base = match snap.grade.as_str() {
        "IDLE" => "离线待机",
        "WAIT" => "待采样",
        "T0" => "T0 健康",
        "WARN" => "留意预警",
        "T1" => "T1 掉缓存",
        "T2" => "T2 限流",
        "T3" => {
            if snap.headline.contains("账号核验") {
                "T3 核验"
            } else {
                "T3 封禁"
            }
        }
        other => other,
    };
    if snap.is_historical_rating && matches!(snap.grade.as_str(), "T0" | "WARN" | "T1" | "T2" | "T3") {
        format!("{base}(历)")
    } else {
        base.to_string()
    }
}

fn level_rgb(snap: &MonitorSnapshot, t: &ThemePalette) -> Rgb {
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

impl CapsuleBarView {
    pub fn hit_test(&self, x: i32, y: i32) -> CapsuleHitKind {
        for z in self.hit_zones.iter().rev() {
            if z.rect.contains(x, y) {
                return z.kind;
            }
        }
        CapsuleHitKind::None
    }

    pub fn build_tooltip_for(&self, kind: CapsuleHitKind, state: &SharedUiState) -> Option<TipLines> {
        let snap = state.snapshot.as_ref()?;
        let t = &state.theme;
        match kind {
            CapsuleHitKind::Status => Some(build_status_tooltip(snap, t)),
            CapsuleHitKind::Cache => Some(build_cache_tooltip(snap, t)),
            CapsuleHitKind::Tps => Some(build_speed_tooltip(snap, t)),
            CapsuleHitKind::Freshness => Some(build_freshness_tooltip(snap, t)),
            CapsuleHitKind::Account => Some(build_account_tooltip(snap, t)),
            CapsuleHitKind::Steps => Some(build_steps_tooltip(snap, t)),
            CapsuleHitKind::Slots => Some(build_slots_tooltip(snap, t)),
            CapsuleHitKind::UpdateBadge => {
                if let Some(ref u) = state.latest_update {
                    if u.has_update {
                        return Some(vec![
                            (format!("发现新版本 v{}（当前 v{}）", u.remote_version, u.local_version), t.cyan, true),
                            (u.summary.clone(), t.text_primary, false),
                            ("单击打开更新页面".to_string(), t.text_muted, false),
                        ]);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn collect_segments(&self, state: &SharedUiState) -> (Rgb, Vec<BarSegment>) {
        let t = &state.theme;
        let cfg = state.active_config();
        let Some(snap) = state.snapshot.as_ref() else {
            return (
                t.cyan,
                vec![BarSegment {
                    kind: CapsuleHitKind::Status,
                    text: "启动采样中…".to_string(),
                    color: t.cyan,
                    bold: true,
                    mono: false,
                    prefix_label: None,
                }],
            );
        };

        let dot_col = level_rgb(snap, t);
        let mut segs = Vec::with_capacity(8);

        // 1. Status segment
        segs.push(BarSegment {
            kind: CapsuleHitKind::Status,
            text: short_grade_text(snap),
            color: dot_col,
            bold: true,
            mono: false,
            prefix_label: None,
        });

        // Resolve pinned conversation focus
        let pinned = state.pinned_conv_id.as_deref().and_then(|pid| {
            snap.active_conversations
                .iter()
                .find(|c| c.conversation_id == pid)
        });

        // 2. Cache segment (always shown)
        let disp_hit = pinned.map(|c| c.latest_hit_rate).or(snap.primary_hit_rate);
        let (hit_txt, hit_col) = if let Some(hv) = disp_hit {
            let (cls, reason, is_cmp, is_rev) = if let Some(c) = pinned {
                let last = c.recent_steps.last();
                (
                    last.map(|s| s.classification.as_str()).unwrap_or(""),
                    if !c.latest_cache_reason.is_empty() {
                        c.latest_cache_reason.as_str()
                    } else {
                        last.map(|s| s.reason.as_str()).unwrap_or("")
                    },
                    last.map(|s| s.is_compact).unwrap_or(false),
                    last.map(|s| s.is_revert).unwrap_or(false),
                )
            } else {
                (
                    snap.primary_hit_classification.as_str(),
                    snap.primary_hit_reason.as_str(),
                    snap.primary_hit_is_compact,
                    snap.primary_hit_is_revert,
                )
            };
            let eff_rev = is_rev || reason == "revert_reset";
            let eff_cmp = (is_cmp || reason == "compact_reset") && !eff_rev;
            let tier = resolve_cache_visual_tier(cls, reason, eff_cmp, eff_rev);
            let col = match tier {
                "red" => t.red,
                "purple" => t.purple,
                "orange" => t.orange,
                _ => t.green,
            };
            let txt = if tier == "purple" {
                if hv < 0.05 {
                    cold_short_badge(reason).unwrap_or("压缩冷").to_string()
                } else {
                    format!("压缩{hv:.0}%")
                }
            } else if tier == "orange" && hv < 0.05 {
                cold_short_badge(reason)
                    .unwrap_or(if eff_rev { "回溯冷" } else { "冷启" })
                    .to_string()
            } else {
                format!("{hv:.1}%")
            };
            (txt, col)
        } else {
            ("—".to_string(), t.text_secondary)
        };
        segs.push(BarSegment {
            kind: CapsuleHitKind::Cache,
            text: hit_txt,
            color: hit_col,
            bold: true,
            mono: true,
            prefix_label: Some("缓存 "),
        });

        // 3. TPS segment (optional)
        if cfg.bar_show_tps {
            let disp_tps = pinned.and_then(|c| c.tps).or(snap.primary_tps);
            let disp_speed = pinned
                .map(|c| c.speed_status.as_str())
                .unwrap_or(snap.primary_speed_status.as_str());
            let (txt, col) = match disp_tps {
                Some(v) => (
                    format!("{v:.0} t/s"),
                    if disp_speed == "slow" { t.orange } else { t.cyan },
                ),
                None => ("— t/s".to_string(), t.text_muted),
            };
            segs.push(BarSegment {
                kind: CapsuleHitKind::Tps,
                text: txt,
                color: col,
                bold: true,
                mono: true,
                prefix_label: None,
            });
        }

        // 4. Freshness segment (optional)
        if cfg.bar_show_freshness {
            let (f_sec, f_inv, f_consec) = if let Some(c) = pinned {
                if c.freshness_remaining_sec.is_some() || !c.freshness_invalid_reason.is_empty() {
                    (
                        c.freshness_remaining_sec,
                        c.freshness_invalid_reason.as_str(),
                        c.consec_miss,
                    )
                } else {
                    (
                        snap.min_freshness_sec,
                        snap.min_freshness_invalid_reason.as_str(),
                        snap.large_freshness_list.first().map(|x| x.consec_miss).unwrap_or(0),
                    )
                }
            } else {
                (
                    snap.min_freshness_sec,
                    snap.min_freshness_invalid_reason.as_str(),
                    snap.large_freshness_list.first().map(|x| x.consec_miss).unwrap_or(0),
                )
            };
            let nonlive = snap.is_custom_account_view
                || snap.grade == "IDLE"
                || (snap.history_range != "30m" && !snap.account.online);
            let (txt, col) = if !f_inv.is_empty() {
                let severe = is_severe_freshness_invalid(f_inv, f_consec);
                ("保鲜 失效".to_string(), if severe { t.red } else { t.orange })
            } else if f_sec.is_none() && nonlive {
                ("保鲜 —".to_string(), t.text_secondary)
            } else {
                let (short, ck) = format_freshness_status(f_sec, "", 90, true);
                let c = match ck {
                    "green" => t.green,
                    "orange" => t.orange,
                    "red" => t.red,
                    _ => t.text_secondary,
                };
                (format!("保鲜 {short}"), c)
            };
            segs.push(BarSegment {
                kind: CapsuleHitKind::Freshness,
                text: txt,
                color: col,
                bold: false,
                mono: false,
                prefix_label: None,
            });
        }

        // 5. Account & quota segment (optional)
        if cfg.bar_show_account {
            let (range_short, _) = history_range_labels(&snap.history_range);
            let mut acc_col = t.text_secondary;
            let acc_txt = if snap.is_custom_account_view {
                let vl = if snap.resolved_account.is_empty() {
                    "全机"
                } else {
                    snap.resolved_account.as_str()
                };
                if snap.history_range != "30m" {
                    format!("回看 {vl}·{range_short}")
                } else {
                    format!("回看 {vl}")
                }
            } else {
                let mut s = if !snap.account.online && snap.hub_pid_alive {
                    "连接中".to_string()
                } else {
                    let base = if snap.account.short_label.is_empty() {
                        "离线"
                    } else {
                        snap.account.short_label.as_str()
                    };
                    if snap.account.online && !snap.account.tier_short.is_empty() {
                        format!("{base}{}", snap.account.tier_short)
                    } else {
                        base.to_string()
                    }
                };
                let prefix = if snap.account.quota_family.eq_ignore_ascii_case("3p") {
                    "3P:"
                } else {
                    "G:"
                };
                match (snap.account.five_hour_pct, snap.account.weekly_pct) {
                    (Some(fh), Some(wk)) => s.push_str(&format!(" {prefix}{fh:.0}%/周{wk:.0}%")),
                    (Some(fh), None) => s.push_str(&format!(" {prefix}{fh:.0}%")),
                    (None, Some(wk)) => s.push_str(&format!(" {prefix}周{wk:.0}%")),
                    (None, None) => {}
                }
                if snap.history_range != "30m" {
                    s.push_str(&format!("·{range_short}"));
                }
                if snap.account.online {
                    let fh = snap.account.five_hour_pct;
                    let wk = snap.account.weekly_pct;
                    let wpr = snap.account.weekly_pace_ratio;
                    if fh.map(|v| v <= 0.0).unwrap_or(false) || wk.map(|v| v <= 0.0).unwrap_or(false) {
                        acc_col = t.red;
                    } else if snap.account.will_exhaust_before_reset
                        || fh.map(|v| v < 35.0).unwrap_or(false)
                        || wk.map(|v| v < 20.0).unwrap_or(false)
                        || wpr.map(|v| v >= 1.5).unwrap_or(false)
                    {
                        acc_col = t.orange;
                    }
                }
                s
            };
            segs.push(BarSegment {
                kind: CapsuleHitKind::Account,
                text: acc_txt,
                color: acc_col,
                bold: false,
                mono: false,
                prefix_label: None,
            });
        }

        // 6. 24h steps segment (optional)
        if cfg.bar_show_steps {
            let eff = snap.rolling_24h_steps.unwrap_or(snap.today_steps);
            let bar_col = compute_steps_color(
                eff,
                snap.daily_steps_warn,
                snap.daily_steps_alert,
                t.green,
                t.red,
                t.is_light,
            );
            let txt_col = if eff >= snap.daily_steps_warn {
                bar_col
            } else {
                t.text_secondary
            };
            segs.push(BarSegment {
                kind: CapsuleHitKind::Steps,
                text: format!("{eff}/{}", snap.daily_steps_alert),
                color: txt_col,
                bold: false,
                mono: true,
                prefix_label: None,
            });
        }

        // 7. Conditional slot risk segment (capped mode only)
        if let Some(ref inv) = snap.slot_inventory {
            if inv.cap > 0 && (inv.main_at_risk || inv.status == "warn" || inv.status == "danger") {
                let (txt, col) = if inv.main_at_risk {
                    (format!("槽位危 {}/{}!", inv.total_db, inv.cap), t.red)
                } else if inv.status == "danger" {
                    (format!("槽位 {}/{}", inv.total_db, inv.cap), t.red)
                } else {
                    (format!("槽位 {}/{}", inv.total_db, inv.cap), t.orange)
                };
                segs.push(BarSegment {
                    kind: CapsuleHitKind::Slots,
                    text: txt,
                    color: col,
                    bold: true,
                    mono: false,
                    prefix_label: None,
                });
            }
        }

        // 8. Conditional update badge
        if let Some(ref upd) = state.latest_update {
            if upd.has_update && upd.remote_version != cfg.update_ignored_version {
                segs.push(BarSegment {
                    kind: CapsuleHitKind::UpdateBadge,
                    text: format!("↑v{}", upd.remote_version),
                    color: t.cyan,
                    bold: true,
                    mono: false,
                    prefix_label: None,
                });
            }
        }

        (dot_col, segs)
    }

    /// Measure required physical `(width, height)` and paint entire capsule bar into DIBSection.
    /// When `min_width > 0` (expanded docked state), stretches bar to exact `min_width` with
    /// segments left-aligned and expand/minimize buttons flush right (1:1 Python Tk parity).
    pub fn render(&mut self, dpi: DpiScale, state: &SharedUiState, min_width: i32) -> (i32, i32) {
        let t = &state.theme;
        let h = dpi.px(32);
        let pad_l = dpi.px(10);
        let pad_r = dpi.px(8);
        let dot_r = (dpi.px(4) as f32).max(3.5);
        let dot_gap = dpi.px(7);
        let sep_pad = dpi.px(8);
        let btn_w = dpi.px(22);
        let btn_h = dpi.px(22);
        let btn_gap = dpi.px(4);

        // Ensure scratch DC exists for accurate GDI text measurement
        self.canvas.ensure_size(self.last_width.max(dpi.px(320)), h);
        let (dot_col, segs) = self.collect_segments(state);

        let f_ui_b = self.fonts.get(dpi, false, 92, true);
        let f_ui = self.fonts.get(dpi, false, 90, false);
        let f_mono_b = self.fonts.get(dpi, true, 92, true);
        let f_mono = self.fonts.get(dpi, true, 90, false);

        // Pre-measure every segment
        let mut measured: Vec<(i32, i32)> = Vec::with_capacity(segs.len());
        let mut content_w = pad_l + (dot_r * 2.0).ceil() as i32 + dot_gap;
        for (idx, seg) in segs.iter().enumerate() {
            if idx >= 2 {
                content_w += sep_pad * 2 + 1;
            } else if idx == 1 {
                content_w += dpi.px(10);
            }
            let pref_w = seg
                .prefix_label
                .map(|p| self.canvas.measure_text(p, f_ui).0)
                .unwrap_or(0);
            let font = match (seg.mono, seg.bold) {
                (true, true) => f_mono_b,
                (true, false) => f_mono,
                (false, true) => f_ui_b,
                (false, false) => f_ui,
            };
            let val_w = self.canvas.measure_text(&seg.text, font).0;
            measured.push((pref_w, val_w));
            content_w += pref_w + val_w;
        }
        let total_w = (content_w + dpi.px(10) + btn_w * 2 + btn_gap + pad_r)
            .max(dpi.px(220))
            .max(min_width);

        self.canvas.ensure_size(total_w, h);
        self.canvas.clear(t.window_bg);
        self.canvas.stroke_rect(0, 0, total_w, h, t.border);

        self.hit_zones.clear();

        // Draw status dot
        let mut x = pad_l;
        let cy = (h as f32) * 0.5;
        self.canvas.fill_circle(x as f32 + dot_r, cy, dot_r, dot_col);
        let status_start_x = x;
        x += (dot_r * 2.0).ceil() as i32 + dot_gap;

        for (idx, (seg, &(pref_w, val_w))) in segs.iter().zip(measured.iter()).enumerate() {
            if idx >= 2 {
                x += sep_pad;
                self.canvas
                    .fill_rect(x, dpi.px(9), 1, h - dpi.px(18), t.divider);
                x += 1 + sep_pad;
            } else if idx == 1 {
                x += dpi.px(10);
            }
            let seg_x0 = if idx == 0 { status_start_x } else { x };
            if let Some(pref) = seg.prefix_label {
                self.canvas
                    .draw_text_single(x, 0, pref_w + 2, h, pref, f_ui, t.text_muted, false);
                x += pref_w;
            }
            let font = match (seg.mono, seg.bold) {
                (true, true) => f_mono_b,
                (true, false) => f_mono,
                (false, true) => f_ui_b,
                (false, false) => f_ui,
            };
            self.canvas
                .draw_text_single(x, 0, val_w + 4, h, &seg.text, font, seg.color, false);
            x += val_w;
            self.hit_zones.push(CapsuleHitZone {
                kind: seg.kind,
                rect: HitRect::new(seg_x0, 0, (x - seg_x0).max(8), h),
            });
        }

        // Right-side Expand (`▾`/`▴`) & Minimize (`—`) buttons
        let by = (h - btn_h) / 2;
        let exp_x = total_w - pad_r - btn_w * 2 - btn_gap;
        let min_x = total_w - pad_r - btn_w;

        let exp_rect = HitRect::new(exp_x, by, btn_w, btn_h);
        if self.hover_kind == CapsuleHitKind::ToggleExpandBtn {
            self.canvas.fill_round_rect(exp_x, by, btn_w, btn_h, dpi.px(4), t.btn_hover, None);
        }
        let exp_glyph = if state.expanded { "▴" } else { "▾" };
        let (gw, _) = self.canvas.measure_text(exp_glyph, f_ui_b);
        self.canvas.draw_text_single(
            exp_x + (btn_w - gw) / 2,
            by,
            gw + 2,
            btn_h,
            exp_glyph,
            f_ui_b,
            t.btn_text,
            false,
        );
        self.hit_zones.push(CapsuleHitZone {
            kind: CapsuleHitKind::ToggleExpandBtn,
            rect: exp_rect,
        });

        let min_rect = HitRect::new(min_x, by, btn_w, btn_h);
        if self.hover_kind == CapsuleHitKind::MinimizeBtn {
            self.canvas.fill_round_rect(min_x, by, btn_w, btn_h, dpi.px(4), t.btn_hover, None);
        }
        let min_glyph = "—";
        let (mw, _) = self.canvas.measure_text(min_glyph, f_ui);
        self.canvas.draw_text_single(
            min_x + (btn_w - mw) / 2,
            by,
            mw + 2,
            btn_h,
            min_glyph,
            f_ui,
            t.text_secondary,
            false,
        );
        self.hit_zones.push(CapsuleHitZone {
            kind: CapsuleHitKind::MinimizeBtn,
            rect: min_rect,
        });

        self.last_width = total_w;
        self.last_height = h;
        (total_w, h)
    }

    pub fn begin_mouse_down(&mut self, hwnd: HWND, client_x: i32, client_y: i32, screen_x: i32, screen_y: i32) {
        let hit = self.hit_test(client_x, client_y);
        let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        unsafe {
            GetWindowRect(hwnd, &mut rc);
        }
        self.drag = CapsuleDragState {
            mouse_down: true,
            dragging: false,
            start_screen_x: screen_x,
            start_screen_y: screen_y,
            win_start_x: rc.left,
            win_start_y: rc.top,
            last_x: rc.left,
            last_y: rc.top,
            hit_on_down: hit,
        };
    }

    /// Native instant zero-lag move: moves HWND directly in WM_MOUSEMOVE with 4px click threshold & virtual-screen clamp.
    pub fn on_mouse_move_drag(&mut self, hwnd: HWND, screen_x: i32, screen_y: i32) -> Option<(i32, i32)> {
        if !self.drag.mouse_down {
            return None;
        }
        if matches!(
            self.drag.hit_on_down,
            CapsuleHitKind::ToggleExpandBtn | CapsuleHitKind::MinimizeBtn
        ) {
            return None;
        }
        let dx = screen_x - self.drag.start_screen_x;
        let dy = screen_y - self.drag.start_screen_y;
        if !self.drag.dragging && (dx.abs() >= 4 || dy.abs() >= 4) {
            self.drag.dragging = true;
        }
        if !self.drag.dragging {
            return None;
        }
        let (vx, vy, vr, vb) = get_virtual_screen_bounds();
        let nx = (self.drag.win_start_x + dx).clamp(vx + 2, (vr - self.last_width - 2).max(vx + 2));
        let ny = (self.drag.win_start_y + dy).clamp(vy + 2, (vb - self.last_height - 2).max(vy + 2));
        if nx != self.drag.last_x || ny != self.drag.last_y {
            self.drag.last_x = nx;
            self.drag.last_y = ny;
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    nx,
                    ny,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
            return Some((nx, ny));
        }
        None
    }

    pub fn finish_mouse_up(&mut self, client_x: i32, client_y: i32) -> Option<UiAction> {
        let was_down = self.drag.mouse_down;
        let was_drag = self.drag.dragging;
        let final_pos = (self.drag.last_x, self.drag.last_y);
        self.drag.mouse_down = false;
        self.drag.dragging = false;
        if !was_down {
            return None;
        }
        if was_drag {
            return Some(UiAction::SaveWindowPosition(final_pos.0, final_pos.1));
        }
        match self.hit_test(client_x, client_y) {
            CapsuleHitKind::ToggleExpandBtn => Some(UiAction::ToggleExpand),
            CapsuleHitKind::MinimizeBtn => Some(UiAction::HideToTray),
            CapsuleHitKind::Slots => Some(UiAction::OpenSlots),
            CapsuleHitKind::UpdateBadge => Some(UiAction::OpenUpdatePage),
            _ => Some(UiAction::ToggleExpand),
        }
    }
}
