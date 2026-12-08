//! Native Win32 System Tray (`Shell_NotifyIconW`) with dynamic 64x64 RGBA HICON badge
//! synthesized from `assets/app-icon.png`, complete 19-item popup menu, balloon notifications,
//! `TaskbarCreated` recovery, and deterministic `NIM_DELETE` + `DestroyIcon` cleanup.

use crate::app_state::{SharedUiState, UiAction, WM_APP_TRAY};
use crate::canvas::to_wide;
use crate::themes::{get_base_theme, THEME_ORDER};
use image::{imageops::FilterType, ImageReader};
use monitor_core::startup::is_startup_enabled;
use std::collections::HashMap;
use std::path::Path;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    PostMessageW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenuEx, HICON, HMENU,
    ICONINFO, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, WM_NULL,
};

const TRAY_UID: u32 = 1;

// Native command IDs for tray & capsule context menu
pub const CMD_TOGGLE_VISIBLE: u32 = 1001;
pub const CMD_TOGGLE_EXPAND: u32 = 1002;
pub const CMD_OPEN_APPEARANCE: u32 = 1003;
pub const CMD_OPEN_SETTINGS: u32 = 1004;
pub const CMD_THEME_BASE: u32 = 1100; // 1100..1107
pub const CMD_TOGGLE_TOPMOST: u32 = 1010;
pub const CMD_TOGGLE_STARTUP: u32 = 1011;
pub const CMD_TOGGLE_START_MIN: u32 = 1012;
pub const CMD_TOGGLE_MUTE: u32 = 1013;
pub const CMD_TOGGLE_AUTO_CLEAN: u32 = 1014;
pub const CMD_TOGGLE_UPDATE_CHECK: u32 = 1015;
pub const CMD_OPEN_SLOTS: u32 = 1020;
pub const CMD_CLEAN_SUBAGENTS: u32 = 1021;
pub const CMD_CHECK_UPDATE: u32 = 1022;
pub const CMD_REFRESH_NOW: u32 = 1030;
pub const CMD_COPY_SUMMARY: u32 = 1031;
pub const CMD_OPEN_LOGS: u32 = 1032;
pub const CMD_RESTART: u32 = 1040;
pub const CMD_QUIT: u32 = 1041;
pub const CMD_ALPHA_BASE: u32 = 1200; // 1200..1204 (100%, 95%, 90%, 85%, 78%)

fn status_rgba(level: &str) -> [u8; 4] {
    match level {
        "red" => [251, 113, 133, 255],
        "orange" => [251, 191, 36, 255],
        _ => [52, 211, 153, 255],
    }
}

fn build_rgba_icon_bytes(base_png: &Path, level: &str) -> Vec<u8> {
    const SZ: u32 = 64;
    let mut canvas = vec![0u8; (SZ * SZ * 4) as usize];
    if let Ok(reader) = ImageReader::open(base_png).and_then(|r| r.with_guessed_format()) {
        if let Ok(img) = reader.decode() {
            let inset = 4u32;
            let inner = SZ - inset * 2;
            let resized = img.resize_exact(inner, inner, FilterType::Lanczos3).to_rgba8();
            for y in 0..inner {
                for x in 0..inner {
                    let p = resized.get_pixel(x, y);
                    let off = (((y + inset) * SZ + (x + inset)) * 4) as usize;
                    canvas[off] = p[0];
                    canvas[off + 1] = p[1];
                    canvas[off + 2] = p[2];
                    canvas[off + 3] = p[3];
                }
            }
        }
    } else {
        // Fallback rounded dark emblem
        for y in 4..60u32 {
            for x in 4..60u32 {
                let off = ((y * SZ + x) * 4) as usize;
                canvas[off] = 21;
                canvas[off + 1] = 30;
                canvas[off + 2] = 48;
                canvas[off + 3] = 255;
            }
        }
    }

    let badge = status_rgba(level);
    // Subtle outer 2px status rim
    for y in 1..63u32 {
        for x in 1..63u32 {
            let on_edge = x <= 2 || x >= 61 || y <= 2 || y >= 61;
            if on_edge {
                let off = ((y * SZ + x) * 4) as usize;
                canvas[off] = badge[0];
                canvas[off + 1] = badge[1];
                canvas[off + 2] = badge[2];
                canvas[off + 3] = 235;
            }
        }
    }
    // Bottom-right high-contrast status dot with dark halo ring
    let cx = 51.0_f32;
    let cy = 51.0_f32;
    let dot_r = 9.0_f32;
    let ring_r = 11.5_f32;
    for y in 36..64u32 {
        for x in 36..64u32 {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            let off = ((y * SZ + x) * 4) as usize;
            if d <= dot_r {
                canvas[off] = badge[0];
                canvas[off + 1] = badge[1];
                canvas[off + 2] = badge[2];
                canvas[off + 3] = 255;
            } else if d <= ring_r {
                canvas[off] = 15;
                canvas[off + 1] = 22;
                canvas[off + 2] = 36;
                canvas[off + 3] = 245;
            }
        }
    }
    canvas
}

