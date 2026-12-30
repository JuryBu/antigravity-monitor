//! Native opaque borderless Settings Modal with borderless themed Win32 `EDIT` numeric/path inputs,
//! live transparency preview & rollback, hot-reload patch saving, and native folder picker.
//! 1:1 port of `ui/settings_window.py`.

use crate::app_state::{SharedUiState, UiAction};
use crate::canvas::{DibCanvas, DpiScale, FontCache, HitRect};
use crate::themed_edit::{ThemedEditControl, WindowEditBrush};
use crate::topmost::get_monitor_work_area_for_point;
use crate::wallpaper::is_safe_local_io_path;
use monitor_core::config::MonitorConfig;
use serde_json::{json, Map, Value};
use std::path::Path;
use windows_sys::Win32::Foundation::{HWND, LRESULT, RECT};
use windows_sys::Win32::Graphics::Gdi::HDC;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
};

pub const ID_SET_POLL: isize = 3201;
pub const ID_SET_FRESH: isize = 3202;
pub const ID_SET_LCTX: isize = 3203;
pub const ID_SET_TPS: isize = 3204;
pub const ID_SET_TTFT: isize = 3205;
pub const ID_SET_PROTECT: isize = 3206;
pub const ID_SET_CAP: isize = 3207;
pub const ID_SET_ARCHIVE: isize = 3208;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsHit {
    None,
    HeaderDrag,
    CloseBtn,
    OpenAppearance,
    AlphaSlider,
    ToggleTopmost,
    ToggleStartMin,
    ToggleNotify,
    ToggleAutoClean,
    ToggleUpdateCheck,
    CleanMode(&'static str),
    BrowseArchive,
    BtnResetDefaults,
    BtnCancel,
    BtnSave,
}

#[derive(Debug, Clone)]
pub struct SettingsHitZone {
    pub hit: SettingsHit,
    pub rect: HitRect,
}

pub struct SettingsWindowView {
    pub hwnd: HWND,
    pub visible: bool,
    pub edits: [ThemedEditControl; 8],
    pub edit_brush: WindowEditBrush,
    pub draft_alpha_pct: i32,
    pub draft_topmost: bool,
    pub draft_start_min: bool,
    pub draft_notify: bool,
    pub draft_auto_clean: bool,
    pub draft_clean_mode: String,
    pub draft_update_check: bool,
    pub draft_update_mode: String,
    pub error_msg: String,
    pub alpha_rect: HitRect,
    pub slider_dragging: bool,
    pub canvas: DibCanvas,
    pub fonts: FontCache,
    pub hit_zones: Vec<SettingsHitZone>,
    pub hover_hit: SettingsHit,
    pub pressed_hit: SettingsHit,
    pub last_width: i32,
    pub last_height: i32,
    pub dragging: bool,
    pub drag_start_screen: (i32, i32),
    pub drag_win_start: (i32, i32),
}

impl Default for SettingsWindowView {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            visible: false,
            edits: std::array::from_fn(|_| ThemedEditControl::default()),
            edit_brush: WindowEditBrush::default(),
            draft_alpha_pct: 95,
            draft_topmost: true,
            draft_start_min: false,
            draft_notify: true,
            draft_auto_clean: false,
            draft_clean_mode: "recycle".to_string(),
            draft_update_check: true,
            draft_update_mode: "download".to_string(),
            error_msg: String::new(),
            alpha_rect: HitRect::new(0, 0, 0, 0),
            slider_dragging: false,
            canvas: DibCanvas::default(),
            fonts: FontCache::default(),
            hit_zones: Vec::new(),
            hover_hit: SettingsHit::None,
            pressed_hit: SettingsHit::None,
            last_width: 0,
            last_height: 0,
            dragging: false,
            drag_start_screen: (0, 0),
            drag_win_start: (0, 0),
        }
    }
}

fn format_compact_f64(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 {
        format!("{:.0}", v.round())
    } else {
        format!("{:.1}", v)
    }
}

