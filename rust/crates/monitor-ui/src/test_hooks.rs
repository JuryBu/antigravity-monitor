//! Strictly isolated hidden-desktop self-test & visual capture harness (`--self-test-capture <dir>`).
//!
//! Safety guarantees (Zero-Screen-Impact Redline):
//! - Uses isolated per-PID mutex (never touches production single-instance mutex).
//! - Forces `--no-tray` and `--readonly` (never touches tray or user config/ledger).
//! - Drives dragging strictly via in-process view mouse handlers + `SetWindowPos` (ZERO `SetCursorPos`/`SendInput`).
//! - Captures real Win32 `PrintWindow` PNGs of all states, validates non-black content,
//!   asserts exact `0.995` `WS_EX_LAYERED` strip/restore, 15-frame continuous drag coordinates,
//!   3-round expand/wallpaper/collapse memory reclamation, and 20-cycle `GetGuiResources` leak bounds.

use crate::app_state::{query_process_resources, SharedUiState};
use crate::appearance_window::AppearanceWindowView;
use crate::canvas::{DibCanvas, DpiScale};
use crate::capsule_bar::CapsuleBarView;
use crate::detail_window::DetailWindowView;
use crate::expanded_panel::ExpandedPanelView;
use crate::settings_window::SettingsWindowView;
use crate::slots_window::SlotsWindowView;
use crate::themes::ThemePalette;
use crate::tooltip::TooltipWindow;
use crate::topmost::{apply_window_alpha, is_window_topmost};
use image::{ImageBuffer, Rgb as ImgRgb};
use monitor_core::engine::AntigravityMonitorEngine;
use serde_json::json;
use std::fs;
use std::path::Path;
use windows_sys::Win32::Foundation::{FILETIME, HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, InvalidateRect, SelectObject,
    UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: HWND, hdc_blt: windows_sys::Win32::Graphics::Gdi::HDC, n_flags: u32) -> i32;
    fn GetLayeredWindowAttributes(hwnd: HWND, pcr_key: *mut u32, pb_alpha: *mut u8, pdw_flags: *mut u32) -> i32;
}
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, GetWindowRect, MoveWindow, SetWindowLongPtrW, ShowWindow, GWLP_USERDATA,
    GWL_EXSTYLE, SW_HIDE, SW_SHOWNOACTIVATE, WS_EX_LAYERED,
};

pub(crate) fn process_cpu_100ns() -> u64 {
    let mut create: FILETIME = unsafe { std::mem::zeroed() };
    let mut exit: FILETIME = unsafe { std::mem::zeroed() };
    let mut kernel: FILETIME = unsafe { std::mem::zeroed() };
    let mut user: FILETIME = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut create, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return 0;
    }
    let k = ((kernel.dwHighDateTime as u64) << 32) | (kernel.dwLowDateTime as u64);
    let u = ((user.dwHighDateTime as u64) << 32) | (user.dwLowDateTime as u64);
    k.saturating_add(u)
}

const PW_RENDERFULLCONTENT: u32 = 2;

#[derive(Debug, Clone)]
pub struct CaptureSummary {
    pub file: String,
    pub width: u32,
    pub height: u32,
    pub non_uniform_ratio: f64,
    pub ok: bool,
}

fn save_dib_canvas_png(canvas: &DibCanvas, path: &Path) -> CaptureSummary {
    let w = canvas.width.max(1) as u32;
    let h = canvas.height.max(1) as u32;
    let rgb = canvas.copy_rgb_bytes();
    let ratio = compute_non_uniform_ratio(&rgb);
    let ok = rgb.len() == (w as usize) * (h as usize) * 3
        && ImageBuffer::<ImgRgb<u8>, _>::from_raw(w, h, rgb)
            .and_then(|img| img.save(path).ok())
            .is_some()
        && ratio > 0.01;
    CaptureSummary {
        file: path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        width: w,
        height: h,
        non_uniform_ratio: (ratio * 10000.0).round() / 10000.0,
        ok,
    }
}

