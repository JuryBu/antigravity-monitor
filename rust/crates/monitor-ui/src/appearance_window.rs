//! Native opaque borderless Appearance & Wallpaper Studio Modal.
//! Features live miniature wallpaper + theme preview, 8 theme palette cards, 8 accent presets
//! + borderless themed Win32 `EDIT` inputs, 4 procedural wallpapers + safe local image picker,
//! blur/dim/alpha sliders, border/density/capsule-segment toggles, live preview with clean cancel
//! rollback, and sanitized 17-key JSON preset import/export.
//! 1:1 port of `ui/appearance_window.py`.

use crate::app_state::{SharedUiState, UiAction};
use crate::canvas::{DibCanvas, DpiScale, FontCache, HitRect};
use crate::themed_edit::{ThemedEditControl, WindowEditBrush};
use crate::themes::{
    ensure_readable_accent, get_base_theme, resolve_effective_theme, Rgb, ACCENT_PRESETS,
    THEME_ORDER,
};
use crate::topmost::get_monitor_work_area_for_point;
use crate::wallpaper::{
    is_safe_local_io_path, is_safe_wallpaper_path, WallpaperManager, WALLPAPER_PRESETS,
};
use monitor_core::config::{
    export_appearance_preset, import_appearance_preset, normalize_hex_color, sanitize_config_value,
    MonitorConfig,
};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use windows_sys::Win32::Foundation::{HWND, LRESULT, RECT};
use windows_sys::Win32::Graphics::Gdi::HDC;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
};