fn is_forbidden_archive_dir(archive: &str, app_root: &Path) -> bool {
    let norm = archive.trim().replace('/', "\\").to_ascii_lowercase();
    let paths = monitor_core::paths::default_antigravity_paths(app_root);
    for core_dir in [&paths.conversations_dir, &paths.brain_dir] {
        let cn = core_dir
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        let an = norm.trim_end_matches('\\');
        if !cn.is_empty()
            && (an == cn
                || an.starts_with(&format!("{cn}\\"))
                || cn.starts_with(&format!("{an}\\")))
        {
            return true;
        }
    }
    false
}

impl SettingsWindowView {
    pub fn ensure_controls(&mut self, parent: HWND, dpi: DpiScale) {
        if self.edits[0].is_created() || parent.is_null() {
            return;
        }
        let ids = [
            (ID_SET_POLL, Some(10)),
            (ID_SET_FRESH, Some(10)),
            (ID_SET_LCTX, Some(10)),
            (ID_SET_TPS, Some(10)),
            (ID_SET_TTFT, Some(10)),
            (ID_SET_PROTECT, Some(10)),
            (ID_SET_CAP, Some(10)),
            (ID_SET_ARCHIVE, Some(260)),
        ];
        let hf = self.fonts.get(dpi, true, 84, false);
        for (i, (id, lim)) in ids.into_iter().enumerate() {
            self.edits[i] = ThemedEditControl::create(parent, id, hf, lim);
        }
    }

    pub fn load_from_config(&mut self, cfg: &MonitorConfig) {
        self.draft_alpha_pct = (cfg.window_alpha * 100.0).round().clamp(72.0, 100.0) as i32;
        self.draft_topmost = cfg.topmost;
        self.draft_start_min = cfg.start_minimized;
        self.draft_notify = cfg.notifications_enabled;
        self.draft_auto_clean = cfg.slot_auto_clean_enabled;
        self.draft_clean_mode = cfg.slot_clean_mode.clone();
        self.draft_update_check = cfg.update_check_enabled;
        self.draft_update_mode = cfg.update_mode.clone();
        self.error_msg.clear();

        self.edits[0].set_text(&format!("{:.1}", cfg.poll_interval_ms as f64 / 1000.0));
        self.edits[1].set_text(&cfg.freshness_window_sec.to_string());
        self.edits[2].set_text(&format_compact_f64(cfg.large_context_threshold as f64 / 1000.0));
        self.edits[3].set_text(&format_compact_f64(cfg.slow_tps_threshold));
        self.edits[4].set_text(&format_compact_f64(cfg.slow_ttft_threshold_sec));
        self.edits[5].set_text(&cfg.slot_protect_age_min.to_string());
        self.edits[6].set_text(&cfg.slot_cap.to_string());
        self.edits[7].set_text(&cfg.slot_archive_dir);
    }

    pub fn has_active_capture(&self) -> bool {
        self.dragging || self.slider_dragging || self.pressed_hit != SettingsHit::None
    }

    pub fn cancel_interaction(&mut self) {
        self.dragging = false;
        self.slider_dragging = false;
        self.pressed_hit = SettingsHit::None;
    }

    pub fn handle_ctlcolor_edit(&self, hdc: HDC) -> LRESULT {
        self.edit_brush.handle_ctlcolor(hdc)
    }

    pub fn release_resources(&mut self) {
        self.canvas.release();
        self.fonts.clear();
        self.hit_zones.clear();
        self.edit_brush.release();
        self.visible = false;
        self.dragging = false;
        self.slider_dragging = false;
        self.pressed_hit = SettingsHit::None;
        self.hover_hit = SettingsHit::None;
        for ed in &mut self.edits {
            ed.destroy();
        }
    }

    fn parse_f64(raw: &str, lo: f64, hi: f64, label: &str) -> Result<f64, String> {
        let v: f64 = raw
            .trim()
            .parse()
            .map_err(|_| format!("「{label}」请输入有效数字"))?;
        if !v.is_finite() {
            return Err(format!("「{label}」请输入有效数字"));
        }
        if v < lo || v > hi {
            return Err(format!(
                "「{label}」须在 {} ~ {} 范围内",
                format_compact_f64(lo),
                format_compact_f64(hi)
            ));
        }
        Ok(v)
    }