/// Capture an actual Win32 HWND via `PrintWindow(PW_RENDERFULLCONTENT)` and fall back to DIB
/// only if running in an environment where PrintWindow returns all zeros (records both!).
pub fn capture_hwnd_png(hwnd: HWND, fallback_canvas: &DibCanvas, path: &Path) -> (CaptureSummary, bool) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe {
        GetWindowRect(hwnd, &mut rc);
    }
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    let mut pw_rgb: Vec<u8> = Vec::new();
    let mut used_print_window = false;
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        if !dc.is_null() {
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
            let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if !bmp.is_null() && !bits.is_null() {
                let old = SelectObject(dc, bmp as HGDIOBJ);
                // Prefer flags=0 so Win32 sends synchronous WM_PRINT / WM_PRINTCLIENT to the
                // top-level HWND and all native child EDIT controls (avoids stale DWM surface
                // frames on hidden virtual desktops where DWM does not composite).
                let ok_pw = PrintWindow(hwnd, dc, 0) != 0
                    || PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT) != 0;
                if ok_pw {
                    let n = (w as usize) * (h as usize);
                    let src = std::slice::from_raw_parts(bits as *const u32, n);
                    pw_rgb.reserve(n * 3);
                    for &px in src {
                        pw_rgb.push(((px >> 16) & 0xFF) as u8);
                        pw_rgb.push(((px >> 8) & 0xFF) as u8);
                        pw_rgb.push((px & 0xFF) as u8);
                    }
                    if compute_non_uniform_ratio(&pw_rgb) > 0.01 {
                        used_print_window = true;
                    }
                }
                SelectObject(dc, old);
                DeleteObject(bmp as HGDIOBJ);
            }
            DeleteDC(dc);
        }
    }

    if used_print_window {
        let ratio = compute_non_uniform_ratio(&pw_rgb);
        let ok = ImageBuffer::<ImgRgb<u8>, _>::from_raw(w as u32, h as u32, pw_rgb)
            .and_then(|img| img.save(path).ok())
            .is_some();
        (
            CaptureSummary {
                file: path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                width: w as u32,
                height: h as u32,
                non_uniform_ratio: (ratio * 10000.0).round() / 10000.0,
                ok,
            },
            true,
        )
    } else {
        (save_dib_canvas_png(fallback_canvas, path), false)
    }
}

fn compute_non_uniform_ratio(rgb: &[u8]) -> f64 {
    if rgb.len() < 6 {
        return 0.0;
    }
    let first = [rgb[0], rgb[1], rgb[2]];
    let total = rgb.len() / 3;
    let mut diff = 0usize;
    for px in rgb.chunks_exact(3) {
        if (px[0] as i32 - first[0] as i32).abs()
            + (px[1] as i32 - first[1] as i32).abs()
            + (px[2] as i32 - first[2] as i32).abs()
            > 12
        {
            diff += 1;
        }
    }
    diff as f64 / total.max(1) as f64
}

fn compute_bright_white_ratio(rgb: &[u8]) -> f64 {
    if rgb.len() < 3 {
        return 0.0;
    }
    let total = rgb.len() / 3;
    let mut white = 0usize;
    for px in rgb.chunks_exact(3) {
        if px[0] >= 242 && px[1] >= 242 && px[2] >= 242 {
            white += 1;
        }
    }
    white as f64 / total.max(1) as f64
}

fn check_png_low_white(path: &Path, max_white_ratio: f64) -> (bool, f64) {
    let Ok(img) = image::open(path) else {
        return (false, 1.0);
    };
    let rgb = img.to_rgb8();
    let ratio = compute_bright_white_ratio(rgb.as_raw());
    (ratio <= max_white_ratio, (ratio * 10000.0).round() / 10000.0)
}

fn has_layered_style(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    unsafe { ((GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32) & WS_EX_LAYERED) != 0 }
}

fn rect_of(hwnd: HWND) -> (i32, i32, i32, i32) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe {
        GetWindowRect(hwnd, &mut rc);
    }
    (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top)
}

