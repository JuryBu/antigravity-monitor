//! Native opaque borderless Settings Modal with Win32 `EDIT` numeric/path inputs,
//! live transparency preview & rollback, hot-reload patch saving, and native folder picker.
//! 1:1 port of `ui/settings_window.py`.

use crate::app_state::{SharedUiState, UiAction};
use crate::canvas::{to_wide, DibCanvas, DpiScale, FontCache, HitRect};
use crate::topmost::get_virtual_screen_bounds;
use monitor_core::config::MonitorConfig;
use serde_json::{json, Map, Value};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    MoveWindow, SendMessageW, SetWindowPos, SetWindowTextW, ES_AUTOHSCROLL, SWP_NOACTIVATE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, WM_SETFONT, WS_BORDER, WS_CHILD, WS_TABSTOP,
    WS_VISIBLE,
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
    pub edits: [HWND; 8],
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
            edits: [std::ptr::null_mut(); 8],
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
            last_width: 0,
            last_height: 0,
            dragging: false,
            drag_start_screen: (0, 0),
            drag_win_start: (0, 0),
        }
    }
}

fn get_edit_text(h: HWND) -> String {
    if h.is_null() {
        return String::new();
    }
    unsafe {
        let len = GetWindowTextLengthW(h);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

fn set_edit_text(h: HWND, s: &str) {
    if h.is_null() {
        return;
    }
    let w = to_wide(s);
    unsafe {
        SetWindowTextW(h, w.as_ptr());
    }
}

impl SettingsWindowView {
    pub fn ensure_controls(&mut self, parent: HWND, dpi: DpiScale) {
        if !self.edits[0].is_null() || parent.is_null() {
            return;
        }
        let cls = to_wide("EDIT");
        let empty = to_wide("");
        let ids = [
            ID_SET_POLL,
            ID_SET_FRESH,
            ID_SET_LCTX,
            ID_SET_TPS,
            ID_SET_TTFT,
            ID_SET_PROTECT,
            ID_SET_CAP,
            ID_SET_ARCHIVE,
        ];
        let hf = self.fonts.get(dpi, true, 84, false);
        for (i, id) in ids.into_iter().enumerate() {
            unsafe {
                let h = CreateWindowExW(
                    0,
                    cls.as_ptr(),
                    empty.as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
                    0,
                    0,
                    80,
                    22,
                    parent,
                    id as _,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                if !h.is_null() {
                    SendMessageW(h, WM_SETFONT, hf as usize, 1);
                    self.edits[i] = h;
                }
            }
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

        set_edit_text(self.edits[0], &format!("{:.1}", cfg.poll_interval_ms as f64 / 1000.0));
        set_edit_text(self.edits[1], &cfg.freshness_window_sec.to_string());
        set_edit_text(self.edits[2], &(cfg.large_context_threshold / 1000).to_string());
        set_edit_text(self.edits[3], &format!("{:.0}", cfg.slow_tps_threshold));
        set_edit_text(self.edits[4], &format!("{:.0}", cfg.slow_ttft_threshold_sec));
        set_edit_text(self.edits[5], &cfg.slot_protect_age_min.to_string());
        set_edit_text(self.edits[6], &cfg.slot_cap.to_string());
        set_edit_text(self.edits[7], &cfg.slot_archive_dir);
    }

    pub fn release_resources(&mut self) {
        self.canvas.release();
        self.hit_zones.clear();
        self.visible = false;
        self.dragging = false;
        self.slider_dragging = false;
        for h in &mut self.edits {
            if !h.is_null() {
                unsafe {
                    DestroyWindow(*h);
                }
                *h = std::ptr::null_mut();
            }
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
        Ok(v.clamp(lo, hi))
    }

    fn build_save_patch(&self) -> Result<Map<String, Value>, String> {
        let poll_s = Self::parse_f64(&get_edit_text(self.edits[0]), 1.0, 30.0, "轮询间隔")?;
        let fresh = Self::parse_f64(&get_edit_text(self.edits[1]), 60.0, 900.0, "保鲜窗口")?.round() as i32;
        let lctx_k = Self::parse_f64(&get_edit_text(self.edits[2]), 30.0, 1000.0, "大上下文阈值")?.round() as i32;
        let tps = Self::parse_f64(&get_edit_text(self.edits[3]), 5.0, 200.0, "慢速 TPS")?;
        let ttft = Self::parse_f64(&get_edit_text(self.edits[4]), 5.0, 300.0, "慢速 TTFT")?;
        let protect = Self::parse_f64(&get_edit_text(self.edits[5]), 30.0, 10080.0, "子代理保护时长")?.round() as i32;
        let cap = Self::parse_f64(&get_edit_text(self.edits[6]), 0.0, 5000.0, "槽位上限")?.round() as i32;
        let archive = get_edit_text(self.edits[7]).trim().to_string();

        let mut m = Map::new();
        m.insert("window_alpha".into(), json!((self.draft_alpha_pct as f64 / 100.0).clamp(0.72, 1.0)));
        m.insert("poll_interval_ms".into(), json!((poll_s * 1000.0).round() as i32));
        m.insert("topmost".into(), json!(self.draft_topmost));
        m.insert("start_minimized".into(), json!(self.draft_start_min));
        m.insert("notifications_enabled".into(), json!(self.draft_notify));
        m.insert("freshness_window_sec".into(), json!(fresh));
        m.insert("idle_rewarm_sec".into(), json!(fresh));
        m.insert("large_context_threshold".into(), json!(lctx_k * 1000));
        m.insert("slow_tps_threshold".into(), json!(tps));
        m.insert("slow_ttft_threshold_sec".into(), json!(ttft));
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
            let (vx0, vy0, vx1, vy1) = get_virtual_screen_bounds();
            let nx = (self.drag_win_start.0 + dx).clamp(vx0 - self.last_width + 80, vx1 - 80);
            let ny = (self.drag_win_start.1 + dy).clamp(vy0, vy1 - 60);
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
        match self.hit_test(x, y) {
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

    pub fn on_mouse_up(&mut self, x: i32, y: i32) -> (Option<UiAction>, bool) {
        if self.dragging {
            self.dragging = false;
            return (None, false);
        }
        if self.slider_dragging {
            self.slider_dragging = false;
            return (None, false);
        }
        match self.hit_test(x, y) {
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
            SettingsHit::BtnSave => match self.build_save_patch() {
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
        let h = dpi.px(594);
        self.last_width = w;
        self.last_height = h;
        self.canvas.ensure_size(w, h);
        self.hit_zones.clear();

        let t = &state.theme;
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
        self.canvas.fill_round_rect(close_r.x, close_r.y, close_r.w, close_r.h, dpi.px(5), t.btn_bg, Some(t.border_soft));
        self.canvas.draw_text_single(close_r.x + dpi.px(7), close_r.y, close_r.w - dpi.px(8), close_r.h, "✕", f_bold, t.text_secondary, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::CloseBtn, rect: close_r });

        let app_w = dpi.px(136);
        let app_r = HitRect::new(close_r.x - dpi.px(8) - app_w, y + dpi.px(2), app_w, dpi.px(24));
        self.canvas.fill_round_rect(app_r.x, app_r.y, app_r.w, app_r.h, dpi.px(5), t.btn_active, Some(t.cyan));
        self.canvas.draw_text_single(app_r.x + dpi.px(8), app_r.y, app_r.w - dpi.px(12), app_r.h, "🎨 外观与壁纸工作室", f_small, t.cyan, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::OpenAppearance, rect: app_r });
        y += hdr_h + dpi.px(10);

        let cw = w - pad * 2;
        let place_edit = |h_edit: HWND, ex: i32, ey: i32, ew: i32, eh: i32| {
            if !h_edit.is_null() {
                unsafe {
                    SendMessageW(h_edit, WM_SETFONT, f_mono as usize, 0);
                    MoveWindow(h_edit, ex, ey, ew, eh, 1);
                }
            }
        };

        // Card 1: Window & General
        let c1_h = dpi.px(110);
        self.canvas.fill_round_rect(pad, y, cw, c1_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(12), y + dpi.px(7), dpi.px(220), dpi.px(18), "常规与窗口行为", f_bold, t.cyan, false);

        // Alpha slider
        let sy = y + dpi.px(32);
        self.canvas.draw_text_single(pad + dpi.px(12), sy, dpi.px(94), dpi.px(22), "窗口不透明度", f_small, t.text_secondary, false);
        let sl_x = pad + dpi.px(110);
        let sl_w = dpi.px(200);
        self.alpha_rect = HitRect::new(sl_x, sy, sl_w, dpi.px(22));
        self.canvas.fill_round_rect(sl_x, sy + dpi.px(8), sl_w, dpi.px(6), dpi.px(3), t.bar_track, None);
        let frac = ((self.draft_alpha_pct - 72) as f64 / 28.0).clamp(0.0, 1.0);
        let fill_w = (frac * sl_w as f64).round() as i32;
        self.canvas.fill_round_rect(sl_x, sy + dpi.px(8), fill_w.max(4), dpi.px(6), dpi.px(3), t.cyan, None);
        self.canvas.fill_circle((sl_x + fill_w) as f32, (sy + dpi.px(11)) as f32, dpi.px(6) as f32, t.text_primary);
        self.canvas.draw_text_single(sl_x + sl_w + dpi.px(10), sy, dpi.px(48), dpi.px(22), &format!("{}%", self.draft_alpha_pct), f_mono, t.text_primary, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::AlphaSlider, rect: self.alpha_rect });

        // Poll interval edit
        self.canvas.draw_text_single(pad + dpi.px(382), sy, dpi.px(108), dpi.px(22), "轮询间隔(秒):", f_small, t.text_secondary, true);
        place_edit(self.edits[0], pad + dpi.px(498), sy, dpi.px(78), dpi.px(22));

        // 3 Checkboxes
        let cby = y + dpi.px(68);
        let checks = [
            (SettingsHit::ToggleTopmost, "桌面置顶", self.draft_topmost, pad + dpi.px(12), dpi.px(140)),
            (SettingsHit::ToggleStartMin, "启动最小化托盘", self.draft_start_min, pad + dpi.px(172), dpi.px(170)),
            (SettingsHit::ToggleNotify, "启用桌面告警通知", self.draft_notify, pad + dpi.px(362), dpi.px(180)),
        ];
        for (hit, lbl, on, cx, ch_w) in checks {
            let r = HitRect::new(cx, cby, ch_w, dpi.px(24));
            self.canvas.fill_round_rect(cx, cby + dpi.px(4), dpi.px(16), dpi.px(16), dpi.px(3), if on { t.cyan } else { t.card_alt_bg }, Some(t.border));
            if on {
                self.canvas.draw_text_single(cx + dpi.px(3), cby + dpi.px(3), dpi.px(12), dpi.px(16), "✓", f_small, t.window_bg, false);
            }
            self.canvas.draw_text_single(cx + dpi.px(22), cby, ch_w - dpi.px(24), dpi.px(24), lbl, f_small, t.text_primary, false);
            self.hit_zones.push(SettingsHitZone { hit, rect: r });
        }
        y += c1_h + dpi.px(10);

        // Card 2: Cache & Performance Thresholds
        let c2_h = dpi.px(104);
        self.canvas.fill_round_rect(pad, y, cw, c2_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(12), y + dpi.px(7), dpi.px(260), dpi.px(18), "缓存与性能判定阈值", f_bold, t.cyan, false);

        let r1y = y + dpi.px(34);
        self.canvas.draw_text_single(pad + dpi.px(12), r1y, dpi.px(146), dpi.px(22), "缓存保鲜窗口(秒):", f_small, t.text_secondary, false);
        place_edit(self.edits[1], pad + dpi.px(162), r1y, dpi.px(96), dpi.px(22));
        self.canvas.draw_text_single(pad + dpi.px(292), r1y, dpi.px(170), dpi.px(22), "大上下文监控阈值(K):", f_small, t.text_secondary, true);
        place_edit(self.edits[2], pad + dpi.px(470), r1y, dpi.px(106), dpi.px(22));

        let r2y = y + dpi.px(68);
        self.canvas.draw_text_single(pad + dpi.px(12), r2y, dpi.px(146), dpi.px(22), "慢速 TPS 线(tok/s):", f_small, t.text_secondary, false);
        place_edit(self.edits[3], pad + dpi.px(162), r2y, dpi.px(96), dpi.px(22));
        self.canvas.draw_text_single(pad + dpi.px(292), r2y, dpi.px(170), dpi.px(22), "慢速 TTFT 线(秒):", f_small, t.text_secondary, true);
        place_edit(self.edits[4], pad + dpi.px(470), r2y, dpi.px(106), dpi.px(22));
        y += c2_h + dpi.px(10);

        // Card 3: Slots & Subagent Cleanup
        let c3_h = dpi.px(138);
        self.canvas.fill_round_rect(pad, y, cw, c3_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(12), y + dpi.px(7), dpi.px(260), dpi.px(18), "本地会话槽位与子代理清理", f_bold, t.cyan, false);

        let s1y = y + dpi.px(32);
        let auto_r = HitRect::new(pad + dpi.px(12), s1y, dpi.px(190), dpi.px(24));
        self.canvas.fill_round_rect(auto_r.x, s1y + dpi.px(4), dpi.px(16), dpi.px(16), dpi.px(3), if self.draft_auto_clean { t.cyan } else { t.card_alt_bg }, Some(t.border));
        if self.draft_auto_clean {
            self.canvas.draw_text_single(auto_r.x + dpi.px(3), s1y + dpi.px(3), dpi.px(12), dpi.px(16), "✓", f_small, t.window_bg, false);
        }
        self.canvas.draw_text_single(auto_r.x + dpi.px(22), s1y, dpi.px(164), dpi.px(24), "启用自动清理子代理", f_small, t.text_primary, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::ToggleAutoClean, rect: auto_r });

        self.canvas.draw_text_single(pad + dpi.px(208), s1y, dpi.px(104), dpi.px(22), "保护时长(分):", f_small, t.text_secondary, true);
        place_edit(self.edits[5], pad + dpi.px(316), s1y, dpi.px(70), dpi.px(22));
        self.canvas.draw_text_single(pad + dpi.px(396), s1y, dpi.px(104), dpi.px(22), "槽位上限(0无限):", f_small, t.text_secondary, true);
        place_edit(self.edits[6], pad + dpi.px(506), s1y, dpi.px(70), dpi.px(22));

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
            self.canvas.fill_round_rect(mr.x, mr.y, mr.w, mr.h, dpi.px(5), if act { t.btn_active } else { t.btn_bg }, Some(if act { t.cyan } else { t.border_soft }));
            self.canvas.draw_text_single(mr.x + dpi.px(8), mr.y, mr.w - dpi.px(12), mr.h, lbl, f_small, if act { t.cyan } else { t.text_secondary }, false);
            self.hit_zones.push(SettingsHitZone { hit: SettingsHit::CleanMode(k), rect: mr });
            mx += dpi.px(mw) + dpi.px(8);
        }

        let s3y = y + dpi.px(102);
        self.canvas.draw_text_single(pad + dpi.px(12), s3y, dpi.px(74), dpi.px(22), "归档目录:", f_small, t.text_secondary, false);
        place_edit(self.edits[7], pad + dpi.px(90), s3y, dpi.px(400), dpi.px(22));
        let br_r = HitRect::new(pad + dpi.px(498), s3y, dpi.px(78), dpi.px(22));
        self.canvas.fill_round_rect(br_r.x, br_r.y, br_r.w, br_r.h, dpi.px(5), t.btn_bg, Some(t.border_soft));
        self.canvas.draw_text_single(br_r.x + dpi.px(10), br_r.y, br_r.w - dpi.px(16), br_r.h, "浏览...", f_small, t.btn_text, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::BrowseArchive, rect: br_r });
        y += c3_h + dpi.px(10);

        // Card 4: Auto Update
        let c4_h = dpi.px(84);
        self.canvas.fill_round_rect(pad, y, cw, c4_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(12), y + dpi.px(7), dpi.px(220), dpi.px(18), "版本更新检查", f_bold, t.cyan, false);

        let u1y = y + dpi.px(30);
        let uck = HitRect::new(pad + dpi.px(12), u1y, dpi.px(200), dpi.px(22));
        self.canvas.fill_round_rect(uck.x, u1y + dpi.px(3), dpi.px(16), dpi.px(16), dpi.px(3), if self.draft_update_check { t.cyan } else { t.card_alt_bg }, Some(t.border));
        if self.draft_update_check {
            self.canvas.draw_text_single(uck.x + dpi.px(3), u1y + dpi.px(2), dpi.px(12), dpi.px(16), "✓", f_small, t.window_bg, false);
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
        self.canvas.fill_round_rect(rst.x, rst.y, rst.w, rst.h, dpi.px(6), t.btn_bg, Some(t.border_soft));
        self.canvas.draw_text_single(rst.x + dpi.px(12), rst.y, rst.w - dpi.px(20), rst.h, "恢复默认", f_bold, t.text_secondary, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::BtnResetDefaults, rect: rst });

        let save = HitRect::new(w - pad - dpi.px(120), y, dpi.px(120), bh);
        self.canvas.fill_round_rect(save.x, save.y, save.w, save.h, dpi.px(6), t.green_bg, Some(t.green));
        self.canvas.draw_text_single(save.x + dpi.px(14), save.y, save.w - dpi.px(24), save.h, "保存并生效", f_bold, t.green, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::BtnSave, rect: save });

        let cancel = HitRect::new(save.x - dpi.px(10) - dpi.px(96), y, dpi.px(96), bh);
        self.canvas.fill_round_rect(cancel.x, cancel.y, cancel.w, cancel.h, dpi.px(6), t.btn_bg, Some(t.border_soft));
        self.canvas.draw_text_single(cancel.x + dpi.px(14), cancel.y, cancel.w - dpi.px(24), cancel.h, "取消", f_bold, t.btn_text, false);
        self.hit_zones.push(SettingsHitZone { hit: SettingsHit::BtnCancel, rect: cancel });

        (w, h)
    }

    pub fn apply_browsed_archive_dir(&mut self, dir: &std::path::Path) {
        set_edit_text(self.edits[7], &dir.to_string_lossy());
    }

    pub fn invalidate_child_edits(&self) {
        for &h in &self.edits {
            if !h.is_null() {
                unsafe {
                    InvalidateRect(h, std::ptr::null(), 1);
                }
            }
        }
    }
}