    fn build_save_patch(&self, app_root: &Path) -> Result<Map<String, Value>, String> {
        let poll_s = Self::parse_f64(&self.edits[0].text(), 1.0, 30.0, "轮询间隔")?;
        let fresh = Self::parse_f64(&self.edits[1].text(), 60.0, 900.0, "保鲜窗口")?.round() as i32;
        let lctx_k = Self::parse_f64(&self.edits[2].text(), 30.0, 1000.0, "大上下文阈值")?;
        let tps = Self::parse_f64(&self.edits[3].text(), 5.0, 200.0, "慢速均速线")?;
        let ttft = Self::parse_f64(&self.edits[4].text(), 5.0, 300.0, "慢速 TTFT")?;
        let protect = Self::parse_f64(&self.edits[5].text(), 30.0, 10080.0, "保护时长")?.round() as i32;
        let cap = Self::parse_f64(&self.edits[6].text(), 0.0, 5000.0, "槽位上限")?.round() as i32;
        let archive = self.edits[7].text().trim().to_string();

        if self.draft_clean_mode == "archive" {
            if archive.is_empty() {
                return Err("「先归档校验再删」必须填写有效的本地归档目录".to_string());
            }
            if let Err(msg) = is_safe_local_io_path(&archive, false) {
                return Err(format!("归档目录不合法: {msg}"));
            }
            if is_forbidden_archive_dir(&archive, app_root) {
                return Err("归档目录不可与 Antigravity 对话或 Brain 核心目录重叠".to_string());
            }
        } else if !archive.is_empty() {
            if let Err(msg) = is_safe_local_io_path(&archive, false) {
                return Err(format!("归档目录不合法: {msg}"));
            }
            if is_forbidden_archive_dir(&archive, app_root) {
                return Err("归档目录不可与 Antigravity 对话或 Brain 核心目录重叠".to_string());
            }
        }

        let mut m = Map::new();
        m.insert("window_alpha".into(), json!((self.draft_alpha_pct as f64 / 100.0).clamp(0.72, 1.0)));
        m.insert("poll_interval_ms".into(), json!((poll_s * 1000.0).round() as i32));
        m.insert("topmost".into(), json!(self.draft_topmost));
        m.insert("start_minimized".into(), json!(self.draft_start_min));
        m.insert("notifications_enabled".into(), json!(self.draft_notify));
        m.insert("freshness_window_sec".into(), json!(fresh));
        m.insert("large_context_threshold".into(), json!((lctx_k * 1000.0).round() as i64));
        m.insert("slow_tps_threshold".into(), json!((tps * 10.0).round() / 10.0));
        m.insert("slow_ttft_threshold_sec".into(), json!((ttft * 10.0).round() / 10.0));
        m.insert("slot_auto_clean_enabled".into(), json!(self.draft_auto_clean));
        m.insert("slot_protect_age_min".into(), json!(protect));
        m.insert("slot_cap".into(), json!(cap));
        m.insert("slot_clean_mode".into(), json!(self.draft_clean_mode));
        m.insert("slot_archive_dir".into(), json!(archive));
        m.insert("update_check_enabled".into(), json!(self.draft_update_check));
        m.insert("update_mode".into(), json!(self.draft_update_mode));
        m.insert("auto_update_restart".into(), json!(self.draft_update_mode == "auto_restart"));
        Ok(m)
    }

    fn update_alpha_from_x(&mut self, x: i32) -> f64 {
        let r = self.alpha_rect;
        let frac = ((x - r.x) as f64 / (r.w.max(1) as f64)).clamp(0.0, 1.0);
        self.draft_alpha_pct = (72.0 + frac * 28.0).round() as i32;
        (self.draft_alpha_pct as f64 / 100.0).clamp(0.72, 1.0)
    }