#[allow(clippy::too_many_arguments)]
pub fn run_self_test_suite(
    out_dir: &Path,
    engine: &mut AntigravityMonitorEngine,
    state: &mut SharedUiState,
    capsule_hwnd: HWND,
    panel_hwnd: HWND,
    detail_hwnd: HWND,
    slots_hwnd: HWND,
    settings_hwnd: HWND,
    appearance_hwnd: HWND,
    capsule_view: &mut CapsuleBarView,
    panel_view: &mut ExpandedPanelView,
    detail_view: &mut DetailWindowView,
    slots_view: &mut SlotsWindowView,
    settings_view: &mut SettingsWindowView,
    appearance_view: &mut AppearanceWindowView,
    tooltip: &mut TooltipWindow,
    present_fn: &dyn Fn(HWND, &DibCanvas),
    sync_edit_fn: &dyn Fn(&ThemePalette),
) -> i32 {
    let _ = fs::create_dir_all(out_dir);
    let dpi = DpiScale::for_hwnd(capsule_hwnd);

    // 1. Real live engine poll + slot inventory + detail report on richest active conversation
    let snap = engine.poll(None, true, "", "", "30m");
    let detail_cid = snap
        .active_conversations
        .iter()
        .find(|c| !c.is_subagent)
        .or_else(|| snap.active_conversations.first())
        .map(|c| c.conversation_id.clone())
        .unwrap_or_default();
    if !detail_cid.is_empty() {
        if let Some(rep) = engine.build_conversation_detail(&detail_cid, None, "") {
            state.detail_reports.insert(detail_cid.clone(), rep);
        }
    }
    let full_slots = engine.read_slot_inventory(None, true, false);
    let mut snap_with_items = snap;
    snap_with_items.slot_inventory = Some(full_slots);
    state.snapshot = Some(snap_with_items);

    let orig_cfg = state.config.clone();
    let real_wp_path = orig_cfg.wallpaper_path.clone();
    let real_wp_exists = !real_wp_path.is_empty() && Path::new(&real_wp_path).is_file();

    let mut captures = Vec::new();
    let mut print_window_hits = 0usize;

    let mut record_cap = |hwnd: HWND, canvas: &DibCanvas, fname: &str| {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, canvas as *const DibCanvas as isize);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            UpdateWindow(hwnd);
        }
        present_fn(hwnd, canvas);
        let (cs, used_pw) = capture_hwnd_png(hwnd, canvas, &out_dir.join(fname));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        if used_pw {
            print_window_hits += 1;
        }
        captures.push(json!({
            "file": cs.file,
            "width": cs.width,
            "height": cs.height,
            "non_uniform_ratio": cs.non_uniform_ratio,
            "used_print_window": used_pw,
            "ok": cs.ok,
        }));
    };

    // 2. Capture Collapsed Dark & Light Capsule Bar
    state.config.theme = "obsidian_dark".to_string();
    state.config.window_alpha = 1.0;
    state.recompute_theme();
    sync_edit_fn(&state.theme);
    let (cw, ch) = capsule_view.render(dpi, state, 0);
    unsafe {
        MoveWindow(capsule_hwnd, 120, 40, cw, ch, 1);
        ShowWindow(capsule_hwnd, SW_SHOWNOACTIVATE);
    }
    apply_window_alpha(capsule_hwnd, 1.0);
    record_cap(capsule_hwnd, &capsule_view.canvas, "01_capsule_dark.png");

    // 3. Exact WS_EX_LAYERED 0.995 strip/restore + GetLayeredWindowAttributes exact byte assertion
    let layered_at_100 = has_layered_style(capsule_hwnd);
    apply_window_alpha(capsule_hwnd, 0.85);
    let layered_at_85 = has_layered_style(capsule_hwnd);
    let mut alpha_byte_85: u8 = 0;
    let mut lwa_flags_85: u32 = 0;
    let lwa_ok = unsafe {
        GetLayeredWindowAttributes(capsule_hwnd, std::ptr::null_mut(), &mut alpha_byte_85, &mut lwa_flags_85) != 0
    };
    let alpha_byte_85_ok = lwa_ok && (alpha_byte_85 as i32 - 217).abs() <= 1;
    apply_window_alpha(capsule_hwnd, 0.996);
    let layered_at_996 = has_layered_style(capsule_hwnd);
    let topmost_ok = is_window_topmost(capsule_hwnd);

    // Light theme capsule
    state.config.theme = "nordic_frost".to_string();
    state.recompute_theme();
    sync_edit_fn(&state.theme);
    let (cw2, ch2) = capsule_view.render(dpi, state, 0);
    unsafe {
        MoveWindow(capsule_hwnd, 120, 40, cw2, ch2, 1);
    }
    record_cap(capsule_hwnd, &capsule_view.canvas, "02_capsule_light.png");

    // 4. 15-frame message-driven continuous drag test (zero global mouse input!)
    let mut drag_coords: Vec<(i32, i32)> = Vec::new();
    let (sx0, sy0, _, _) = rect_of(capsule_hwnd);
    capsule_view.begin_mouse_down(capsule_hwnd, 20, 12, sx0 + 20, sy0 + 12);
    for step in 1..=15 {
        let nx = sx0 + 20 + step * 18;
        let ny = sy0 + 12 + step * 4;
        let _ = capsule_view.on_mouse_move_drag(capsule_hwnd, nx, ny);
        let (rx, ry, _, _) = rect_of(capsule_hwnd);
        drag_coords.push((rx, ry));
    }
    let _ = capsule_view.finish_mouse_up(20, 12);
    let drag_monotonic = drag_coords.len() == 15
        && drag_coords.windows(2).all(|w| w[1].0 > w[0].0 && w[1].1 >= w[0].1)
        && (drag_coords.last().unwrap().0 - sx0) >= 240;

    // Reset back to dark theme + collapsed baseline memory measurement
    state.config = orig_cfg.clone();
    state.recompute_theme();
    panel_view.release_resources(&mut state.wallpaper_mgr);
    let mem_collapsed_baseline = query_process_resources();

    // 5. Expanded Dashboard captures: (a) no wallpaper, (b) procedural preset, (c) user's real local JPEG banner
    state.config.theme = "obsidian_dark".to_string();
    state.config.wallpaper_source = "none".to_string();
    state.recompute_theme();
    let (pw, ph) = panel_view.render(dpi, state, 0);
    unsafe {
        MoveWindow(panel_hwnd, 80, 90, pw, ph, 1);
        ShowWindow(panel_hwnd, SW_SHOWNOACTIVATE);
    }
    record_cap(panel_hwnd, &panel_view.canvas, "03_expanded_no_wp.png");

    state.config.wallpaper_source = "preset".to_string();
    state.config.wallpaper_preset = "starlight_aurora".to_string();
    state.config.wallpaper_mode = "showcase".to_string();
    state.recompute_theme();
    let (pw2, ph2) = panel_view.render(dpi, state, 0);
    unsafe {
        MoveWindow(panel_hwnd, 80, 90, pw2, ph2, 1);
    }
    record_cap(panel_hwnd, &panel_view.canvas, "04_expanded_preset_wp.png");

    // Real user JPEG banner test
    state.config = orig_cfg.clone();
    if !real_wp_exists {
        state.config.wallpaper_source = "preset".to_string();
        state.config.wallpaper_preset = "summer_sky".to_string();
        state.config.wallpaper_mode = "banner".to_string();
    }
    state.recompute_theme();
    sync_edit_fn(&state.theme);
    let (pw3, ph3) = panel_view.render(dpi, state, 0);
    unsafe {
        MoveWindow(panel_hwnd, 80, 90, pw3, ph3, 1);
    }
    record_cap(panel_hwnd, &panel_view.canvas, "05_expanded_real_jpg_banner.png");

    // Verify expanded top capsule bar matches panel width 1:1
    state.expanded = true;
    let (exp_cw, exp_ch) = capsule_view.render(dpi, state, pw3);
    let expanded_width_matched = exp_cw == pw3;
    unsafe {
        MoveWindow(capsule_hwnd, 80, 90 - exp_ch + 1, exp_cw, exp_ch, 1);
    }
    record_cap(capsule_hwnd, &capsule_view.canvas, "10_capsule_expanded_matched.png");
    state.expanded = false;

    // 5b. Render theme-styled custom account popup menu preview (zero native white menu!)
    let menu_canvas = crate::popup_menu::render_menu_preview(
        dpi,
        vec![
            crate::popup_menu::PopupMenuItem::Action {
                id: 1,
                label: "自动跟随当前在线账号".to_string(),
                checked: true,
            },
            crate::popup_menu::PopupMenuItem::Action {
                id: 2,
                label: "全机全部账号汇总".to_string(),
                checked: false,
            },
            crate::popup_menu::PopupMenuItem::Separator,
            crate::popup_menu::PopupMenuItem::Action {
                id: 10,
                label: "ge***y".to_string(),
                checked: false,
            },
            crate::popup_menu::PopupMenuItem::Action {
                id: 11,
                label: "da***3".to_string(),
                checked: false,
            },
            crate::popup_menu::PopupMenuItem::Action {
                id: 12,
                label: "bo***9".to_string(),
                checked: false,
            },
        ],
        &state.theme,
        Some(3),
    );
    let menu_cs = save_dib_canvas_png(&menu_canvas, &out_dir.join("11_themed_account_menu.png"));

    // 6. Force dark theme before capturing modals so native EDIT dark styling & zero-white-border
    //    guarantees are always verified deterministically!
    state.config.theme = "obsidian_dark".to_string();
    state.recompute_theme();
    sync_edit_fn(&state.theme);

    if !detail_cid.is_empty() {
        detail_view.open_for(&detail_cid);
        let (dw, dh) = detail_view.render(dpi, state);
        unsafe {
            MoveWindow(detail_hwnd, 60, 60, dw, dh, 1);
            ShowWindow(detail_hwnd, SW_SHOWNOACTIVATE);
        }
        record_cap(detail_hwnd, &detail_view.canvas, "06_detail_3charts.png");
    }

    appearance_view.ensure_controls(appearance_hwnd, dpi);
    appearance_view.load_from_config(&state.config);
    appearance_view.visible = true;
    let (aw, ah) = appearance_view.render(dpi, state);
    unsafe {
        MoveWindow(appearance_hwnd, 70, 70, aw, ah, 1);
        ShowWindow(appearance_hwnd, SW_SHOWNOACTIVATE);
    }
    record_cap(appearance_hwnd, &appearance_view.canvas, "07_appearance_studio.png");

    settings_view.ensure_controls(settings_hwnd, dpi);
    settings_view.load_from_config(&state.config);
    settings_view.visible = true;
    let (sw, sh) = settings_view.render(dpi, state);
    unsafe {
        MoveWindow(settings_hwnd, 90, 90, sw, sh, 1);
        ShowWindow(settings_hwnd, SW_SHOWNOACTIVATE);
    }
    record_cap(settings_hwnd, &settings_view.canvas, "08_settings_modal.png");

    slots_view.ensure_controls(slots_hwnd, dpi);
    slots_view.visible = true;
    let (slw, slh) = slots_view.render(dpi, state);
    unsafe {
        MoveWindow(slots_hwnd, 80, 80, slw, slh, 1);
        ShowWindow(slots_hwnd, SW_SHOWNOACTIVATE);
    }
    record_cap(slots_hwnd, &slots_view.canvas, "09_slots_modal.png");
    drop(record_cap);
    captures.push(json!({
        "file": menu_cs.file,
        "width": menu_cs.width,
        "height": menu_cs.height,
        "non_uniform_ratio": menu_cs.non_uniform_ratio,
        "used_print_window": false,
        "ok": menu_cs.ok,
    }));

    let (set_dark_ok, set_white_ratio) = check_png_low_white(&out_dir.join("08_settings_modal.png"), 0.015);
    let (slots_dark_ok, slots_white_ratio) = check_png_low_white(&out_dir.join("09_slots_modal.png"), 0.015);
    let dark_modal_edits_ok = set_dark_ok && slots_dark_ok;

    state.config = orig_cfg.clone();
    state.recompute_theme();
    sync_edit_fn(&state.theme);

    let modals_all_opaque = !has_layered_style(detail_hwnd)
        && !has_layered_style(appearance_hwnd)
        && !has_layered_style(settings_hwnd)
        && !has_layered_style(slots_hwnd)
        && !has_layered_style(tooltip.hwnd());

    // Hide & release all modals before memory/handle stress test
    for &(h, _) in &[
        (detail_hwnd, 0),
        (appearance_hwnd, 1),
        (settings_hwnd, 2),
        (slots_hwnd, 3),
        (panel_hwnd, 4),
    ] {
        unsafe {
            ShowWindow(h, SW_HIDE);
        }
    }
    detail_view.release_resources();
    appearance_view.release_resources();
    settings_view.release_resources();
    slots_view.release_resources();
    panel_view.release_resources(&mut state.wallpaper_mgr);
    state.clear_detail_reports();
    engine.clear_expanded_caches();

    // 7. 3-round expand/wallpaper/collapse memory reclamation check
    let mut mem_rounds = Vec::new();
    for round in 1..=3 {
        let (rw, rh) = panel_view.render(dpi, state, 0);
        unsafe {
            MoveWindow(panel_hwnd, 80, 90, rw, rh, 1);
            ShowWindow(panel_hwnd, SW_SHOWNOACTIVATE);
        }
        let exp_stat = query_process_resources();
        unsafe {
            ShowWindow(panel_hwnd, SW_HIDE);
        }
        panel_view.release_resources(&mut state.wallpaper_mgr);
        engine.clear_expanded_caches();
        let col_stat = query_process_resources();
        mem_rounds.push(json!({
            "round": round,
            "expanded_private_mb": ((exp_stat.private_bytes as f64) / 1_048_576.0 * 100.0).round() / 100.0,
            "collapsed_private_mb": ((col_stat.private_bytes as f64) / 1_048_576.0 * 100.0).round() / 100.0,
            "expanded_ws_mb": ((exp_stat.working_set_bytes as f64) / 1_048_576.0 * 100.0).round() / 100.0,
            "collapsed_ws_mb": ((col_stat.working_set_bytes as f64) / 1_048_576.0 * 100.0).round() / 100.0,
            "gdi_objects": col_stat.gdi_objects,
            "user_objects": col_stat.user_objects,
        }));
    }

    // 8. 20-cycle rapid theme/wallpaper/expand/collapse GDI/USER handle leak test
    let pre_20 = query_process_resources();
    let themes_cycle = ["obsidian_dark", "nordic_frost", "midnight_blue", "sakura_dusk"];
    for i in 0..20 {
        state.config.theme = themes_cycle[i % themes_cycle.len()].to_string();
        state.recompute_theme();
        sync_edit_fn(&state.theme);
        let _ = capsule_view.render(dpi, state, 0);
        let _ = panel_view.render(dpi, state, 0);
        panel_view.release_resources(&mut state.wallpaper_mgr);
    }
    let post_20 = query_process_resources();
    let gdi_delta = (post_20.gdi_objects as i64) - (pre_20.gdi_objects as i64);
    let user_delta = (post_20.user_objects as i64) - (pre_20.user_objects as i64);
    let post_20_private_mb = ((post_20.private_bytes as f64) / 1_048_576.0 * 100.0).round() / 100.0;

    // 9. Idle CPU sample over 3.0s quiet window (live message loop idle CPU is additionally measured in Phase B)
    let cpu_t0 = std::time::Instant::now();
    let cpu_c0 = process_cpu_100ns();
    std::thread::sleep(std::time::Duration::from_millis(3000));
    let cpu_c1 = process_cpu_100ns();
    let wall_100ns = (cpu_t0.elapsed().as_nanos() / 100) as f64;
    let idle_cpu_pct = if wall_100ns > 0.0 {
        (((cpu_c1.saturating_sub(cpu_c0)) as f64) / wall_100ns * 100.0 * 100.0).round() / 100.0
    } else {
        0.0
    };
    let idle_cpu_ok = idle_cpu_pct < 0.5;

    let all_caps_ok = captures.iter().all(|c| c.get("ok").and_then(|v| v.as_bool()) == Some(true));
    let layered_ok = !layered_at_100 && layered_at_85 && alpha_byte_85_ok && !layered_at_996 && modals_all_opaque;
    let handles_ok = post_20.gdi_objects < 100 && post_20.user_objects < 50 && gdi_delta <= 2 && user_delta <= 2;
    let mem_bounds_ok = mem_rounds.iter().all(|r| {
        let col = r.get("collapsed_private_mb").and_then(|v| v.as_f64()).unwrap_or(999.0);
        let exp = r.get("expanded_private_mb").and_then(|v| v.as_f64()).unwrap_or(999.0);
        col <= 12.0 && exp <= 18.0
    }) && post_20_private_mb <= 12.5;

    let all_ok = all_caps_ok
        && layered_ok
        && topmost_ok
        && drag_monotonic
        && handles_ok
        && mem_bounds_ok
        && idle_cpu_ok
        && expanded_width_matched
        && dark_modal_edits_ok;

    let metrics = json!({
        "ok": all_ok,
        "expanded_width_matched": expanded_width_matched,
        "expanded_capsule_width": exp_cw,
        "expanded_panel_width": pw3,
        "dark_modal_edits_ok": dark_modal_edits_ok,
        "settings_modal_white_ratio": set_white_ratio,
        "slots_modal_white_ratio": slots_white_ratio,
        "dpi": dpi.dpi,
        "idle_cpu_pct_3s": idle_cpu_pct,
        "idle_cpu_ok": idle_cpu_ok,
        "mem_bounds_ok": mem_bounds_ok,
        "real_wallpaper_exists": real_wp_exists,
        "live_grade": state.snapshot.as_ref().map(|s| s.grade.as_str()).unwrap_or(""),
        "live_account": state.snapshot.as_ref().map(|s| s.account.short_label.as_str()).unwrap_or(""),
        "live_active_convs": state.snapshot.as_ref().map(|s| s.active_conversations.len()).unwrap_or(0),
        "captures": captures,
        "print_window_hits": print_window_hits,
        "ws_ex_layered": {
            "at_100": layered_at_100,
            "at_85": layered_at_85,
            "alpha_byte_at_85": alpha_byte_85,
            "alpha_byte_85_ok": alpha_byte_85_ok,
            "at_996": layered_at_996,
            "modals_all_opaque": modals_all_opaque,
            "ok": layered_ok,
        },
        "topmost_ok": topmost_ok,
        "drag_15_frames": {
            "start": [sx0, sy0],
            "coords": drag_coords,
            "monotonic_ok": drag_monotonic,
        },
        "memory_baseline_collapsed": {
            "private_mb": ((mem_collapsed_baseline.private_bytes as f64) / 1_048_576.0 * 100.0).round() / 100.0,
            "ws_mb": ((mem_collapsed_baseline.working_set_bytes as f64) / 1_048_576.0 * 100.0).round() / 100.0,
            "gdi_objects": mem_collapsed_baseline.gdi_objects,
            "user_objects": mem_collapsed_baseline.user_objects,
        },
        "memory_3_rounds": mem_rounds,
        "handle_20_cycles": {
            "pre_gdi": pre_20.gdi_objects,
            "post_gdi": post_20.gdi_objects,
            "gdi_delta": gdi_delta,
            "pre_user": pre_20.user_objects,
            "post_user": post_20.user_objects,
            "user_delta": user_delta,
            "post_20_private_mb": post_20_private_mb,
            "ok": handles_ok,
        },
    });
    let _ = fs::write(
        out_dir.join("metrics.json"),
        serde_json::to_string_pretty(&metrics).unwrap_or_default(),
    );

    if all_ok {
        0
    } else {
        1
    }
}