fn create_hicon_from_rgba(rgba: &[u8], w: i32, h: i32) -> HICON {
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [std::mem::zeroed()],
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbm_color: HBITMAP = CreateDIBSection(
            std::ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if hbm_color.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (src_px, dst_px) in rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            // Win32 icon DIB expects BGRA
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = src_px[3];
        }
        let hbm_mask: HBITMAP = CreateBitmap(w, h, 1, 1, std::ptr::null());
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&ii);
        DeleteObject(hbm_color as HGDIOBJ);
        if !hbm_mask.is_null() {
            DeleteObject(hbm_mask as HGDIOBJ);
        }
        hicon
    }
}

pub struct TrayController {
    hwnd: HWND,
    enabled: bool,
    added: bool,
    #[allow(dead_code)]
    pub taskbar_created_msg: u32,
    icons: HashMap<String, HICON>,
    current_level: String,
    current_tip: String,
}

impl TrayController {
    pub fn new(hwnd: HWND, app_root: &Path, enabled: bool) -> Self {
        let msg = unsafe { RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr()) };
        let mut icons = HashMap::new();
        if enabled {
            let png = app_root.join("assets").join("app-icon.png");
            for lvl in ["green", "orange", "red"] {
                let rgba = build_rgba_icon_bytes(&png, lvl);
                let hi = create_hicon_from_rgba(&rgba, 64, 64);
                if !hi.is_null() {
                    icons.insert(lvl.to_string(), hi);
                }
            }
        }
        let mut ctrl = Self {
            hwnd,
            enabled,
            added: false,
            taskbar_created_msg: msg,
            icons,
            current_level: "green".to_string(),
            current_tip: "反重力监控 · 启动中".to_string(),
        };
        if enabled {
            ctrl.add_icon();
        }
        ctrl
    }

    fn copy_wide_fixed<const N: usize>(dst: &mut [u16; N], s: &str) {
        dst.fill(0);
        let w = to_wide(s);
        let copy_n = w.len().min(N - 1);
        dst[..copy_n].copy_from_slice(&w[..copy_n]);
    }

    pub fn add_icon(&mut self) {
        if !self.enabled || self.hwnd.is_null() {
            return;
        }
        let Some(&hicon) = self.icons.get(&self.current_level).or_else(|| self.icons.get("green")) else {
            return;
        };
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_UID;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_APP_TRAY;
            nid.hIcon = hicon;
            Self::copy_wide_fixed(&mut nid.szTip, &self.current_tip);
            if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
                self.added = true;
            }
        }
    }

    pub fn on_taskbar_recreated(&mut self) {
        self.added = false;
        self.add_icon();
    }

    pub fn update_status(&mut self, level: &str, tooltip: &str) {
        if !self.enabled || !self.added || self.hwnd.is_null() {
            return;
        }
        let norm_lvl = match level {
            "red" => "red",
            "orange" => "orange",
            _ => "green",
        };
        let short_tip: String = tooltip.chars().take(120).collect();
        if norm_lvl == self.current_level && short_tip == self.current_tip {
            return;
        }
        self.current_level = norm_lvl.to_string();
        self.current_tip = short_tip;
        let Some(&hicon) = self.icons.get(norm_lvl).or_else(|| self.icons.get("green")) else {
            return;
        };
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_UID;
            nid.uFlags = NIF_ICON | NIF_TIP;
            nid.hIcon = hicon;
            Self::copy_wide_fixed(&mut nid.szTip, &self.current_tip);
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn notify(&self, title: &str, msg: &str) {
        if !self.enabled || !self.added || self.hwnd.is_null() {
            return;
        }
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_UID;
            nid.uFlags = NIF_INFO;
            nid.dwInfoFlags = NIIF_INFO;
            Self::copy_wide_fixed(&mut nid.szInfoTitle, &title.chars().take(60).collect::<String>());
            Self::copy_wide_fixed(&mut nid.szInfo, &msg.chars().take(220).collect::<String>());
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn remove_icon(&mut self) {
        if self.added && !self.hwnd.is_null() {
            unsafe {
                let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = self.hwnd;
                nid.uID = TRAY_UID;
                Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.added = false;
        }
    }
}

/// Lightweight cloned snapshot so `TrackPopupMenuEx` runs completely outside `APP` RefCell borrow.
#[derive(Debug, Clone)]
pub struct MenuSnapshot {
    pub visible: bool,
    pub expanded: bool,
    pub theme: String,
    pub window_alpha: f64,
    pub topmost: bool,
    pub start_minimized: bool,
    pub notifications_enabled: bool,
    pub slot_auto_clean_enabled: bool,
    pub update_check_enabled: bool,
    pub slot_protect_age_min: i32,
    pub slot_clean_mode: String,
    pub slot_archive_dir: String,
    pub cleanable_sub_count: Option<(i32, usize)>,
    pub update_remote_version: Option<String>,
    pub include_alpha_submenu: bool,
    pub read_only: bool,
}

impl MenuSnapshot {
    pub fn from_state(state: &SharedUiState, include_alpha_submenu: bool) -> Self {
        let cleanable_sub_count = state
            .full_slot_inventory
            .as_ref()
            .or_else(|| state.snapshot.as_ref().and_then(|s| s.slot_inventory.as_ref()))
            .map(|si| (si.protect_age_min, si.cleanable_sub_count));
        let update_remote_version = state
            .latest_update
            .as_ref()
            .filter(|u| u.has_update)
            .map(|u| u.remote_version.clone());
        Self {
            visible: state.visible,
            expanded: state.expanded,
            theme: state.config.theme.clone(),
            window_alpha: state.config.window_alpha,
            topmost: state.config.topmost,
            start_minimized: state.config.start_minimized,
            notifications_enabled: state.config.notifications_enabled,
            slot_auto_clean_enabled: state.config.slot_auto_clean_enabled,
            update_check_enabled: state.config.update_check_enabled,
            slot_protect_age_min: state.config.slot_protect_age_min,
            slot_clean_mode: state.config.slot_clean_mode.clone(),
            slot_archive_dir: state.config.slot_archive_dir.clone(),
            cleanable_sub_count,
            update_remote_version,
            include_alpha_submenu,
            read_only: state.read_only,
        }
    }
}

impl TrayController {
    /// Build and show the full native Win32 popup menu OUTSIDE any `APP` RefCell borrow.
    pub fn show_popup_menu_detached(hwnd: HWND, snap: &MenuSnapshot) -> Option<UiAction> {
        unsafe {
            let hmenu: HMENU = CreatePopupMenu();
            if hmenu.is_null() {
                return None;
            }
            let append_item = |m: HMENU, id: u32, text: &str, checked: bool| {
                let flags = MF_STRING | if checked { MF_CHECKED } else { 0 };
                AppendMenuW(m, flags, id as usize, to_wide(text).as_ptr());
            };

            append_item(hmenu, CMD_TOGGLE_VISIBLE, "显示 / 隐藏悬浮窗", false);
            append_item(hmenu, CMD_TOGGLE_EXPAND, "展开 / 收起体检详情", snap.expanded);
            append_item(hmenu, CMD_OPEN_APPEARANCE, "外观与壁纸工作室…", false);
            append_item(hmenu, CMD_OPEN_SETTINGS, "参数设置", false);

            // Theme submenu (8 themes)
            let theme_sub = CreatePopupMenu();
            for (idx, &tkey) in THEME_ORDER.iter().enumerate() {
                let tp = get_base_theme(tkey);
                append_item(theme_sub, CMD_THEME_BASE + idx as u32, &tp.display_name, snap.theme == tkey);
            }
            AppendMenuW(hmenu, MF_POPUP, theme_sub as usize, to_wide("界面主题").as_ptr());

            if snap.include_alpha_submenu {
                let alpha_sub = CreatePopupMenu();
                for (idx, &(val, lbl)) in [
                    (1.00_f64, "100% 纯不透明"),
                    (0.95, "95% 轻微通透"),
                    (0.90, "90% 柔和半透"),
                    (0.85, "85% 轻盈磨砂"),
                    (0.78, "78% 高通透"),
                ]
                .iter()
                .enumerate()
                {
                    let cur_hit = (snap.window_alpha - val).abs() < 0.025;
                    append_item(alpha_sub, CMD_ALPHA_BASE + idx as u32, lbl, cur_hit);
                }
                AppendMenuW(hmenu, MF_POPUP, alpha_sub as usize, to_wide("窗口透明度").as_ptr());
            }

            AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
            append_item(hmenu, CMD_TOGGLE_TOPMOST, "窗口置顶", snap.topmost);
            append_item(hmenu, CMD_TOGGLE_STARTUP, "开机自启动", is_startup_enabled(None));
            append_item(hmenu, CMD_TOGGLE_START_MIN, "启动时缩进托盘", snap.start_minimized);
            append_item(hmenu, CMD_TOGGLE_MUTE, "静默通知", !snap.notifications_enabled);
            append_item(hmenu, CMD_TOGGLE_AUTO_CLEAN, "自动清理老旧子代理", snap.slot_auto_clean_enabled);
            append_item(hmenu, CMD_TOGGLE_UPDATE_CHECK, "后台检查更新提示", snap.update_check_enabled);

            AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
            append_item(hmenu, CMD_OPEN_SLOTS, "查看本地会话与清理详情", false);
            let clean_lbl = if let Some((age_m, cnt)) = snap.cleanable_sub_count {
                format!("立即清理 {age_m}m 外子代理（{cnt} 条）")
            } else {
                format!("立即清理 {}m 外子代理", snap.slot_protect_age_min)
            };
            append_item(hmenu, CMD_CLEAN_SUBAGENTS, &clean_lbl, false);
            let upd_lbl = match &snap.update_remote_version {
                Some(rv) => format!("发现新版本 v{rv}（打开更新页）"),
                None => "立即检查更新".to_string(),
            };
            append_item(hmenu, CMD_CHECK_UPDATE, &upd_lbl, false);

            AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
            append_item(hmenu, CMD_REFRESH_NOW, "立即刷新采样", false);
            append_item(hmenu, CMD_COPY_SUMMARY, "复制文字体检摘要", false);
            append_item(hmenu, CMD_OPEN_LOGS, "打开日志目录", false);
            AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
            append_item(hmenu, CMD_RESTART, "重启监控", false);
            append_item(hmenu, CMD_QUIT, "退出", false);

            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenuEx(
                hmenu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                hwnd,
                std::ptr::null(),
            ) as u32;
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(hmenu);

            map_menu_cmd(cmd, snap)
        }
    }
}

fn map_menu_cmd(cmd: u32, snap: &MenuSnapshot) -> Option<UiAction> {
    if cmd == 0 {
        return None;
    }
    if (CMD_THEME_BASE..CMD_THEME_BASE + THEME_ORDER.len() as u32).contains(&cmd) {
        let idx = (cmd - CMD_THEME_BASE) as usize;
        return Some(UiAction::SelectTheme(THEME_ORDER[idx].to_string()));
    }
    if (CMD_ALPHA_BASE..CMD_ALPHA_BASE + 5).contains(&cmd) {
        let vals = [1.00, 0.95, 0.90, 0.85, 0.78];
        return Some(UiAction::SetWindowAlpha(vals[(cmd - CMD_ALPHA_BASE) as usize]));
    }
    match cmd {
        CMD_TOGGLE_VISIBLE => Some(if snap.visible { UiAction::HideToTray } else { UiAction::ShowMain }),
        CMD_TOGGLE_EXPAND => Some(UiAction::ToggleExpand),
        CMD_OPEN_APPEARANCE => Some(UiAction::OpenAppearance),
        CMD_OPEN_SETTINGS => Some(UiAction::OpenSettings),
        CMD_TOGGLE_TOPMOST => Some(UiAction::ToggleTopmost),
        CMD_TOGGLE_STARTUP => Some(UiAction::ToggleStartup),
        CMD_TOGGLE_START_MIN => Some(UiAction::ToggleStartMinimized),
        CMD_TOGGLE_MUTE => Some(UiAction::ToggleNotifications),
        CMD_TOGGLE_AUTO_CLEAN => Some(UiAction::ToggleAutoClean),
        CMD_TOGGLE_UPDATE_CHECK => {
            let mut m = serde_json::Map::new();
            m.insert(
                "update_check_enabled".to_string(),
                serde_json::Value::Bool(!snap.update_check_enabled),
            );
            Some(UiAction::SaveConfigPatch(m))
        }
        CMD_OPEN_SLOTS => Some(UiAction::OpenSlots),
        CMD_CLEAN_SUBAGENTS => {
            if snap.read_only || snap.cleanable_sub_count.map(|(_, c)| c == 0).unwrap_or(false) {
                None
            } else {
                Some(UiAction::RunSlotCleanup {
                    protect_min: snap.slot_protect_age_min.max(30),
                    mode: snap.slot_clean_mode.clone(),
                    archive_dir: snap.slot_archive_dir.clone(),
                    dry_run: false,
                })
            }
        }
        CMD_CHECK_UPDATE => {
            if snap.update_remote_version.is_some() {
                Some(UiAction::OpenUpdatePage)
            } else {
                Some(UiAction::CheckUpdateNow)
            }
        }
        CMD_REFRESH_NOW => Some(UiAction::TriggerRefresh),
        CMD_COPY_SUMMARY => Some(UiAction::CopySummary),
        CMD_OPEN_LOGS => Some(UiAction::OpenLogDir),
        CMD_RESTART => Some(UiAction::RestartApp),
        CMD_QUIT => Some(UiAction::QuitApp),
        _ => None,
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.remove_icon();
        for (_, hicon) in self.icons.drain() {
            if !hicon.is_null() {
                unsafe {
                    DestroyIcon(hicon);
                }
            }
        }
    }
}