    pub fn hit_test(&self, x: i32, y: i32) -> SettingsHit {
        for z in self.hit_zones.iter().rev() {
            if z.rect.contains(x, y) {
                return z.hit.clone();
            }
        }
        SettingsHit::None
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32, screen_x: i32, screen_y: i32) -> (Option<UiAction>, bool) {
        if self.dragging && !self.hwnd.is_null() {
            let dx = screen_x - self.drag_start_screen.0;
            let dy = screen_y - self.drag_start_screen.1;
            let dpi = DpiScale::for_hwnd(self.hwnd);
            let keep_x = dpi.px(140).min(self.last_width.max(80));
            let keep_y = dpi.px(60).min(self.last_height.max(40));
            let (vx0, vy0, vx1, vy1) = get_monitor_work_area_for_point(screen_x, screen_y);
            let min_x = vx0 - self.last_width + keep_x;
            let max_x = (vx1 - keep_x).max(min_x);
            let max_y = (vy1 - keep_y).max(vy0);
            let nx = (self.drag_win_start.0 + dx).clamp(min_x, max_x);
            let ny = (self.drag_win_start.1 + dy).clamp(vy0, max_y);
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
            return (None, false);
        }
        if self.slider_dragging {
            let a = self.update_alpha_from_x(x);
            return (Some(UiAction::PreviewAlpha(Some(a))), true);
        }
        let hit = self.hit_test(x, y);
        if hit != self.hover_hit {
            self.hover_hit = hit;
            return (None, true);
        }
        (None, false)
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, screen_x: i32, screen_y: i32) -> (Option<UiAction>, bool) {
        let hit = self.hit_test(x, y);
        self.pressed_hit = hit.clone();
        match hit {
            SettingsHit::HeaderDrag if !self.hwnd.is_null() => {
                let mut rc: RECT = unsafe { std::mem::zeroed() };
                unsafe {
                    GetWindowRect(self.hwnd, &mut rc);
                }
                self.dragging = true;
                self.drag_start_screen = (screen_x, screen_y);
                self.drag_win_start = (rc.left, rc.top);
                (None, false)
            }
            SettingsHit::AlphaSlider => {
                self.slider_dragging = true;
                let a = self.update_alpha_from_x(x);
                (Some(UiAction::PreviewAlpha(Some(a))), true)
            }
            _ => (None, false),
        }
    }

    pub fn on_mouse_up(&mut self, x: i32, y: i32, app_root: &Path) -> (Option<UiAction>, bool) {
        let pressed = std::mem::replace(&mut self.pressed_hit, SettingsHit::None);
        if self.dragging {
            self.dragging = false;
            return (None, false);
        }
        if self.slider_dragging {
            self.slider_dragging = false;
            return (None, false);
        }
        let hit = self.hit_test(x, y);
        if pressed != SettingsHit::None && hit != pressed {
            return (None, false);
        }
        match hit {
            SettingsHit::CloseBtn | SettingsHit::BtnCancel => {
                self.visible = false;
                (Some(UiAction::PreviewAlpha(None)), true)
            }
            SettingsHit::OpenAppearance => (Some(UiAction::OpenAppearance), false),
            SettingsHit::ToggleTopmost => {
                self.draft_topmost = !self.draft_topmost;
                (None, true)
            }
            SettingsHit::ToggleStartMin => {
                self.draft_start_min = !self.draft_start_min;
                (None, true)
            }
            SettingsHit::ToggleNotify => {
                self.draft_notify = !self.draft_notify;
                (None, true)
            }
            SettingsHit::ToggleAutoClean => {
                self.draft_auto_clean = !self.draft_auto_clean;
                (None, true)
            }
            SettingsHit::ToggleUpdateCheck => {
                self.draft_update_check = !self.draft_update_check;
                (None, true)
            }
            SettingsHit::CleanMode(m) => {
                self.draft_clean_mode = m.to_string();
                (None, true)
            }
            SettingsHit::BrowseArchive => (Some(UiAction::BrowseSettingsArchive), false),
            SettingsHit::BtnResetDefaults => {
                self.load_from_config(&MonitorConfig::default());
                (Some(UiAction::PreviewAlpha(Some(0.95))), true)
            }
            SettingsHit::BtnSave => match self.build_save_patch(app_root) {
                Ok(patch) => {
                    self.error_msg.clear();
                    self.visible = false;
                    (Some(UiAction::SaveConfigPatch(patch)), true)
                }
                Err(msg) => {
                    self.error_msg = msg;
                    (None, true)
                }
            },
            _ => (None, false),
        }
    }