pub const ID_APP_ACCENT_EDIT: isize = 3301;
pub const ID_APP_SUBTITLE_EDIT: isize = 3302;
const MAX_PRESET_JSON_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppearanceHit {
    None,
    HeaderDrag,
    CloseBtn,
    Theme(&'static str),
    Accent(&'static str),
    WpSource(&'static str),
    WpPreset(&'static str),
    PickWpFile,
    ClearWpFile,
    WpMode(&'static str),
    WpAnchor(&'static str),
    SliderBlur,
    SliderDim,
    SliderAlpha,
    ToggleWpTint,
    BorderStyle(&'static str),
    Density(&'static str),
    ToggleBarTps,
    ToggleBarFresh,
    ToggleBarAcc,
    ToggleBarSteps,
    BtnExportPreset,
    BtnImportPreset,
    BtnResetDefaults,
    BtnCancel,
    BtnSave,
}

#[derive(Debug, Clone)]
pub struct AppearanceHitZone {
    pub hit: AppearanceHit,
    pub rect: HitRect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveSlider {
    None,
    Blur,
    Dim,
    Alpha,
}

pub struct AppearanceWindowView {
    pub hwnd: HWND,
    pub visible: bool,
    pub accent_edit: ThemedEditControl,
    pub subtitle_edit: ThemedEditControl,
    pub edit_brush: WindowEditBrush,
    pub draft: MonitorConfig,
    pub mini_wp_mgr: WallpaperManager,
    pub status_msg: String,
    pub status_is_err: bool,
    pub blur_rect: HitRect,
    pub dim_rect: HitRect,
    pub alpha_rect: HitRect,
    active_slider: ActiveSlider,
    pub canvas: DibCanvas,
    pub fonts: FontCache,
    pub hit_zones: Vec<AppearanceHitZone>,
    pub hover_hit: AppearanceHit,
    pub pressed_hit: AppearanceHit,
    pub last_width: i32,
    pub last_height: i32,
    pub dragging: bool,
    pub drag_start_screen: (i32, i32),
    pub drag_win_start: (i32, i32),
    pub suppress_edit_change: bool,
}

impl Default for AppearanceWindowView {
    fn default() -> Self {
        let mut mini_wp_mgr = WallpaperManager::default();
        // Keep decoded source cached while studio sliders (blur/dim/anchor) are dragged live!
        mini_wp_mgr.retain_source = true;
        Self {
            hwnd: std::ptr::null_mut(),
            visible: false,
            accent_edit: ThemedEditControl::default(),
            subtitle_edit: ThemedEditControl::default(),
            edit_brush: WindowEditBrush::default(),
            draft: MonitorConfig::default(),
            mini_wp_mgr,
            status_msg: String::new(),
            status_is_err: false,
            blur_rect: HitRect::new(0, 0, 0, 0),
            dim_rect: HitRect::new(0, 0, 0, 0),
            alpha_rect: HitRect::new(0, 0, 0, 0),
            active_slider: ActiveSlider::None,
            canvas: DibCanvas::default(),
            fonts: FontCache::default(),
            hit_zones: Vec::new(),
            hover_hit: AppearanceHit::None,
            pressed_hit: AppearanceHit::None,
            last_width: 0,
            last_height: 0,
            dragging: false,
            drag_start_screen: (0, 0),
            drag_win_start: (0, 0),
            suppress_edit_change: false,
        }
    }
}

impl AppearanceWindowView {
    pub fn ensure_controls(&mut self, parent: HWND, dpi: DpiScale) {
        if self.accent_edit.is_created() || parent.is_null() {
            return;
        }
        let f_mono = self.fonts.get(dpi, true, 82, false);
        let f_ui = self.fonts.get(dpi, false, 82, false);
        self.accent_edit = ThemedEditControl::create(parent, ID_APP_ACCENT_EDIT, f_mono, Some(7));
        self.subtitle_edit = ThemedEditControl::create(parent, ID_APP_SUBTITLE_EDIT, f_ui, Some(40));
    }

    pub fn load_from_config(&mut self, cfg: &MonitorConfig) {
        self.draft = cfg.clone();
        self.status_msg.clear();
        self.status_is_err = false;
        self.suppress_edit_change = true;
        self.accent_edit.set_text(&self.draft.accent_color);
        self.subtitle_edit.set_text(&self.draft.custom_subtitle);
        self.suppress_edit_change = false;
    }

    pub fn cancel_interaction(&mut self) {
        self.dragging = false;
        self.active_slider = ActiveSlider::None;
        self.pressed_hit = AppearanceHit::None;
    }

    pub fn has_active_capture(&self) -> bool {
        self.dragging
            || self.active_slider != ActiveSlider::None
            || self.pressed_hit != AppearanceHit::None
    }

    pub fn handle_ctlcolor_edit(&self, hdc: HDC) -> LRESULT {
        self.edit_brush.handle_ctlcolor(hdc)
    }

    pub fn current_is_dark(&self) -> bool {
        !get_base_theme(&self.draft.theme).is_light
    }

    pub fn sync_edits(&mut self) -> Option<UiAction> {
        if self.suppress_edit_change {
            return None;
        }
        let mut changed = false;
        let raw_acc = self.accent_edit.text();
        let trimmed_acc = raw_acc.trim();
        let norm_acc = if trimmed_acc.is_empty() {
            String::new()
        } else {
            normalize_hex_color(trimmed_acc)
        };
        if (trimmed_acc.is_empty() || !norm_acc.is_empty()) && norm_acc != self.draft.accent_color {
            self.draft.accent_color = norm_acc;
            changed = true;
        }
        let sub: String = self.subtitle_edit.text().trim().chars().take(40).collect();
        if sub != self.draft.custom_subtitle {
            self.draft.custom_subtitle = sub;
            changed = true;
        }
        if changed {
            Some(UiAction::PreviewAppearance(Some(self.draft.clone())))
        } else {
            None
        }
    }

    pub fn release_resources(&mut self) {
        self.canvas.release();
        self.fonts.clear();
        self.mini_wp_mgr.clear_all();
        self.hit_zones.clear();
        self.edit_brush.release();
        self.visible = false;
        self.dragging = false;
        self.active_slider = ActiveSlider::None;
        self.pressed_hit = AppearanceHit::None;
        self.hover_hit = AppearanceHit::None;
        self.accent_edit.destroy();
        self.subtitle_edit.destroy();
    }

    fn build_save_patch(&self) -> Map<String, Value> {
        let d = &self.draft;
        let mut m = Map::new();
        m.insert("theme".into(), json!(d.theme));
        m.insert("accent_color".into(), json!(d.accent_color));
        m.insert("wallpaper_source".into(), json!(d.wallpaper_source));
        m.insert("wallpaper_preset".into(), json!(d.wallpaper_preset));
        m.insert("wallpaper_path".into(), json!(d.wallpaper_path));
        m.insert("wallpaper_mode".into(), json!(d.wallpaper_mode));
        m.insert("wallpaper_blur".into(), json!(d.wallpaper_blur));
        m.insert("wallpaper_dim".into(), json!(d.wallpaper_dim));
        m.insert("wallpaper_anchor".into(), json!(d.wallpaper_anchor));
        m.insert("wallpaper_tint_cards".into(), json!(d.wallpaper_tint_cards));
        m.insert("border_style".into(), json!(d.border_style));
        m.insert("ui_density".into(), json!(d.ui_density));
        m.insert("custom_subtitle".into(), json!(d.custom_subtitle));
        m.insert("bar_show_tps".into(), json!(d.bar_show_tps));
        m.insert("bar_show_freshness".into(), json!(d.bar_show_freshness));
        m.insert("bar_show_account".into(), json!(d.bar_show_account));
        m.insert("bar_show_steps".into(), json!(d.bar_show_steps));
        m.insert("window_alpha".into(), json!(d.window_alpha));
        m
    }

    fn apply_slider_at(&mut self, x: i32) {
        match self.active_slider {
            ActiveSlider::Blur => {
                let f = ((x - self.blur_rect.x) as f64 / self.blur_rect.w.max(1) as f64).clamp(0.0, 1.0);
                self.draft.wallpaper_blur = (f * 16.0).round() as i32;
            }
            ActiveSlider::Dim => {
                let f = ((x - self.dim_rect.x) as f64 / self.dim_rect.w.max(1) as f64).clamp(0.0, 1.0);
                self.draft.wallpaper_dim = (f * 90.0).round() as i32;
            }
            ActiveSlider::Alpha => {
                let f = ((x - self.alpha_rect.x) as f64 / self.alpha_rect.w.max(1) as f64).clamp(0.0, 1.0);
                self.draft.window_alpha = ((72.0 + f * 28.0).round() / 100.0).clamp(0.72, 1.0);
            }
            ActiveSlider::None => {}
        }
    }

    pub fn hit_test(&self, x: i32, y: i32) -> AppearanceHit {
        for z in self.hit_zones.iter().rev() {
            if z.rect.contains(x, y) {
                return z.hit.clone();
            }
        }
        AppearanceHit::None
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
        if self.active_slider != ActiveSlider::None {
            self.apply_slider_at(x);
            return (Some(UiAction::PreviewAppearance(Some(self.draft.clone()))), true);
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
            AppearanceHit::HeaderDrag if !self.hwnd.is_null() => {
                let mut rc: RECT = unsafe { std::mem::zeroed() };
                unsafe {
                    GetWindowRect(self.hwnd, &mut rc);
                }
                self.dragging = true;
                self.drag_start_screen = (screen_x, screen_y);
                self.drag_win_start = (rc.left, rc.top);
                (None, false)
            }
            AppearanceHit::SliderBlur => {
                self.active_slider = ActiveSlider::Blur;
                self.apply_slider_at(x);
                (Some(UiAction::PreviewAppearance(Some(self.draft.clone()))), true)
            }
            AppearanceHit::SliderDim => {
                self.active_slider = ActiveSlider::Dim;
                self.apply_slider_at(x);
                (Some(UiAction::PreviewAppearance(Some(self.draft.clone()))), true)
            }
            AppearanceHit::SliderAlpha => {
                self.active_slider = ActiveSlider::Alpha;
                self.apply_slider_at(x);
                (Some(UiAction::PreviewAppearance(Some(self.draft.clone()))), true)
            }
            _ => (None, false),
        }
    }

    pub fn on_mouse_up(&mut self, x: i32, y: i32) -> (Option<UiAction>, bool) {
        let pressed = std::mem::replace(&mut self.pressed_hit, AppearanceHit::None);
        if self.dragging {
            self.dragging = false;
            return (None, false);
        }
        if self.active_slider != ActiveSlider::None {
            self.active_slider = ActiveSlider::None;
            return (None, false);
        }
        let hit = self.hit_test(x, y);
        if pressed != AppearanceHit::None && hit != pressed {
            return (None, false);
        }
        match hit {
            AppearanceHit::CloseBtn | AppearanceHit::BtnCancel => {
                self.visible = false;
                return (Some(UiAction::PreviewAppearance(None)), true);
            }
            AppearanceHit::Theme(k) => {
                self.draft.theme = k.to_string();
            }
            AppearanceHit::Accent(hex) => {
                self.draft.accent_color = hex.to_string();
                self.suppress_edit_change = true;
                self.accent_edit.set_text(hex);
                self.suppress_edit_change = false;
            }
            AppearanceHit::WpSource(s) => {
                self.draft.wallpaper_source = s.to_string();
                if s != "file" {
                    self.status_is_err = false;
                    if self.status_msg.contains("壁纸") {
                        self.status_msg.clear();
                    }
                }
            }
            AppearanceHit::WpPreset(p) => {
                self.draft.wallpaper_source = "preset".to_string();
                self.draft.wallpaper_preset = p.to_string();
            }
            AppearanceHit::PickWpFile => {
                return (Some(UiAction::PickAppearanceWallpaper), false);
            }
            AppearanceHit::ClearWpFile => {
                self.draft.wallpaper_path.clear();
                if self.draft.wallpaper_source == "file" {
                    self.draft.wallpaper_source = "none".to_string();
                }
            }
            AppearanceHit::WpMode(m) => {
                self.draft.wallpaper_mode = m.to_string();
            }
            AppearanceHit::WpAnchor(a) => {
                self.draft.wallpaper_anchor = a.to_string();
            }
            AppearanceHit::ToggleWpTint => {
                self.draft.wallpaper_tint_cards = !self.draft.wallpaper_tint_cards;
            }
            AppearanceHit::BorderStyle(b) => {
                self.draft.border_style = b.to_string();
            }
            AppearanceHit::Density(d) => {
                self.draft.ui_density = d.to_string();
            }
            AppearanceHit::ToggleBarTps => {
                self.draft.bar_show_tps = !self.draft.bar_show_tps;
            }
            AppearanceHit::ToggleBarFresh => {
                self.draft.bar_show_freshness = !self.draft.bar_show_freshness;
            }
            AppearanceHit::ToggleBarAcc => {
                self.draft.bar_show_account = !self.draft.bar_show_account;
            }
            AppearanceHit::ToggleBarSteps => {
                self.draft.bar_show_steps = !self.draft.bar_show_steps;
            }
            AppearanceHit::BtnExportPreset => {
                return (Some(UiAction::ExportAppearancePreset), false);
            }
            AppearanceHit::BtnImportPreset => {
                return (Some(UiAction::ImportAppearancePreset), false);
            }
            AppearanceHit::BtnResetDefaults => {
                // Reset ONLY the 18 appearance fields; preserve topmost, poll_interval_ms, slots, etc.!
                let def = MonitorConfig::default();
                let mut next = self.draft.clone();
                next.theme = def.theme;
                next.accent_color = def.accent_color;
                next.wallpaper_source = def.wallpaper_source;
                next.wallpaper_preset = def.wallpaper_preset;
                next.wallpaper_path = def.wallpaper_path;
                next.wallpaper_mode = def.wallpaper_mode;
                next.wallpaper_blur = def.wallpaper_blur;
                next.wallpaper_dim = def.wallpaper_dim;
                next.wallpaper_anchor = def.wallpaper_anchor;
                next.wallpaper_tint_cards = def.wallpaper_tint_cards;
                next.border_style = def.border_style;
                next.ui_density = def.ui_density;
                next.custom_subtitle = def.custom_subtitle;
                next.bar_show_tps = def.bar_show_tps;
                next.bar_show_freshness = def.bar_show_freshness;
                next.bar_show_account = def.bar_show_account;
                next.bar_show_steps = def.bar_show_steps;
                next.window_alpha = def.window_alpha;
                self.load_from_config(&next);
                self.status_msg = "已恢复默认外观，点保存生效".to_string();
                self.status_is_err = false;
            }
            AppearanceHit::BtnSave => {
                let raw_acc = self.accent_edit.text();
                if !raw_acc.trim().is_empty() && normalize_hex_color(raw_acc.trim()).is_empty() {
                    self.status_msg = "自定义主色格式无效，请输入 #RRGGBB（例如 #60D5FA）或留空".to_string();
                    self.status_is_err = true;
                    return (None, true);
                }
                let _ = self.sync_edits();
                let patch = self.build_save_patch();
                self.visible = false;
                return (Some(UiAction::SaveConfigPatch(patch)), true);
            }
            _ => return (None, false),
        }
        (Some(UiAction::PreviewAppearance(Some(self.draft.clone()))), true)
    }

    pub fn apply_picked_wallpaper(&mut self, p: &Path) -> Option<UiAction> {
        let s = p.to_string_lossy().to_string();
        match is_safe_wallpaper_path(&s) {
            Ok(()) => {
                self.draft.wallpaper_source = "file".to_string();
                self.draft.wallpaper_path = s;
                self.status_msg = "已载入本地壁纸并实时预览".to_string();
                self.status_is_err = false;
                Some(UiAction::PreviewAppearance(Some(self.draft.clone())))
            }
            Err(err) => {
                self.status_msg = err.to_string();
                self.status_is_err = true;
                None
            }
        }
    }

    pub fn export_preset_to(&mut self, p: &Path) {
        let ps = p.to_string_lossy();
        if let Err(msg) = is_safe_local_io_path(&ps, false) {
            self.status_msg = format!("导出路径不合法: {msg}");
            self.status_is_err = true;
            return;
        }
        let payload = export_appearance_preset(&self.draft);
        let txt = serde_json::to_string_pretty(&payload).unwrap_or_default();
        match fs::write(p, txt) {
            Ok(()) => {
                self.status_msg = "已导出脱敏外观预设（不含本地路径）".to_string();
                self.status_is_err = false;
            }
            Err(e) => {
                self.status_msg = format!("导出失败: {e}");
                self.status_is_err = true;
            }
        }
    }

    pub fn import_preset_from(&mut self, p: &Path) -> Option<UiAction> {
        let ps = p.to_string_lossy();
        if let Err(msg) = is_safe_local_io_path(&ps, true) {
            self.status_msg = format!("预设路径不合法: {msg}");
            self.status_is_err = true;
            return None;
        }
        let ok_meta = fs::symlink_metadata(p)
            .ok()
            .filter(|m| !m.file_type().is_symlink() && m.is_file() && m.len() <= MAX_PRESET_JSON_BYTES);
        if ok_meta.is_none() {
            self.status_msg = "预设文件无效或超过 256 KB 上限".to_string();
            self.status_is_err = true;
            return None;
        }
        let raw = match fs::read_to_string(p) {
            Ok(s) => s,
            Err(e) => {
                self.status_msg = format!("读取预设文件失败: {e}");
                self.status_is_err = true;
                return None;
            }
        };
        let clean_raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        match serde_json::from_str::<Value>(clean_raw)
            .ok()
            .and_then(|v| import_appearance_preset(&v).ok())
        {
            Some(patch) => {
                let mut cur_val = serde_json::to_value(&self.draft).unwrap_or(Value::Null);
                if let Some(obj) = cur_val.as_object_mut() {
                    for (k, v) in patch {
                        obj.insert(k, v);
                    }
                }
                let merged = sanitize_config_value(&cur_val);
                self.load_from_config(&merged);
                self.status_msg = "已导入外观预设并实时预览".to_string();
                self.status_is_err = false;
                Some(UiAction::PreviewAppearance(Some(self.draft.clone())))
            }
            None => {
                self.status_msg = "预设 JSON 格式不兼容或字段无效".to_string();
                self.status_is_err = true;
                None
            }
        }
    }

    pub fn invalidate_child_edits(&self) {
        self.accent_edit.invalidate();
        self.subtitle_edit.invalidate();
    }

    pub fn render(&mut self, dpi: DpiScale, _state: &SharedUiState) -> (i32, i32) {
        let w = dpi.px(860);
        let h = dpi.px(652);
        self.last_width = w;
        self.last_height = h;
        self.canvas.ensure_size(w, h);
        self.hit_zones.clear();

        let base_t = get_base_theme(&self.draft.theme);
        if self.draft.wallpaper_source == "none" {
            self.mini_wp_mgr.release_pixel_buffers();
        }
        let wp_tint = if self.draft.wallpaper_source != "none" && self.draft.wallpaper_tint_cards {
            self.mini_wp_mgr.extract_accent(
                &self.draft.wallpaper_source,
                &self.draft.wallpaper_preset,
                &self.draft.wallpaper_path,
                base_t.is_light,
            )
        } else {
            String::new()
        };
        let t = resolve_effective_theme(
            &self.draft.theme,
            &self.draft.accent_color,
            &wp_tint,
            &self.draft.border_style,
        );
        // Sync this studio window's OWN edit brush so live light/dark previews never bleed into Settings/Slots!
        self.edit_brush.sync(&t);

        self.canvas.clear(t.window_bg);
        self.canvas.stroke_rect(0, 0, w, h, t.border);

        let pad = dpi.px(14);
        let f_title = self.fonts.get(dpi, false, 102, true);
        let f_bold = self.fonts.get(dpi, false, 86, true);
        let f_small = self.fonts.get(dpi, false, 78, false);
        let f_mono = self.fonts.get(dpi, true, 80, false);

        let mut y = dpi.px(10);
        let hdr_h = dpi.px(28);
        self.hit_zones.push(AppearanceHitZone {
            hit: AppearanceHit::HeaderDrag,
            rect: HitRect::new(pad, y, w - pad * 2, hdr_h),
        });
        self.canvas.draw_text_single(pad, y, dpi.px(320), hdr_h, "🎨 外观与壁纸工作室", f_title, t.text_primary, false);
        let close_w = dpi.px(26);
        let close_r = HitRect::new(w - pad - close_w, y + dpi.px(2), close_w, dpi.px(24));
        let close_bg = if self.hover_hit == AppearanceHit::CloseBtn { t.red_bg } else { t.btn_bg };
        let close_fg = if self.hover_hit == AppearanceHit::CloseBtn { t.red } else { t.text_secondary };
        self.canvas.fill_round_rect(close_r.x, close_r.y, close_r.w, close_r.h, dpi.px(5), close_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(close_r.x, close_r.y, close_r.w, close_r.h, "✕", f_bold, close_fg);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::CloseBtn, rect: close_r });
        y += hdr_h + dpi.px(8);

        let col_gap = dpi.px(12);
        let left_w = dpi.px(420);
        let right_x = pad + left_w + col_gap;
        let right_w = w - pad - right_x;
        let top_y = y;

        // LEFT COLUMN: 1) Live Miniature Preview Card
        let prev_h = dpi.px(154);
        self.canvas.fill_round_rect(pad, y, left_w, prev_h, dpi.px(8), t.panel_bg, Some(t.border));
        if self.draft.wallpaper_source != "none" {
            let inset = dpi.px(4);
            let wp_h = if self.draft.wallpaper_mode == "banner" {
                dpi.px(88) as u32
            } else {
                (prev_h - inset * 2).max(16) as u32
            };
            if let Some(buf) = self.mini_wp_mgr.render_composed(
                &self.draft.wallpaper_source,
                &self.draft.wallpaper_preset,
                &self.draft.wallpaper_path,
                &self.draft.wallpaper_mode,
                (left_w - inset * 2).max(32) as u32,
                wp_h,
                self.draft.wallpaper_blur,
                self.draft.wallpaper_dim,
                &self.draft.wallpaper_anchor,
                &t,
                dpi.px(54) as u32,
            ) {
                self.canvas.blit_rgb_buffer(pad + inset, y + inset, buf);
            } else if !self.mini_wp_mgr.last_error.is_empty() && !self.status_is_err {
                self.status_msg = format!("壁纸加载提示: {}", self.mini_wp_mgr.last_error);
                self.status_is_err = true;
            }
        }
        // Miniature capsule + cards overlay inside preview
        let mc_x = pad + dpi.px(12);
        let mc_y = y + dpi.px(10);
        self.canvas.fill_round_rect(mc_x, mc_y, left_w - dpi.px(24), dpi.px(26), dpi.px(6), t.window_bg, Some(t.border));
        self.canvas.fill_circle((mc_x + dpi.px(12)) as f32, (mc_y + dpi.px(13)) as f32, dpi.px(4) as f32, t.green);
        self.canvas.draw_text_single(mc_x + dpi.px(22), mc_y, left_w - dpi.px(60), dpi.px(26), "T0 健康 · 缓存 98.6% · 142 t/s · 保鲜 3:12", f_small, t.text_primary, false);
        let sub_preview = if self.draft.custom_subtitle.is_empty() {
            format!("实时效果预览 · {} ({}%)", t.display_name, (self.draft.window_alpha * 100.0).round() as i32)
        } else {
            self.draft.custom_subtitle.clone()
        };
        self.canvas.fill_round_rect(mc_x, y + dpi.px(88), left_w - dpi.px(24), dpi.px(54), dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(mc_x + dpi.px(10), y + dpi.px(94), left_w - dpi.px(44), dpi.px(18), &sub_preview, f_bold, t.cyan, false);
        self.canvas.draw_text_single(mc_x + dpi.px(10), y + dpi.px(116), left_w - dpi.px(44), dpi.px(18), "对话卡片着色、点缀色与边框效果实时联动", f_small, t.text_secondary, false);
        y += prev_h + dpi.px(10);

        // LEFT COLUMN: 2) 8 Theme Matrix Card (4x2)
        let th_h = dpi.px(166);
        self.canvas.fill_round_rect(pad, y, left_w, th_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(10), y + dpi.px(6), dpi.px(200), dpi.px(18), "8 套内置主题矩阵", f_bold, t.cyan, false);
        let tile_gap = dpi.px(6);
        let tile_w = (left_w - dpi.px(20) - tile_gap * 3) / 4;
        let tile_h = dpi.px(60);
        for (i, &tk) in THEME_ORDER.iter().enumerate() {
            let col = (i % 4) as i32;
            let row = (i / 4) as i32;
            let tx = pad + dpi.px(10) + col * (tile_w + tile_gap);
            let ty = y + dpi.px(30) + row * (tile_h + tile_gap);
            let pt = get_base_theme(tk);
            let act = self.draft.theme == tk;
            let hov = self.hover_hit == AppearanceHit::Theme(tk);
            let tr = HitRect::new(tx, ty, tile_w, tile_h);
            self.canvas.fill_round_rect(tx, ty, tile_w, tile_h, dpi.px(6), pt.panel_bg, Some(if act || hov { t.cyan } else { pt.border }));
            self.canvas.fill_circle((tx + dpi.px(12)) as f32, (ty + dpi.px(14)) as f32, dpi.px(4) as f32, pt.cyan);
            self.canvas.fill_circle((tx + dpi.px(24)) as f32, (ty + dpi.px(14)) as f32, dpi.px(4) as f32, pt.green);
            self.canvas.fill_circle((tx + dpi.px(36)) as f32, (ty + dpi.px(14)) as f32, dpi.px(4) as f32, pt.pink_accent);
            self.canvas.draw_text_single(tx + dpi.px(8), ty + dpi.px(24), tile_w - dpi.px(12), dpi.px(16), &pt.short_name, f_bold, pt.text_primary, false);
            self.canvas.draw_text_single(tx + dpi.px(8), ty + dpi.px(41), tile_w - dpi.px(12), dpi.px(14), if pt.is_light { "浅色" } else { "深色" }, f_small, pt.text_muted, false);
            self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::Theme(tk), rect: tr });
        }
        y += th_h + dpi.px(10);

        // LEFT COLUMN: 3) Accent Color Card
        let acc_h = dpi.px(124);
        self.canvas.fill_round_rect(pad, y, left_w, acc_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(pad + dpi.px(10), y + dpi.px(6), dpi.px(240), dpi.px(18), "点缀主色（自动 WCAG 对比度守护）", f_bold, t.cyan, false);
        let sw_w = (left_w - dpi.px(20) - dpi.px(6) * 3) / 4;
        for (i, &(hex, name)) in ACCENT_PRESETS.iter().enumerate() {
            let col = (i % 4) as i32;
            let row = (i / 4) as i32;
            let sx = pad + dpi.px(10) + col * (sw_w + dpi.px(6));
            let sy = y + dpi.px(28) + row * dpi.px(28);
            let sr = HitRect::new(sx, sy, sw_w, dpi.px(24));
            let act = self.draft.accent_color.eq_ignore_ascii_case(hex);
            let hov = self.hover_hit == AppearanceHit::Accent(hex);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            self.canvas.fill_round_rect(sx, sy, sw_w, dpi.px(24), dpi.px(5), bg, Some(if act || hov { t.cyan } else { t.border_soft }));
            let dot_col = if hex.is_empty() { t.cyan } else { Rgb::from_hex(hex) };
            self.canvas.fill_circle((sx + dpi.px(11)) as f32, (sy + dpi.px(12)) as f32, dpi.px(4) as f32, dot_col);
            self.canvas.draw_text_single(sx + dpi.px(20), sy, sw_w - dpi.px(24), dpi.px(24), name, f_small, t.text_primary, false);
            self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::Accent(hex), rect: sr });
        }
        let ay = y + dpi.px(88);
        self.canvas.draw_text_single(pad + dpi.px(10), ay, dpi.px(116), dpi.px(24), "自定义 #RRGGBB:", f_small, t.text_secondary, false);
        self.accent_edit.layout(
            &mut self.canvas,
            dpi,
            HitRect::new(pad + dpi.px(130), ay, dpi.px(116), dpi.px(24)),
            f_mono,
            &t,
        );

        // RIGHT COLUMN: 1) Wallpaper Engine Card
        let mut ry = top_y;
        let wp_h = dpi.px(268);
        self.canvas.fill_round_rect(right_x, ry, right_w, wp_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(right_x + dpi.px(10), ry + dpi.px(6), dpi.px(220), dpi.px(18), "壁纸工作室（本地图片 / 内置艺术）", f_bold, t.cyan, false);

        // Source row
        let mut sx = right_x + dpi.px(10);
        let s_y = ry + dpi.px(28);
        for &(k, lbl, bw) in &[("none", "无壁纸", 66), ("preset", "内置艺术", 74), ("file", "本地图片", 74)] {
            let r = HitRect::new(sx, s_y, dpi.px(bw), dpi.px(24));
            let act = self.draft.wallpaper_source == k;
            let hov = self.hover_hit == AppearanceHit::WpSource(k);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            self.canvas.fill_round_rect(r.x, r.y, r.w, r.h, dpi.px(5), bg, Some(if act || hov { t.cyan } else { t.border_soft }));
            self.canvas.draw_text_centered(r.x, r.y, r.w, r.h, lbl, f_small, if act { t.cyan } else { t.text_secondary });
            self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::WpSource(k), rect: r });
            sx += dpi.px(bw) + dpi.px(6);
        }

        // 4 Presets row (WCAG readable accent on light & dark themes!)
        let p_y = ry + dpi.px(58);
        let pw = (right_w - dpi.px(20) - dpi.px(6) * 3) / 4;
        for (i, &(pk, plbl, phex)) in WALLPAPER_PRESETS.iter().enumerate() {
            let px = right_x + dpi.px(10) + (i as i32) * (pw + dpi.px(6));
            let pr = HitRect::new(px, p_y, pw, dpi.px(24));
            let act = self.draft.wallpaper_source == "preset" && self.draft.wallpaper_preset == pk;
            let hov = self.hover_hit == AppearanceHit::WpPreset(pk);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            let accent = ensure_readable_accent(Rgb::from_hex(phex), bg, t.is_light, 4.5);
            self.canvas.fill_round_rect(pr.x, pr.y, pr.w, pr.h, dpi.px(5), bg, Some(if act || hov { accent } else { t.border_soft }));
            self.canvas.draw_text_centered(pr.x, pr.y, pr.w, pr.h, plbl, f_small, if act { accent } else { t.text_secondary });
            self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::WpPreset(pk), rect: pr });
        }

        // Local file picker row
        let f_y = ry + dpi.px(88);
        let pick_r = HitRect::new(right_x + dpi.px(10), f_y, dpi.px(88), dpi.px(24));
        let pick_bg = if self.hover_hit == AppearanceHit::PickWpFile { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(pick_r.x, pick_r.y, pick_r.w, pick_r.h, dpi.px(5), pick_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(pick_r.x, pick_r.y, pick_r.w, pick_r.h, "选择图片...", f_small, t.btn_text);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::PickWpFile, rect: pick_r });

        let clr_r = HitRect::new(right_x + right_w - dpi.px(56), f_y, dpi.px(46), dpi.px(24));
        let clr_bg = if self.hover_hit == AppearanceHit::ClearWpFile { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(clr_r.x, clr_r.y, clr_r.w, clr_r.h, dpi.px(5), clr_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(clr_r.x, clr_r.y, clr_r.w, clr_r.h, "清除", f_small, t.text_muted);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::ClearWpFile, rect: clr_r });

        let wp_disp = if self.draft.wallpaper_path.is_empty() {
            "未选择本地图片（支持 PNG/JPG/WEBP/BMP）".to_string()
        } else {
            Path::new(&self.draft.wallpaper_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| self.draft.wallpaper_path.clone())
        };
        self.canvas.draw_text_single(pick_r.x + pick_r.w + dpi.px(8), f_y, clr_r.x - pick_r.x - pick_r.w - dpi.px(14), dpi.px(24), &wp_disp, f_small, t.text_secondary, false);

        // Mode & Anchor row
        let m_y = ry + dpi.px(118);
        let mut mx = right_x + dpi.px(10);
        for &(k, lbl, mw) in &[("banner", "顶部横幅", 68), ("showcase", "橱窗半景", 68), ("backdrop", "全背景", 56)] {
            let r = HitRect::new(mx, m_y, dpi.px(mw), dpi.px(22));
            let act = self.draft.wallpaper_mode == k;
            let hov = self.hover_hit == AppearanceHit::WpMode(k);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            self.canvas.fill_round_rect(r.x, r.y, r.w, r.h, dpi.px(5), bg, Some(if act || hov { t.cyan } else { t.border_soft }));
            self.canvas.draw_text_centered(r.x, r.y, r.w, r.h, lbl, f_small, if act { t.cyan } else { t.text_secondary });
            self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::WpMode(k), rect: r });
            mx += dpi.px(mw) + dpi.px(5);
        }
        mx += dpi.px(8);
        for &(k, lbl, aw) in &[("top", "顶", 34), ("center", "中", 34), ("bottom", "底", 34)] {
            let r = HitRect::new(mx, m_y, dpi.px(aw), dpi.px(22));
            let act = self.draft.wallpaper_anchor == k;
            let hov = self.hover_hit == AppearanceHit::WpAnchor(k);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            self.canvas.fill_round_rect(r.x, r.y, r.w, r.h, dpi.px(5), bg, Some(if act || hov { t.cyan } else { t.border_soft }));
            self.canvas.draw_text_centered(r.x, r.y, r.w, r.h, lbl, f_small, if act { t.cyan } else { t.text_secondary });
            self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::WpAnchor(k), rect: r });
            mx += dpi.px(aw) + dpi.px(4);
        }

        // 3 Sliders (Blur, Dim, Alpha)
        let draw_slider = |canvas: &mut DibCanvas, sy: i32, lbl: &str, frac: f64, val_txt: &str| -> HitRect {
            canvas.draw_text_single(right_x + dpi.px(10), sy, dpi.px(74), dpi.px(22), lbl, f_small, t.text_secondary, false);
            let sx = right_x + dpi.px(88);
            let sw = right_w - dpi.px(148);
            canvas.fill_round_rect(sx, sy + dpi.px(8), sw, dpi.px(6), dpi.px(3), t.bar_track, None);
            let fw = (frac.clamp(0.0, 1.0) * sw as f64).round() as i32;
            canvas.fill_round_rect(sx, sy + dpi.px(8), fw.max(4), dpi.px(6), dpi.px(3), t.cyan, None);
            canvas.fill_circle((sx + fw) as f32, (sy + dpi.px(11)) as f32, dpi.px(5) as f32, t.text_primary);
            canvas.draw_text_single(sx + sw + dpi.px(8), sy, dpi.px(46), dpi.px(22), val_txt, f_mono, t.text_primary, false);
            HitRect::new(sx, sy, sw, dpi.px(22))
        };
        self.blur_rect = draw_slider(&mut self.canvas, ry + dpi.px(150), "模糊半径", self.draft.wallpaper_blur as f64 / 16.0, &format!("{}px", self.draft.wallpaper_blur));
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::SliderBlur, rect: self.blur_rect });
        self.dim_rect = draw_slider(&mut self.canvas, ry + dpi.px(178), "压暗遮罩", self.draft.wallpaper_dim as f64 / 90.0, &format!("{}%", self.draft.wallpaper_dim));
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::SliderDim, rect: self.dim_rect });
        let apct = (self.draft.window_alpha * 100.0).round() as i32;
        self.alpha_rect = draw_slider(&mut self.canvas, ry + dpi.px(206), "窗口透明", ((apct - 72) as f64 / 28.0).clamp(0.0, 1.0), &format!("{apct}%"));
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::SliderAlpha, rect: self.alpha_rect });

        // Tint cards checkbox
        let tint_y = ry + dpi.px(236);
        let tint_r = HitRect::new(right_x + dpi.px(10), tint_y, dpi.px(220), dpi.px(22));
        let tint_bdr = if self.hover_hit == AppearanceHit::ToggleWpTint { t.cyan } else { t.border };
        self.canvas.fill_round_rect(tint_r.x, tint_y + dpi.px(3), dpi.px(16), dpi.px(16), dpi.px(3), if self.draft.wallpaper_tint_cards { t.cyan } else { t.card_alt_bg }, Some(tint_bdr));
        if self.draft.wallpaper_tint_cards {
            self.canvas.draw_text_centered(tint_r.x, tint_y + dpi.px(3), dpi.px(16), dpi.px(16), "✓", f_small, t.window_bg);
        }
        self.canvas.draw_text_single(tint_r.x + dpi.px(22), tint_y, dpi.px(196), dpi.px(22), "提取壁纸主色自动润色卡片", f_small, t.text_primary, false);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::ToggleWpTint, rect: tint_r });

        ry += wp_h + dpi.px(10);

        // RIGHT COLUMN: 2) Border, Density, Subtitle & Capsule Segments Card
        let st_h = dpi.px(186);
        self.canvas.fill_round_rect(right_x, ry, right_w, st_h, dpi.px(6), t.card_bg, Some(t.border_soft));
        self.canvas.draw_text_single(right_x + dpi.px(10), ry + dpi.px(6), dpi.px(240), dpi.px(18), "边框、布局密度与顶栏分段", f_bold, t.cyan, false);

        let b_y = ry + dpi.px(30);
        let mut bx = right_x + dpi.px(10);
        for &(k, lbl, bw) in &[("soft", "柔和边框", 72), ("accent", "点缀描边", 72), ("minimal", "极简隐框", 72)] {
            let r = HitRect::new(bx, b_y, dpi.px(bw), dpi.px(22));
            let act = self.draft.border_style == k;
            let hov = self.hover_hit == AppearanceHit::BorderStyle(k);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            self.canvas.fill_round_rect(r.x, r.y, r.w, r.h, dpi.px(5), bg, Some(if act || hov { t.cyan } else { t.border_soft }));
            self.canvas.draw_text_centered(r.x, r.y, r.w, r.h, lbl, f_small, if act { t.cyan } else { t.text_secondary });
            self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::BorderStyle(k), rect: r });
            bx += dpi.px(bw) + dpi.px(6);
        }

        let d_y = ry + dpi.px(60);
        let mut dx = right_x + dpi.px(10);
        self.canvas.draw_text_single(dx, d_y, dpi.px(60), dpi.px(22), "布局密度:", f_small, t.text_secondary, false);
        dx += dpi.px(64);
        for &(k, lbl, dw) in &[("compact", "紧凑", 52), ("normal", "标准", 52), ("relaxed", "舒展", 52)] {
            let r = HitRect::new(dx, d_y, dpi.px(dw), dpi.px(22));
            let act = self.draft.ui_density == k;
            let hov = self.hover_hit == AppearanceHit::Density(k);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            self.canvas.fill_round_rect(r.x, r.y, r.w, r.h, dpi.px(5), bg, Some(if act || hov { t.cyan } else { t.border_soft }));
            self.canvas.draw_text_centered(r.x, r.y, r.w, r.h, lbl, f_small, if act { t.cyan } else { t.text_secondary });
            self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::Density(k), rect: r });
            dx += dpi.px(dw) + dpi.px(6);
        }

        let sub_y = ry + dpi.px(92);
        self.canvas.draw_text_single(right_x + dpi.px(10), sub_y, dpi.px(74), dpi.px(24), "个性签名:", f_small, t.text_secondary, false);
        let f_ui = self.fonts.get(dpi, false, 82, false);
        self.subtitle_edit.layout(
            &mut self.canvas,
            dpi,
            HitRect::new(right_x + dpi.px(86), sub_y, right_w - dpi.px(98), dpi.px(24)),
            f_ui,
            &t,
        );

        // 4 Capsule segment checkboxes (2x2)
        let segs = [
            (AppearanceHit::ToggleBarTps, "显示生成速度 TPS", self.draft.bar_show_tps, 0, 0),
            (AppearanceHit::ToggleBarFresh, "显示缓存保鲜倒计时", self.draft.bar_show_freshness, 1, 0),
            (AppearanceHit::ToggleBarAcc, "显示当前账号与配额", self.draft.bar_show_account, 0, 1),
            (AppearanceHit::ToggleBarSteps, "显示近 24h 步数", self.draft.bar_show_steps, 1, 1),
        ];
        for (hit, lbl, on, c, row) in segs {
            let sx = right_x + dpi.px(10) + c * dpi.px(190);
            let sy = ry + dpi.px(126) + row * dpi.px(26);
            let r = HitRect::new(sx, sy, dpi.px(180), dpi.px(22));
            let bdr = if self.hover_hit == hit { t.cyan } else { t.border };
            self.canvas.fill_round_rect(sx, sy + dpi.px(3), dpi.px(16), dpi.px(16), dpi.px(3), if on { t.cyan } else { t.card_alt_bg }, Some(bdr));
            if on {
                self.canvas.draw_text_centered(sx, sy + dpi.px(3), dpi.px(16), dpi.px(16), "✓", f_small, t.window_bg);
            }
            self.canvas.draw_text_single(sx + dpi.px(22), sy, dpi.px(156), dpi.px(22), lbl, f_small, t.text_primary, false);
            self.hit_zones.push(AppearanceHitZone { hit, rect: r });
        }

        // Status banner + Bottom Action Row
        let foot_y = h - dpi.px(66);
        if !self.status_msg.is_empty() {
            self.canvas.draw_text_single(
                pad,
                foot_y,
                w - pad * 2,
                dpi.px(18),
                &self.status_msg,
                f_small,
                if self.status_is_err { t.red } else { t.green },
                false,
            );
        }
        let by = h - dpi.px(42);
        let bh = dpi.px(30);
        let exp_r = HitRect::new(pad, by, dpi.px(106), bh);
        let exp_bg = if self.hover_hit == AppearanceHit::BtnExportPreset { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(exp_r.x, exp_r.y, exp_r.w, exp_r.h, dpi.px(6), exp_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(exp_r.x, exp_r.y, exp_r.w, exp_r.h, "导出预设...", f_bold, t.btn_text);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::BtnExportPreset, rect: exp_r });

        let imp_r = HitRect::new(exp_r.x + exp_r.w + dpi.px(8), by, dpi.px(106), bh);
        let imp_bg = if self.hover_hit == AppearanceHit::BtnImportPreset { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(imp_r.x, imp_r.y, imp_r.w, imp_r.h, dpi.px(6), imp_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(imp_r.x, imp_r.y, imp_r.w, imp_r.h, "导入预设...", f_bold, t.btn_text);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::BtnImportPreset, rect: imp_r });

        let rst_r = HitRect::new(imp_r.x + imp_r.w + dpi.px(8), by, dpi.px(92), bh);
        let rst_bg = if self.hover_hit == AppearanceHit::BtnResetDefaults { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(rst_r.x, rst_r.y, rst_r.w, rst_r.h, dpi.px(6), rst_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(rst_r.x, rst_r.y, rst_r.w, rst_r.h, "恢复默认", f_bold, t.text_secondary);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::BtnResetDefaults, rect: rst_r });

        let save_r = HitRect::new(w - pad - dpi.px(116), by, dpi.px(116), bh);
        let save_bg = if self.hover_hit == AppearanceHit::BtnSave { t.btn_hover } else { t.green_bg };
        self.canvas.fill_round_rect(save_r.x, save_r.y, save_r.w, save_r.h, dpi.px(6), save_bg, Some(t.green));
        self.canvas.draw_text_centered(save_r.x, save_r.y, save_r.w, save_r.h, "保存外观", f_bold, t.green);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::BtnSave, rect: save_r });

        let cancel_r = HitRect::new(save_r.x - dpi.px(10) - dpi.px(92), by, dpi.px(92), bh);
        let cancel_bg = if self.hover_hit == AppearanceHit::BtnCancel { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(cancel_r.x, cancel_r.y, cancel_r.w, cancel_r.h, dpi.px(6), cancel_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(cancel_r.x, cancel_r.y, cancel_r.w, cancel_r.h, "取消", f_bold, t.btn_text);
        self.hit_zones.push(AppearanceHitZone { hit: AppearanceHit::BtnCancel, rect: cancel_r });

        (w, h)
    }
}