    pub fn render(&mut self, dpi: DpiScale, state: &SharedUiState) -> (i32, i32) {
        let w = dpi.px(620);
        let h = dpi.px(598);
        self.last_width = w;
        self.last_height = h;
        self.canvas.ensure_size(w, h);
        self.hit_zones.clear();

        let t = &state.theme;
        self.edit_brush.sync(t);
        self.canvas.clear(t.window_bg);
        self.canvas.stroke_rect(0, 0, w, h, t.border);

        let pad = dpi.px(14);
        let f_title = self.fonts.get(dpi, false, 102, true);
        let f_bold = self.fonts.get(dpi, false, 86, true);
        let f_small = self.fonts.get(dpi, false, 80, false);
        let f_mono = self.fonts.get(dpi, true, 84, false);

        let mut y = dpi.px(10);
        let hdr_h = dpi.px(28);
        self.hit_zones.push(SettingsHitZone {
            hit: SettingsHit::HeaderDrag,
            rect: HitRect::new(pad, y, w - pad * 2, hdr_h),
        });
        self.canvas.draw_text_single(pad, y, dpi.px(320), hdr_h, "⚙ 监控器参数设置", f_title, t.text_primary, false);

        let close_w = dpi.px(26);
        let close_r = HitRect::new(w - pad - close_w, y + dpi.px(2), close_w, dpi.px(24));
        let close_bg = if self.hover_hit == SettingsHit::CloseBtn { t.red_bg } else { t.btn_bg };
        let close_fg = if self.hover_hit == SettingsHit::CloseBtn { t.red } else { t.text_secondary };
        self.canvas.fill_round_rect(close_r.x, close_r.y, close_r.w, close_r.h, dpi.px(5), close_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(close_r.x, close_r.y, close_r.w, close_r.h, "✕", f_bold, close_fg);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::CloseBtn, rect: close_r });

        let app_w = dpi.px(138);
        let app_r = HitRect::new(close_r.x - dpi.px(8) - app_w, y + dpi.px(2), app_w, dpi.px(24));
        let app_bg = if self.hover_hit == SettingsHit::OpenAppearance { t.btn_hover } else { t.btn_active };
        self.canvas.fill_round_rect(app_r.x, app_r.y, app_r.w, app_r.h, dpi.px(5), app_bg, Some(t.cyan));
        self.canvas.draw_text_centered(app_r.x, app_r.y, app_r.w, app_r.h, "🎨 外观与壁纸工作室", f_small, t.cyan);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::OpenAppearance, rect: app_r });
        y += hdr_h + dpi.px(10);

        let cw = w - pad * 2;
        let edit_h = dpi.px(24);

        // Card 1: Window & General
        let c1_h = dpi.px(110);
        self.canvas.fill_round_rect(pad, y, cw, c1_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(12), y + dpi.px(7), dpi.px(220), dpi.px(18), "常规与窗口行为", f_bold, t.cyan, false);

        // Alpha slider
        let sy = y + dpi.px(32);
        self.canvas.draw_text_single(pad + dpi.px(12), sy, dpi.px(94), edit_h, "窗口不透明度", f_small, t.text_secondary, false);
        let sl_x = pad + dpi.px(110);
        let sl_w = dpi.px(200);
        self.alpha_rect = HitRect::new(sl_x, sy, sl_w, edit_h);
        self.canvas.fill_round_rect(sl_x, sy + dpi.px(9), sl_w, dpi.px(6), dpi.px(3), t.bar_track, None);
        let frac = ((self.draft_alpha_pct - 72) as f64 / 28.0).clamp(0.0, 1.0);
        let fill_w = (frac * sl_w as f64).round() as i32;
        self.canvas.fill_round_rect(sl_x, sy + dpi.px(9), fill_w.max(4), dpi.px(6), dpi.px(3), t.cyan, None);
        self.canvas.fill_circle((sl_x + fill_w) as f32, (sy + dpi.px(12)) as f32, dpi.px(6) as f32, t.text_primary);
        self.canvas.draw_text_single(sl_x + sl_w + dpi.px(10), sy, dpi.px(48), edit_h, &format!("{}%", self.draft_alpha_pct), f_mono, t.text_primary, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::AlphaSlider, rect: self.alpha_rect });

        // Poll interval edit
        self.canvas.draw_text_single(pad + dpi.px(382), sy, dpi.px(108), edit_h, "轮询间隔(秒):", f_small, t.text_secondary, true);
        self.edits[0].layout(&mut self.canvas, dpi, HitRect::new(pad + dpi.px(498), sy, dpi.px(78), edit_h), f_mono, t);

        // 3 Checkboxes
        let cby = y + dpi.px(68);
        let checks = [
            (SettingsHit::ToggleTopmost, "桌面置顶", self.draft_topmost, pad + dpi.px(12), dpi.px(140)),
            (SettingsHit::ToggleStartMin, "启动最小化托盘", self.draft_start_min, pad + dpi.px(172), dpi.px(170)),
            (SettingsHit::ToggleNotify, "启用桌面告警通知", self.draft_notify, pad + dpi.px(362), dpi.px(180)),
        ];
        for (hit, lbl, on, cx, ch_w) in checks {
            let r = HitRect::new(cx, cby, ch_w, dpi.px(24));
            let bdr = if self.hover_hit == hit { t.cyan } else { t.border };
            self.canvas.fill_round_rect(cx, cby + dpi.px(4), dpi.px(16), dpi.px(16), dpi.px(3), if on { t.cyan } else { t.card_alt_bg }, Some(bdr));
            if on {
                self.canvas.draw_text_centered(cx, cby + dpi.px(4), dpi.px(16), dpi.px(16), "✓", f_small, t.window_bg);
            }
            self.canvas.draw_text_single(cx + dpi.px(22), cby, ch_w - dpi.px(24), dpi.px(24), lbl, f_small, t.text_primary, false);
            self.hit_zones.push(SettingsHitZone { hit, rect: r });
        }
        y += c1_h + dpi.px(10);

        // Card 2: Cache & Performance Thresholds
        let c2_h = dpi.px(106);
        self.canvas.fill_round_rect(pad, y, cw, c2_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(12), y + dpi.px(7), dpi.px(260), dpi.px(18), "缓存与性能判定阈值", f_bold, t.cyan, false);

        let r1y = y + dpi.px(34);
        self.canvas.draw_text_single(pad + dpi.px(12), r1y, dpi.px(146), edit_h, "缓存保鲜窗口(秒):", f_small, t.text_secondary, false);
        self.edits[1].layout(&mut self.canvas, dpi, HitRect::new(pad + dpi.px(162), r1y, dpi.px(96), edit_h), f_mono, t);
        self.canvas.draw_text_single(pad + dpi.px(292), r1y, dpi.px(170), edit_h, "大上下文监控阈值(K):", f_small, t.text_secondary, true);
        self.edits[2].layout(&mut self.canvas, dpi, HitRect::new(pad + dpi.px(470), r1y, dpi.px(106), edit_h), f_mono, t);

        let r2y = y + dpi.px(68);
        self.canvas.draw_text_single(pad + dpi.px(12), r2y, dpi.px(146), edit_h, "慢速均速线(t/s):", f_small, t.text_secondary, false);
        self.edits[3].layout(&mut self.canvas, dpi, HitRect::new(pad + dpi.px(162), r2y, dpi.px(96), edit_h), f_mono, t);
        self.canvas.draw_text_single(pad + dpi.px(292), r2y, dpi.px(170), edit_h, "慢速 TTFT 线(秒):", f_small, t.text_secondary, true);
        self.edits[4].layout(&mut self.canvas, dpi, HitRect::new(pad + dpi.px(470), r2y, dpi.px(106), edit_h), f_mono, t);
        y += c2_h + dpi.px(10);

        // Card 3: Slots & Subagent Cleanup
        let c3_h = dpi.px(140);
        self.canvas.fill_round_rect(pad, y, cw, c3_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(12), y + dpi.px(7), dpi.px(260), dpi.px(18), "本地会话槽位与子代理清理", f_bold, t.cyan, false);

        let s1y = y + dpi.px(32);
        let auto_r = HitRect::new(pad + dpi.px(12), s1y, dpi.px(190), edit_h);
        let auto_bdr = if self.hover_hit == SettingsHit::ToggleAutoClean { t.cyan } else { t.border };
        self.canvas.fill_round_rect(auto_r.x, s1y + dpi.px(4), dpi.px(16), dpi.px(16), dpi.px(3), if self.draft_auto_clean { t.cyan } else { t.card_alt_bg }, Some(auto_bdr));
        if self.draft_auto_clean {
            self.canvas.draw_text_centered(auto_r.x, s1y + dpi.px(4), dpi.px(16), dpi.px(16), "✓", f_small, t.window_bg);
        }
        self.canvas.draw_text_single(auto_r.x + dpi.px(22), s1y, dpi.px(164), edit_h, "启用自动清理子代理", f_small, t.text_primary, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::ToggleAutoClean, rect: auto_r });

        self.canvas.draw_text_single(pad + dpi.px(208), s1y, dpi.px(104), edit_h, "保护时长(分):", f_small, t.text_secondary, true);
        self.edits[5].layout(&mut self.canvas, dpi, HitRect::new(pad + dpi.px(316), s1y, dpi.px(70), edit_h), f_mono, t);
        self.canvas.draw_text_single(pad + dpi.px(396), s1y, dpi.px(104), edit_h, "槽位上限(0无限):", f_small, t.text_secondary, true);
        self.edits[6].layout(&mut self.canvas, dpi, HitRect::new(pad + dpi.px(506), s1y, dpi.px(70), edit_h), f_mono, t);

        let s2y = y + dpi.px(66);
        self.canvas.draw_text_single(pad + dpi.px(12), s2y, dpi.px(74), dpi.px(24), "清理方式:", f_small, t.text_secondary, false);
        let modes: &[(&'static str, &str, i32)] = &[
            ("recycle", "移入回收站", 96),
            ("archive", "先归档校验再删", 122),
            ("delete", "直接删除", 80),
        ];
        let mut mx = pad + dpi.px(90);
        for &(k, lbl, mw) in modes {
            let mr = HitRect::new(mx, s2y, dpi.px(mw), dpi.px(24));
            let act = self.draft_clean_mode == k;
            let hov = self.hover_hit == SettingsHit::CleanMode(k);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            self.canvas.fill_round_rect(mr.x, mr.y, mr.w, mr.h, dpi.px(5), bg, Some(if act || hov { t.cyan } else { t.border_soft }));
            self.canvas.draw_text_centered(mr.x, mr.y, mr.w, mr.h, lbl, f_small, if act { t.cyan } else { t.text_secondary });
            self.hit_zones.push(SettingsHitZone { hit: SettingsHit::CleanMode(k), rect: mr });
            mx += dpi.px(mw) + dpi.px(8);
        }

        let s3y = y + dpi.px(102);
        self.canvas.draw_text_single(pad + dpi.px(12), s3y, dpi.px(74), edit_h, "归档目录:", f_small, t.text_secondary, false);
        self.edits[7].layout(&mut self.canvas, dpi, HitRect::new(pad + dpi.px(90), s3y, dpi.px(400), edit_h), f_mono, t);
        let br_r = HitRect::new(pad + dpi.px(498), s3y, dpi.px(78), edit_h);
        let br_bg = if self.hover_hit == SettingsHit::BrowseArchive { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(br_r.x, br_r.y, br_r.w, br_r.h, dpi.px(5), br_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(br_r.x, br_r.y, br_r.w, br_r.h, "浏览...", f_small, t.btn_text);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::BrowseArchive, rect: br_r });
        y += c3_h + dpi.px(10);

        // Card 4: Auto Update
        let c4_h = dpi.px(84);
        self.canvas.fill_round_rect(pad, y, cw, c4_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(12), y + dpi.px(7), dpi.px(220), dpi.px(18), "版本更新检查", f_bold, t.cyan, false);

        let u1y = y + dpi.px(30);
        let uck = HitRect::new(pad + dpi.px(12), u1y, dpi.px(200), dpi.px(22));
        let uck_bdr = if self.hover_hit == SettingsHit::ToggleUpdateCheck { t.cyan } else { t.border };
        self.canvas.fill_round_rect(uck.x, u1y + dpi.px(3), dpi.px(16), dpi.px(16), dpi.px(3), if self.draft_update_check { t.cyan } else { t.card_alt_bg }, Some(uck_bdr));
        if self.draft_update_check {
            self.canvas.draw_text_centered(uck.x, u1y + dpi.px(3), dpi.px(16), dpi.px(16), "✓", f_small, t.window_bg);
        }
        self.canvas.draw_text_single(uck.x + dpi.px(22), u1y, dpi.px(174), dpi.px(22), "启动及定时检查新版本", f_small, t.text_primary, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::ToggleUpdateCheck, rect: uck });

        let u2y = y + dpi.px(54);
        self.canvas.draw_text_single(
            pad + dpi.px(12),
            u2y,
            cw - dpi.px(24),
            dpi.px(22),
            "Rust 原生版默认只读提示：发现新版本点横幅打开 Releases，运行 scripts/build_rust.ps1 更新",
            f_small,
            t.text_muted,
            false,
        );
        y += c4_h + dpi.px(8);

        // Error message line
        if !self.error_msg.is_empty() {
            self.canvas.draw_text_single(pad, y, cw, dpi.px(18), &self.error_msg, f_small, t.red, false);
        }
        y += dpi.px(22);

        // Bottom Buttons
        let bh = dpi.px(30);
        let rst = HitRect::new(pad, y, dpi.px(110), bh);
        let rst_bg = if self.hover_hit == SettingsHit::BtnResetDefaults { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(rst.x, rst.y, rst.w, rst.h, dpi.px(6), rst_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(rst.x, rst.y, rst.w, rst.h, "恢复默认", f_bold, t.text_secondary);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::BtnResetDefaults, rect: rst });

        let save = HitRect::new(w - pad - dpi.px(120), y, dpi.px(120), bh);
        let save_bg = if self.hover_hit == SettingsHit::BtnSave { t.btn_hover } else { t.green_bg };
        self.canvas.fill_round_rect(save.x, save.y, save.w, save.h, dpi.px(6), save_bg, Some(t.green));
        self.canvas.draw_text_centered(save.x, save.y, save.w, save.h, "保存并生效", f_bold, t.green);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::BtnSave, rect: save });

        let cancel = HitRect::new(save.x - dpi.px(10) - dpi.px(96), y, dpi.px(96), bh);
        let cancel_bg = if self.hover_hit == SettingsHit::BtnCancel { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(cancel.x, cancel.y, cancel.w, cancel.h, dpi.px(6), cancel_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(cancel.x, cancel.y, cancel.w, cancel.h, "取消", f_bold, t.btn_text);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::BtnCancel, rect: cancel });

        (w, h)
    }

    pub fn apply_browsed_archive_dir(&mut self, dir: &Path) {
        self.edits[7].set_text(&dir.to_string_lossy());
    }

    pub fn invalidate_child_edits(&self) {
        for ed in &self.edits {
            ed.invalidate();
        }
    }
}
