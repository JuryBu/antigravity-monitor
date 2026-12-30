//! Antigravity Monitor v8.1.2 — Native Rust Win32 Zero-GPU Desktop Application.
//!
//! Architecture:
//! - `#![windows_subsystem = "windows"]` (zero console flash) + transparent CLI proxy when invoked
//!   with `--json` / `--cli` / `--version` / `--check-update` / `--clean-subagents`.
//! - PerMonitorV2 High-DPI awareness + live `WM_DPICHANGED` scaling across all windows.
//! - Cross-version single-instance mutex (`Local\AntigravityMonitorSingleInstanceMutex_v1`) &
//!   wakeup event (`Local\AntigravityMonitorWakeupEvent_v1`), `--restarting` 12s wait, and
//!   3-branch Job-Object-safe self-restart.
//! - 1-HWND zero-child collapsed capsule bar + 1-HWND expanded 5-card dashboard (deterministically
//!   releases 4-5 MB DIBSection & wallpaper buffers on collapse) + 4 strictly opaque borderless modals
//!   (`detail`, `slots`, `settings`, `appearance`) + opaque anti-flash tooltip + native Win32 system tray.
//! - Dedicated background worker thread owns `AntigravityMonitorEngine` so UI dragging & painting
//!   never block for even 1 ms.
//! - `--self-test-capture <dir>` runs strictly isolated (own mutex, `--no-tray`, `--readonly`,
//!   temp config, zero global mouse input) inside hidden Win32 desktops.

#![windows_subsystem = "windows"]

mod app_state;
mod appearance_window;
mod canvas;
mod capsule_bar;
mod detail_window;
mod expanded_panel;
mod focus;
mod popup_menu;
mod settings_window;
mod slots_window;
mod test_hooks;
mod themed_edit;
mod themes;
mod tooltip;
mod tooltip_text;
mod topmost;
mod tray;
mod wallpaper;

use crate::app_state::{
    browse_folder_dialog, copy_text_to_clipboard, open_file_dialog, save_file_dialog,
    SharedUiState, UiAction, WM_APP_CLEANUP_DONE, WM_APP_DETAIL_READY, WM_APP_SLOTS_READY,
    WM_APP_SNAPSHOT, WM_APP_TRAY, WM_APP_UPDATE_RESULT, WM_APP_WAKEUP,
};
use crate::appearance_window::AppearanceWindowView;
use crate::canvas::{to_wide, DibCanvas, DpiScale};
use crate::capsule_bar::{CapsuleBarView, CapsuleHitKind};
use crate::detail_window::DetailWindowView;
use crate::expanded_panel::{
    show_account_menu_detached, show_conv_row_menu_detached, ExpandedPanelView, PanelHit,
};
use crate::settings_window::SettingsWindowView;
use crate::slots_window::SlotsWindowView;
use crate::themes::{get_next_theme_name, ThemePalette};
use crate::tooltip::TooltipWindow;
use crate::topmost::{
    apply_hwnd_dark_mode, apply_preferred_app_dark_mode, apply_win11_rounded_corners,
    apply_window_alpha, get_monitor_work_area_for_point, get_virtual_screen_bounds,
    set_window_topmost_state, TopmostWatchdog,
};
use crate::tray::{MenuSnapshot, TrayController};
use monitor_core::config::{ConfigStore, MonitorConfig};
use monitor_core::constants::{
    SINGLE_INSTANCE_MUTEX_NAME, SINGLE_INSTANCE_WAKE_EVENT_NAME,
};
use monitor_core::engine::AntigravityMonitorEngine;
use monitor_core::formatting::now_epoch_f64;
use monitor_core::models::{
    ConversationDetailReport, MonitorSnapshot, SlotCleanupResult, SlotInventorySnapshot,
    UpdateCheckResult,
};
use monitor_core::paths::resolve_app_root;
use monitor_core::serializers::{format_json_snapshot, format_text_summary};
use monitor_core::startup::{is_startup_enabled, set_startup_enabled};
use monitor_core::step_classifier::compute_cli_exit_code;
use monitor_core::updater::UpdateManager;
use monitor_core::version::read_local_version_info;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::env;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT,
    WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, GetDC, InvalidateRect, ReleaseDC,
    ScreenToClient, SetBkColor, SetTextColor, HBRUSH, HDC, HGDIOBJ, PAINTSTRUCT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, SetEvent, WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB,
    PROCESS_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_LEFT,
    VK_RIGHT,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetWindowLongPtrW, GetWindowRect, KillTimer, LoadCursorW, MoveWindow, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer,
    SetWindowPos, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, EN_CHANGE, GWLP_USERDATA,
    IDC_ARROW, MA_NOACTIVATE, MSG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOZORDER,
    SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_DPICHANGED,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_CLIPCHILDREN, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const WM_PRINTCLIENT: u32 = 0x0318;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_CAPTURECHANGED: u32 = 0x0215;

unsafe fn present_userdata_canvas(hwnd: HWND, hdc: HDC) -> bool {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const DibCanvas;
    if !ptr.is_null() {
        (*ptr).present_to(hdc);
        true
    } else {
        false
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn AttachConsole(dw_process_id: u32) -> i32;
    fn CreateMutexW(
        lp_mutex_attributes: *const core::ffi::c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> HANDLE;
    fn CreateEventW(
        lp_event_attributes: *const core::ffi::c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> HANDLE;
    fn OpenEventW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16) -> HANDLE;
    fn CreateProcessW(
        lp_application_name: *const u16,
        lp_command_line: *mut u16,
        lp_process_attributes: *const core::ffi::c_void,
        lp_thread_attributes: *const core::ffi::c_void,
        b_inherit_handles: i32,
        dw_creation_flags: u32,
        lp_environment: *const core::ffi::c_void,
        lp_current_directory: *const u16,
        lp_startup_info: *const STARTUPINFOW,
        lp_process_information: *mut PROCESS_INFORMATION,
    ) -> i32;
}

const EVENT_MODIFY_STATE: u32 = 0x0002;
const TIMER_TICK_ID: usize = 1;
const TIMER_TICK_MS: u32 = 350;
/// Live countdown tick (checks whole-second rollover; zero repaint when unchanged).
const TIMER_LIVE_CLOCK_MS: u32 = 500;
/// Relaxed tick while nothing is hovered / animated / ticking (saves wakeups at steady state).
const TIMER_IDLE_TICK_MS: u32 = 1000;
/// No interaction for this long switches the UI tick to the relaxed interval.
const INTERACTION_IDLE_MS: u64 = 4000;
const WATCHDOG_ACTIVE_MS: u64 = 700;
const WATCHDOG_IDLE_MS: u64 = 1800;

static TIMER_INTERVAL_MS: AtomicU32 = AtomicU32::new(TIMER_TICK_MS);

const CLS_CAPSULE: &str = "AgyMonitorCapsuleV8";
const CLS_PANEL: &str = "AgyMonitorPanelV8";
const CLS_DETAIL: &str = "AgyMonitorDetailV8";
const CLS_SLOTS: &str = "AgyMonitorSlotsV8";
const CLS_SETTINGS: &str = "AgyMonitorSettingsV8";
const CLS_APPEARANCE: &str = "AgyMonitorAppearanceV8";

enum EngineCmd {
    PollNow {
        force_account: bool,
        view_account: String,
        history_range: String,
    },
    UpdateConfig(MonitorConfig),
    SetQuotaFamily(String),
    LoadDetail {
        conv_id: String,
        view_account: String,
    },
    LoadFullSlots,
    RunCleanup {
        protect_min: i32,
        mode: String,
        archive_dir: String,
        dry_run: bool,
    },
    CheckUpdate {
        is_manual: bool,
    },
    ClearExpandedCaches,
    Shutdown,
}

enum EngineEvt {
    Snapshot(MonitorSnapshot),
    Detail(ConversationDetailReport),
    SlotsLoaded(SlotInventorySnapshot),
    CleanupDone(SlotCleanupResult),
    UpdateResult(UpdateCheckResult),
}

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

struct EditStyleCache {
    bg_colorref: u32,
    fg_colorref: u32,
    brush: HBRUSH,
}

thread_local! {
    static EDIT_STYLE: RefCell<EditStyleCache> = const {
        RefCell::new(EditStyleCache {
            bg_colorref: 0,
            fg_colorref: 0x00FFFFFF,
            brush: std::ptr::null_mut(),
        })
    };
}

pub(crate) fn sync_edit_style_for_theme(theme: &ThemePalette) {
    apply_preferred_app_dark_mode(!theme.is_light);
    let bg = theme.card_alt_bg.to_colorref();
    let fg = theme.text_primary.to_colorref();
    EDIT_STYLE.with(|cell| {
        if let Ok(mut st) = cell.try_borrow_mut() {
            st.fg_colorref = fg;
            if st.brush.is_null() || st.bg_colorref != bg {
                if !st.brush.is_null() {
                    unsafe {
                        DeleteObject(st.brush as HGDIOBJ);
                    }
                }
                st.brush = unsafe { CreateSolidBrush(bg) };
                st.bg_colorref = bg;
            }
        }
    });
}

pub(crate) fn cleanup_edit_style_brush() {
    EDIT_STYLE.with(|cell| {
        if let Ok(mut st) = cell.try_borrow_mut() {
            if !st.brush.is_null() {
                unsafe {
                    DeleteObject(st.brush as HGDIOBJ);
                }
                st.brush = std::ptr::null_mut();
            }
        }
    });
}

struct AppRuntime {
    app_root: PathBuf,
    config_store: ConfigStore,
    state: SharedUiState,
    capsule_hwnd: HWND,
    panel_hwnd: HWND,
    detail_hwnd: HWND,
    slots_hwnd: HWND,
    settings_hwnd: HWND,
    appearance_hwnd: HWND,
    capsule: CapsuleBarView,
    panel: ExpandedPanelView,
    detail: DetailWindowView,
    slots: SlotsWindowView,
    settings: SettingsWindowView,
    appearance: AppearanceWindowView,
    tooltip: TooltipWindow,
    tray: TrayController,
    watchdog: TopmostWatchdog,
    cmd_tx: Sender<EngineCmd>,
    evt_rx: Receiver<EngineEvt>,
    worker_handle: Option<JoinHandle<()>>,
    hover_start: Option<Instant>,
    hover_shown: bool,
    hover_source: u8, // 0=none, 1=capsule, 2=panel
    hover_cursor: (i32, i32),
    last_watchdog: Instant,
    last_poll_sent: Option<Instant>,
    next_update_check_at: Instant,
    mouse_tracking_capsule: bool,
    mouse_tracking_panel: bool,
    restart_requested: bool,
    last_clock_sec: i64,
}

thread_local! {
    static APP: RefCell<Option<AppRuntime>> = const { RefCell::new(None) };
}

fn loword_i16(l: LPARAM) -> i32 {
    (l as i16) as i32
}

fn hiword_i16(l: LPARAM) -> i32 {
    ((l >> 16) as i16) as i32
}

fn get_cursor_screen() -> (i32, i32) {
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut pt);
    }
    (pt.x, pt.y)
}

fn present_immediate(hwnd: HWND, canvas: &DibCanvas) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let dc = GetDC(hwnd);
        if !dc.is_null() {
            canvas.present_to(dc);
            ReleaseDC(hwnd, dc);
        }
    }
}

fn trigger_repaint(hwnd: HWND) {
    if !hwnd.is_null() {
        unsafe {
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    }
}

fn register_class(name: &str, proc_fn: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT) {
    let cls_w = to_wide(name);
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc_fn),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: cls_w.as_ptr(),
        };
        RegisterClassW(&wc);
    }
}

fn create_popup(class_name: &str, title: &str, ex_style: u32, extra_style: u32) -> HWND {
    let cls_w = to_wide(class_name);
    let ttl_w = to_wide(title);
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let hwnd = CreateWindowExW(
            ex_style,
            cls_w.as_ptr(),
            ttl_w.as_ptr(),
            WS_POPUP | extra_style,
            -32000,
            -32000,
            16,
            16,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if !hwnd.is_null() {
            apply_win11_rounded_corners(hwnd);
        }
        hwnd
    }
}

impl AppRuntime {
    /// Hide-side cleanup of the detail window plus all queued cached reports.
    fn release_detail_window(&mut self) {
        self.detail.release_resources();
        while let Some(cid) = self.detail.take_pending_release() {
            self.state.release_detail_report(&cid);
        }
    }

    /// Switch the UI timer interval only when it actually changes.
    fn set_timer_interval(&self, ms: u32) {
        if self.capsule_hwnd.is_null() {
            return;
        }
        if TIMER_INTERVAL_MS.load(Ordering::Relaxed) != ms {
            let ok = unsafe { SetTimer(self.capsule_hwnd, TIMER_TICK_ID, ms, None) };
            if ok != 0 {
                TIMER_INTERVAL_MS.store(ms, Ordering::Relaxed);
            }
        }
    }

    /// Record user interaction and restore the responsive tick immediately.
    fn note_ui_interaction(&mut self) {
        self.state.note_interaction();
        self.set_timer_interval(TIMER_TICK_MS);
    }

    fn ui_is_idle(&self) -> bool {
        self.hover_start.is_none()
            && !self.hover_shown
            && self.state.toast_banner.is_none()
            && self.detail.copy_feedback_ticks == 0
            && !self.state.dragging_any
            && !self.state.pending_snapshot_redraw
            && self.state.is_interaction_idle(INTERACTION_IDLE_MS)
    }

    /// Repaint only the expanded panel (for hover/scroll changes that do not touch the capsule bar).
    fn repaint_panel_only(&mut self) {
        if !self.state.expanded || !self.state.visible {
            return;
        }
        let prev_w = self.panel.last_width;
        let prev_h = self.panel.last_height;
        // Always use capsule_hwnd DPI so expanded bar and panel share one exact DPI scale
        let dpi = DpiScale::for_hwnd(self.capsule_hwnd);
        let min_w = prev_w.max(self.capsule.last_width).max(dpi.px(650));
        let (pw, ph) = self.panel.render(dpi, &mut self.state, min_w);
        if pw != prev_w || ph != prev_h {
            self.dock_and_render_panel();
        } else {
            present_immediate(self.panel_hwnd, &self.panel.canvas);
        }
    }

    /// Repaint once with the latest snapshot/subwindow data that arrived during a drag.
    fn flush_pending_snapshot_redraw(&mut self) {
        if !self.state.pending_snapshot_redraw || self.state.dragging_any {
            return;
        }
        self.state.pending_snapshot_redraw = false;
        if self.state.visible {
            if self.state.expanded {
                self.dock_and_render_panel();
            } else {
                self.render_and_size_capsule();
            }
        }
        if self.detail.visible {
            let dpi = DpiScale::for_hwnd(self.detail_hwnd);
            let _ = self.detail.render(dpi, &self.state);
            present_immediate(self.detail_hwnd, &self.detail.canvas);
        }
        if self.slots.visible {
            let dpi = DpiScale::for_hwnd(self.slots_hwnd);
            let _ = self.slots.render(dpi, &self.state);
            present_immediate(self.slots_hwnd, &self.slots.canvas);
        }
    }

    fn all_topmost_hwnds(&self) -> Vec<HWND> {
        let mut v = vec![self.capsule_hwnd];
        if self.state.expanded {
            v.push(self.panel_hwnd);
        }
        if self.detail.visible {
            v.push(self.detail_hwnd);
        }
        if self.slots.visible {
            v.push(self.slots_hwnd);
        }
        if self.settings.visible {
            v.push(self.settings_hwnd);
        }
        if self.appearance.visible {
            v.push(self.appearance_hwnd);
        }
        v
    }

    fn render_and_size_capsule(&mut self) {
        let dpi = DpiScale::for_hwnd(self.capsule_hwnd);
        let min_w = if self.state.expanded {
            dpi.px(650).max(self.panel.last_width)
        } else {
            0
        };
        let (w, h) = self.capsule.render(dpi, &self.state, min_w);
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetWindowRect(self.capsule_hwnd, &mut rc);
        }
        let (vx0, vy0, vx1, vy1) = if rc.left < -10000 {
            let (ax, ay) = (
                self.state.config.window_x.unwrap_or(0),
                self.state.config.window_y.unwrap_or(0),
            );
            get_monitor_work_area_for_point(ax, ay)
        } else {
            get_monitor_work_area_for_point((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2)
        };
        let x = if rc.left < -10000 {
            self.state
                .config
                .window_x
                .unwrap_or_else(|| vx0 + (vx1 - vx0 - w) / 2)
        } else {
            rc.left
        }
        .clamp(vx0 + 4, (vx1 - w - 4).max(vx0 + 4));
        let y = if rc.top < -10000 {
            self.state.config.window_y.unwrap_or(vy0 + 4)
        } else {
            rc.top
        }
        .clamp(vy0 + 4, (vy1 - h - 4).max(vy0 + 4));
        unsafe {
            SetWindowPos(
                self.capsule_hwnd,
                std::ptr::null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
        apply_window_alpha(self.capsule_hwnd, self.state.effective_alpha());
        present_immediate(self.capsule_hwnd, &self.capsule.canvas);
    }

    fn dock_and_render_panel(&mut self) {
        if !self.state.expanded || !self.state.visible {
            return;
        }
        let dpi = DpiScale::for_hwnd(self.capsule_hwnd);
        let mut crc: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetWindowRect(self.capsule_hwnd, &mut crc);
        }
        let (vx0, vy0, vx1, vy1) = if crc.left < -10000 {
            let (ax, ay) = (
                self.state.config.window_x.unwrap_or(0),
                self.state.config.window_y.unwrap_or(0),
            );
            get_monitor_work_area_for_point(ax, ay)
        } else {
            get_monitor_work_area_for_point((crc.left + crc.right) / 2, (crc.top + crc.bottom) / 2)
        };
        // Compute exact shared target width = max(capsule_natural_w, panel_base_w) so top bar and
        // expanded dashboard align flush edge-to-edge with 1px shared border (1:1 Python Tk parity).
        let (nat_cw, _ch) = self.capsule.measure_width(dpi, &self.state);
        let max_screen_w = (vx1 - vx0 - 8).max(dpi.px(320));
        let target_w = nat_cw.max(dpi.px(650)).min(max_screen_w);
        let (pw, ph) = self.panel.render(dpi, &mut self.state, target_w);
        // Paint the capsule bar only once at the final shared width, strictly capped to max_screen_w.
        let shared_w = pw.max(target_w).min(max_screen_w);
        let (cw, ch) = self.capsule.render_at_width(dpi, &self.state, shared_w);
        let (pw, ph) = if cw != pw {
            self.panel.render(dpi, &mut self.state, cw)
        } else {
            (pw, ph)
        };
        let cur_x = if crc.left < -10000 {
            self.state
                .config
                .window_x
                .unwrap_or_else(|| vx0 + (vx1 - vx0 - cw) / 2)
        } else {
            crc.left
        };
        let cur_y = if crc.top < -10000 {
            self.state.config.window_y.unwrap_or(vy0 + 4)
        } else {
            crc.top
        };
        let bx = cur_x.clamp(vx0 + 4, (vx1 - cw - 4).max(vx0 + 4));
        let max_bar_y = ((vy1 - 8) - (ch + ph - 1)).max(vy0 + 4);
        let by = cur_y.clamp(vy0 + 4, max_bar_y);
        let px = bx;
        let py = (by + ch - 1).clamp(vy0 + 4, (vy1 - ph - 4).max(vy0 + 4));
        unsafe {
            SetWindowPos(
                self.capsule_hwnd,
                std::ptr::null_mut(),
                bx,
                by,
                cw,
                ch,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            SetWindowPos(
                self.panel_hwnd,
                std::ptr::null_mut(),
                px,
                py,
                pw,
                ph,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
        apply_window_alpha(self.capsule_hwnd, self.state.effective_alpha());
        present_immediate(self.capsule_hwnd, &self.capsule.canvas);
        apply_window_alpha(self.panel_hwnd, self.state.effective_alpha());
        present_immediate(self.panel_hwnd, &self.panel.canvas);
    }

    /// Fast zero-redraw panel reposition while dragging the capsule bar (flush left & 1px shared border).
    fn reposition_panel_only(&self) {
        if !self.state.expanded || !self.state.visible {
            return;
        }
        let pw = self.panel.last_width;
        let ph = self.panel.last_height;
        if pw <= 0 || ph <= 0 {
            return;
        }
        let mut crc: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetWindowRect(self.capsule_hwnd, &mut crc);
        }
        let (vx0, vy0, vx1, vy1) =
            get_monitor_work_area_for_point((crc.left + crc.right) / 2, (crc.top + crc.bottom) / 2);
        // Keep left edge strictly flush with the capsule bar (same 4px margin -> zero 2px step!)
        let px = crc.left.clamp(vx0 + 4, (vx1 - pw - 4).max(vx0 + 4));
        let mut py = crc.bottom - 1;
        if py + ph > vy1 - 4 && crc.top - ph + 1 >= vy0 + 4 {
            py = crc.top - ph + 1;
        }
        py = py.clamp(vy0 + 4, (vy1 - ph - 4).max(vy0 + 4));
        unsafe {
            SetWindowPos(
                self.panel_hwnd,
                std::ptr::null_mut(),
                px,
                py,
                0,
                0,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
            );
        }
    }

    fn position_modal_near_capsule(&self, hwnd: HWND, w: i32, h: i32) -> DpiScale {
        let mut crc: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetWindowRect(self.capsule_hwnd, &mut crc);
        }
        let (vx0, vy0, vx1, vy1) = if crc.left < -10000 {
            get_virtual_screen_bounds()
        } else {
            get_monitor_work_area_for_point((crc.left + crc.right) / 2, (crc.top + crc.bottom) / 2)
        };
        let mx = ((crc.left + crc.right) / 2 - w / 2).clamp(vx0 + 12, (vx1 - w - 12).max(vx0 + 12));
        let my = (crc.bottom + 14).clamp(vy0 + 12, (vy1 - h - 12).max(vy0 + 12));
        unsafe {
            MoveWindow(hwnd, mx, my, w, h, 1);
            set_window_topmost_state(hwnd, self.state.config.topmost, false);
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        }
        DpiScale::for_hwnd(hwnd)
    }

    fn set_expanded(&mut self, exp: bool) {
        if self.state.expanded == exp {
            if exp && !self.state.visible {
                self.show_main();
            }
            return;
        }
        self.tooltip.hide();
        self.state.expanded = exp;
        if exp {
            if !self.state.visible {
                // Atomically show both capsule & expanded panel instead of flashing an orphan panel while hidden
                self.show_main();
                return;
            }
            self.dock_and_render_panel();
            set_window_topmost_state(self.panel_hwnd, self.state.config.topmost, false);
            unsafe {
                ShowWindow(self.panel_hwnd, SW_SHOWNOACTIVATE);
            }
            // Re-present AFTER ShowWindow so first frame is never clipped to empty VISRGN
            present_immediate(self.capsule_hwnd, &self.capsule.canvas);
            present_immediate(self.panel_hwnd, &self.panel.canvas);
        } else {
            unsafe {
                ShowWindow(self.panel_hwnd, SW_HIDE);
            }
            // Immediately release 4-5 MB expanded DIBSection + wallpaper buffers + wide engine caches on collapse!
            self.panel.release_resources(&mut self.state.wallpaper_mgr);
            self.panel.last_width = 0;
            self.panel.last_height = 0;
            let _ = self.cmd_tx.send(EngineCmd::ClearExpandedCaches);
            self.render_and_size_capsule();
        }
    }

    fn show_main(&mut self) {
        self.state.visible = true;
        if self.state.expanded {
            self.dock_and_render_panel();
            set_window_topmost_state(self.capsule_hwnd, self.state.config.topmost, false);
            set_window_topmost_state(self.panel_hwnd, self.state.config.topmost, false);
            unsafe {
                ShowWindow(self.capsule_hwnd, SW_SHOWNOACTIVATE);
                ShowWindow(self.panel_hwnd, SW_SHOWNOACTIVATE);
            }
            present_immediate(self.capsule_hwnd, &self.capsule.canvas);
            present_immediate(self.panel_hwnd, &self.panel.canvas);
        } else {
            self.render_and_size_capsule();
            set_window_topmost_state(self.capsule_hwnd, self.state.config.topmost, false);
            unsafe {
                ShowWindow(self.capsule_hwnd, SW_SHOWNOACTIVATE);
            }
            present_immediate(self.capsule_hwnd, &self.capsule.canvas);
        }
    }

    fn hide_to_tray(&mut self) {
        self.tooltip.hide();
        self.hover_start = None;
        self.hover_shown = false;
        self.hover_source = 0;
        self.state.visible = false;
        unsafe {
            ShowWindow(self.panel_hwnd, SW_HIDE);
            ShowWindow(self.capsule_hwnd, SW_HIDE);
        }
        self.panel.release_resources(&mut self.state.wallpaper_mgr);
        let _ = self.cmd_tx.send(EngineCmd::ClearExpandedCaches);
    }

    fn sync_all_visible_windows(&mut self) {
        self.state.recompute_theme();
        sync_edit_style_for_theme(&self.state.theme);
        let dark = !self.state.theme.is_light;
        for h in [
            self.capsule_hwnd,
            self.panel_hwnd,
            self.detail_hwnd,
            self.slots_hwnd,
            self.settings_hwnd,
            self.appearance_hwnd,
        ] {
            apply_hwnd_dark_mode(h, dark);
        }
        self.tooltip.set_topmost(self.state.config.topmost);
        if self.state.visible {
            if self.state.expanded {
                self.dock_and_render_panel();
            } else {
                self.render_and_size_capsule();
            }
        }
        if self.detail.visible {
            let dpi = DpiScale::for_hwnd(self.detail_hwnd);
            let _ = self.detail.render(dpi, &self.state);
            present_immediate(self.detail_hwnd, &self.detail.canvas);
        }
        if self.slots.visible {
            let dpi = DpiScale::for_hwnd(self.slots_hwnd);
            let _ = self.slots.render(dpi, &self.state);
            present_immediate(self.slots_hwnd, &self.slots.canvas);
            self.slots.invalidate_child_edits();
        }
        if self.settings.visible {
            let dpi = DpiScale::for_hwnd(self.settings_hwnd);
            let _ = self.settings.render(dpi, &self.state);
            present_immediate(self.settings_hwnd, &self.settings.canvas);
            self.settings.invalidate_child_edits();
        }
        if self.appearance.visible {
            let dpi = DpiScale::for_hwnd(self.appearance_hwnd);
            let _ = self.appearance.render(dpi, &self.state);
            present_immediate(self.appearance_hwnd, &self.appearance.canvas);
            self.appearance.invalidate_child_edits();
        }
    }

    fn save_patch(&mut self, patch: Map<String, Value>) {
        if self.state.read_only {
            let mut cur = serde_json::to_value(&self.state.config).unwrap_or(Value::Null);
            if let Some(obj) = cur.as_object_mut() {
                for (k, v) in patch {
                    obj.insert(k, v);
                }
            }
            self.state.config = monitor_core::config::sanitize_config_value(&cur);
        } else if let Ok(updated) = self.config_store.save_patch(&patch) {
            self.state.config = updated;
        }
        let _ = self.cmd_tx.send(EngineCmd::UpdateConfig(self.state.config.clone()));
    }

    fn apply_action(&mut self, action: UiAction) {
        match action {
            UiAction::ToggleExpand => self.set_expanded(!self.state.expanded),
            UiAction::SetExpanded(e) => self.set_expanded(e),
            UiAction::HideToTray => self.hide_to_tray(),
            UiAction::ShowMain => self.show_main(),
            UiAction::CycleTheme => {
                let next = get_next_theme_name(&self.state.config.theme).to_string();
                let mut m = Map::new();
                m.insert("theme".into(), json!(next));
                self.save_patch(m);
                self.sync_all_visible_windows();
            }
            UiAction::SelectTheme(name) => {
                let mut m = Map::new();
                m.insert("theme".into(), json!(name));
                self.save_patch(m);
                self.sync_all_visible_windows();
            }
            UiAction::ToggleTopmost => {
                let next = !self.state.config.topmost;
                let mut m = Map::new();
                m.insert("topmost".into(), json!(next));
                self.save_patch(m);
                for h in self.all_topmost_hwnds() {
                    set_window_topmost_state(h, next, false);
                }
                self.tooltip.set_topmost(next);
                self.sync_all_visible_windows();
            }
            UiAction::ToggleNotifications => {
                let next = !self.state.config.notifications_enabled;
                let mut m = Map::new();
                m.insert("notifications_enabled".into(), json!(next));
                self.save_patch(m);
                self.sync_all_visible_windows();
            }
            UiAction::ToggleStartMinimized => {
                let next = !self.state.config.start_minimized;
                let mut m = Map::new();
                m.insert("start_minimized".into(), json!(next));
                self.save_patch(m);
            }
            UiAction::ToggleAutoClean => {
                let next = !self.state.config.slot_auto_clean_enabled;
                let mut m = Map::new();
                m.insert("slot_auto_clean_enabled".into(), json!(next));
                self.save_patch(m);
                self.sync_all_visible_windows();
            }
            UiAction::ToggleStartup => {
                if !self.state.read_only {
                    let cur = is_startup_enabled(None);
                    let _ = set_startup_enabled(!cur, &self.app_root, None);
                }
            }
            UiAction::SetWindowAlpha(a) => {
                let mut m = Map::new();
                m.insert("window_alpha".into(), json!(a.clamp(0.72, 1.0)));
                self.save_patch(m);
                self.sync_all_visible_windows();
            }
            UiAction::SetViewAccount(v) => {
                self.state.view_account = v;
                self.state.conv_scroll_offset = 0;
                self.request_poll(false);
            }
            UiAction::SetHistoryRange(r) => {
                let to_30m = r.eq_ignore_ascii_case("30m");
                self.state.history_range = r;
                self.state.conv_scroll_offset = 0;
                if to_30m {
                    let _ = self.cmd_tx.send(EngineCmd::ClearExpandedCaches);
                }
                self.request_poll(false);
            }
            UiAction::SetConvFilter(f) => {
                let mut m = Map::new();
                m.insert("conv_filter".into(), json!(f));
                self.save_patch(m);
                self.state.conv_scroll_offset = 0;
                self.sync_all_visible_windows();
            }
            UiAction::SetConvListRows(rows) => {
                let mut m = Map::new();
                m.insert("conv_list_rows".into(), json!(rows.clamp(3, 12)));
                self.save_patch(m);
                self.sync_all_visible_windows();
            }
            UiAction::SetQuotaFamily(fam) => {
                let _ = self.cmd_tx.send(EngineCmd::SetQuotaFamily(fam));
                self.request_poll(false);
            }
            UiAction::PinConversation(cid) => {
                self.state.pinned_conv_id = cid;
                self.sync_all_visible_windows();
            }
            UiAction::OpenDetail(cid) => {
                self.tooltip.hide();
                self.detail.open_for(&cid);
                while let Some(old_cid) = self.detail.take_pending_release() {
                    if old_cid != cid {
                        self.state.release_detail_report(&old_cid);
                    }
                }
                let dpi = DpiScale::for_hwnd(self.capsule_hwnd);
                let (w, h) = self.detail.render(dpi, &self.state);
                let new_dpi = self.position_modal_near_capsule(self.detail_hwnd, w, h);
                if new_dpi.dpi != dpi.dpi {
                    let (w2, h2) = self.detail.render(new_dpi, &self.state);
                    let _ = self.position_modal_near_capsule(self.detail_hwnd, w2, h2);
                }
                present_immediate(self.detail_hwnd, &self.detail.canvas);
                let _ = self.cmd_tx.send(EngineCmd::LoadDetail {
                    conv_id: cid,
                    view_account: self.state.view_account.clone(),
                });
            }
            UiAction::RefreshDetail(cid) => {
                let _ = self.cmd_tx.send(EngineCmd::LoadDetail {
                    conv_id: cid,
                    view_account: self.state.view_account.clone(),
                });
            }
            UiAction::OpenSlots => {
                self.tooltip.hide();
                let dpi = DpiScale::for_hwnd(self.capsule_hwnd);
                self.slots.ensure_controls(self.slots_hwnd, dpi);
                self.slots.visible = true;
                let (w, h) = self.slots.render(dpi, &self.state);
                let new_dpi = self.position_modal_near_capsule(self.slots_hwnd, w, h);
                if new_dpi.dpi != dpi.dpi {
                    let (w2, h2) = self.slots.render(new_dpi, &self.state);
                    let _ = self.position_modal_near_capsule(self.slots_hwnd, w2, h2);
                }
                present_immediate(self.slots_hwnd, &self.slots.canvas);
                self.slots.invalidate_child_edits();
                let _ = self.cmd_tx.send(EngineCmd::LoadFullSlots);
            }
            UiAction::RefreshSlots => {
                let _ = self.cmd_tx.send(EngineCmd::LoadFullSlots);
            }
            UiAction::OpenSettings => {
                self.tooltip.hide();
                let dpi = DpiScale::for_hwnd(self.capsule_hwnd);
                self.settings.ensure_controls(self.settings_hwnd, dpi);
                self.settings.load_from_config(&self.state.config);
                self.settings.visible = true;
                let (w, h) = self.settings.render(dpi, &self.state);
                let new_dpi = self.position_modal_near_capsule(self.settings_hwnd, w, h);
                if new_dpi.dpi != dpi.dpi {
                    let (w2, h2) = self.settings.render(new_dpi, &self.state);
                    let _ = self.position_modal_near_capsule(self.settings_hwnd, w2, h2);
                }
                present_immediate(self.settings_hwnd, &self.settings.canvas);
                self.settings.invalidate_child_edits();
            }
            UiAction::OpenAppearance => {
                self.tooltip.hide();
                let dpi = DpiScale::for_hwnd(self.capsule_hwnd);
                self.appearance.ensure_controls(self.appearance_hwnd, dpi);
                self.appearance.load_from_config(&self.state.config);
                self.appearance.visible = true;
                let (w, h) = self.appearance.render(dpi, &self.state);
                let new_dpi = self.position_modal_near_capsule(self.appearance_hwnd, w, h);
                if new_dpi.dpi != dpi.dpi {
                    let (w2, h2) = self.appearance.render(new_dpi, &self.state);
                    let _ = self.position_modal_near_capsule(self.appearance_hwnd, w2, h2);
                }
                present_immediate(self.appearance_hwnd, &self.appearance.canvas);
                self.appearance.invalidate_child_edits();
            }
            UiAction::OpenAccountMenu
            | UiAction::OpenConvRowMenu(_)
            | UiAction::BrowseSettingsArchive
            | UiAction::PickAppearanceWallpaper
            | UiAction::ExportAppearancePreset
            | UiAction::ImportAppearancePreset => {
                // Handled outside APP RefCell borrow in `dispatch_ui_action`.
            }
            UiAction::CopySummary => {
                if let Some(snap) = &self.state.snapshot {
                    let txt = format_text_summary(snap);
                    copy_text_to_clipboard(self.capsule_hwnd, &txt);
                    self.state.toast_banner = Some((
                        "已复制脱敏健康摘要到剪贴板".to_string(),
                        false,
                        Instant::now() + Duration::from_secs(3),
                    ));
                    self.sync_all_visible_windows();
                }
            }
            UiAction::CopyConvSummary(cid) => {
                if let Some(snap) = &self.state.snapshot {
                    if let Some(conv) = snap
                        .active_conversations
                        .iter()
                        .chain(snap.carryover_conversations.iter())
                        .find(|c| c.conversation_id == cid)
                    {
                        let tip = crate::tooltip_text::build_conversation_tooltip(conv, &self.state.theme);
                        let lines: Vec<&str> = tip
                            .iter()
                            .map(|(txt, _, _)| txt.as_str())
                            .filter(|s| !s.starts_with("单击打开长线"))
                            .collect();
                        let body = monitor_core::formatting::sanitize_local_paths(&lines.join("\n"));
                        copy_text_to_clipboard(self.capsule_hwnd, &body);
                        self.state.toast_banner = Some((
                            format!("已复制对话 {} 诊断摘要到剪贴板", conv.short_id),
                            false,
                            Instant::now() + Duration::from_secs(3),
                        ));
                        self.sync_all_visible_windows();
                    }
                }
            }
            UiAction::CopyLogCategory(cat) => {
                if let Some(snap) = &self.state.snapshot {
                    let lines: Vec<String> = snap
                        .recent_events_by_cat
                        .get(&cat)
                        .map(|v| v.iter().map(|e| e.summary.clone()).collect())
                        .unwrap_or_default();
                    let body = if lines.is_empty() {
                        format!("[{cat}] 近 {} 分钟无异常记录", snap.sliding_window_min)
                    } else {
                        lines.join("\n")
                    };
                    copy_text_to_clipboard(self.capsule_hwnd, &body);
                    self.state.toast_banner = Some((
                        format!("已复制 {cat} 明细到剪贴板"),
                        false,
                        Instant::now() + Duration::from_secs(3),
                    ));
                    self.sync_all_visible_windows();
                }
            }
            UiAction::OpenLogDir => {
                let paths = monitor_core::paths::default_antigravity_paths(&self.app_root);
                if let Some(dir) = paths.ls_log_path.parent() {
                    let verb = to_wide("open");
                    let target = to_wide(&dir.to_string_lossy());
                    unsafe {
                        ShellExecuteW(
                            self.capsule_hwnd,
                            verb.as_ptr(),
                            target.as_ptr(),
                            std::ptr::null(),
                            std::ptr::null(),
                            SW_SHOW as i32,
                        );
                    }
                }
            }
            UiAction::CheckUpdateNow => {
                let _ = self.cmd_tx.send(EngineCmd::CheckUpdate { is_manual: true });
            }
            UiAction::OpenUpdatePage => {
                let url = UpdateManager::new(self.app_root.clone()).release_page_url();
                let verb = to_wide("open");
                let target = to_wide(&url);
                unsafe {
                    ShellExecuteW(
                        self.capsule_hwnd,
                        verb.as_ptr(),
                        target.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        SW_SHOW as i32,
                    );
                }
            }
            UiAction::TriggerRefresh => self.request_poll(true),
            UiAction::RunSlotCleanup {
                protect_min,
                mode,
                archive_dir,
                dry_run,
            } => {
                let _ = self.cmd_tx.send(EngineCmd::RunCleanup {
                    protect_min,
                    mode,
                    archive_dir,
                    dry_run,
                });
            }
            UiAction::SaveConfigPatch(patch) => {
                let prev_topmost = self.state.config.topmost;
                self.state.appearance_preview = None;
                self.state.alpha_preview = None;
                self.save_patch(patch);
                if self.state.config.topmost != prev_topmost {
                    let top = self.state.config.topmost;
                    for h in self.all_topmost_hwnds() {
                        set_window_topmost_state(h, top, false);
                    }
                    self.tooltip.set_topmost(top);
                }
                unsafe {
                    if !self.settings.visible {
                        ShowWindow(self.settings_hwnd, SW_HIDE);
                    }
                    if !self.appearance.visible {
                        ShowWindow(self.appearance_hwnd, SW_HIDE);
                        self.appearance.mini_wp_mgr.release_pixel_buffers();
                    }
                }
                self.sync_all_visible_windows();
                self.request_poll(false);
            }
            UiAction::PreviewAppearance(opt) => {
                self.state.appearance_preview = opt;
                if self.state.appearance_preview.is_none() && !self.appearance.visible {
                    unsafe {
                        ShowWindow(self.appearance_hwnd, SW_HIDE);
                    }
                    self.appearance.mini_wp_mgr.release_pixel_buffers();
                }
                self.sync_all_visible_windows();
            }
            UiAction::PreviewAlpha(opt) => {
                self.state.alpha_preview = opt;
                if opt.is_none() && !self.settings.visible {
                    unsafe {
                        ShowWindow(self.settings_hwnd, SW_HIDE);
                    }
                }
                self.sync_all_visible_windows();
            }
            UiAction::SaveWindowPosition(x, y) => {
                let mut m = Map::new();
                m.insert("window_x".into(), json!(x));
                m.insert("window_y".into(), json!(y));
                self.save_patch(m);
            }
            UiAction::RestartApp => {
                self.restart_requested = true;
                self.cleanup_and_quit();
            }
            UiAction::QuitApp => {
                self.cleanup_and_quit();
            }
        }
    }

    fn request_poll(&mut self, force_account: bool) {
        self.last_poll_sent = Some(Instant::now());
        let _ = self.cmd_tx.send(EngineCmd::PollNow {
            force_account,
            view_account: self.state.view_account.clone(),
            history_range: self.state.history_range.clone(),
        });
    }

    fn drain_engine_events(&mut self) {
        let mut got_snap = false;
        while let Ok(evt) = self.evt_rx.try_recv() {
            match evt {
                EngineEvt::Snapshot(snap) => {
                    let tip = format!(
                        "Antigravity 监控器 v{} · {} ({})",
                        monitor_core::version::APP_VERSION,
                        snap.grade,
                        if snap.account.short_label.is_empty() {
                            "离线"
                        } else {
                            snap.account.short_label.as_str()
                        }
                    );
                    self.tray.update_status(&snap.level, &tip);
                    if self.state.config.notifications_enabled {
                        for (_, title, msg) in &snap.alerts {
                            self.tray.notify(title, msg);
                        }
                    }
                    self.state.snapshot = Some(snap);
                    got_snap = true;
                }
                EngineEvt::Detail(rep) => {
                    let cid = rep.conversation_id.clone();
                    self.state.insert_detail_report(cid, rep);
                    if self.detail.visible {
                        if self.state.dragging_any {
                            self.state.pending_snapshot_redraw = true;
                        } else {
                            let dpi = DpiScale::for_hwnd(self.detail_hwnd);
                            let _ = self.detail.render(dpi, &self.state);
                            present_immediate(self.detail_hwnd, &self.detail.canvas);
                        }
                    }
                }
                EngineEvt::SlotsLoaded(full) => {
                    self.state.full_slot_inventory = Some(full);
                    if self.slots.visible {
                        if self.state.dragging_any {
                            self.state.pending_snapshot_redraw = true;
                        } else {
                            let dpi = DpiScale::for_hwnd(self.slots_hwnd);
                            let _ = self.slots.render(dpi, &self.state);
                            present_immediate(self.slots_hwnd, &self.slots.canvas);
                        }
                    }
                }
                EngineEvt::CleanupDone(res) => {
                    self.slots.cleaning_busy = false;
                    self.slots.status_banner = if !res.error.is_empty() {
                        format!(
                            "清理中止: {}",
                            monitor_core::formatting::sanitize_local_paths(&res.error)
                        )
                    } else {
                        format!(
                            "已安全清理 {}/{} 条老旧子代理，释放 {}，剩余 {} 条",
                            res.removed_count,
                            res.candidate_count,
                            monitor_core::formatting::format_bytes_human(res.freed_bytes),
                            res.remaining_db_count
                        )
                    };
                    self.state.last_cleanup = Some(res);
                    let _ = self.cmd_tx.send(EngineCmd::LoadFullSlots);
                    if self.state.dragging_any {
                        self.state.pending_snapshot_redraw = true;
                    } else {
                        self.sync_all_visible_windows();
                    }
                }
                EngineEvt::UpdateResult(res) => {
                    if res.has_update && self.state.config.notifications_enabled {
                        self.tray.notify(
                            &format!("发现监控器新版本 v{}", res.remote_version),
                            &res.summary,
                        );
                    }
                    self.state.latest_update = Some(res);
                    if self.state.dragging_any {
                        self.state.pending_snapshot_redraw = true;
                    } else {
                        self.sync_all_visible_windows();
                    }
                }
            }
        }
        if got_snap {
            self.last_clock_sec = now_epoch_f64().floor() as i64;
            if self.state.dragging_any {
                // Keep dragging 100% smooth: defer the repaint until the mouse is released.
                self.state.pending_snapshot_redraw = true;
            } else if self.state.visible {
                self.state.pending_snapshot_redraw = false;
                if self.state.expanded {
                    self.dock_and_render_panel();
                } else {
                    self.render_and_size_capsule();
                }
            }
            if self.slots.visible && !self.state.dragging_any {
                let dpi = DpiScale::for_hwnd(self.slots_hwnd);
                let _ = self.slots.render(dpi, &self.state);
                present_immediate(self.slots_hwnd, &self.slots.canvas);
            }
        }
    }

    fn has_live_ticking_ui(&self) -> bool {
        if !self.state.visible {
            return false;
        }
        let Some(snap) = self.state.snapshot.as_ref() else {
            return false;
        };
        if snap.is_historical_rating || snap.is_custom_account_view || snap.grade == "IDLE" {
            return false;
        }
        if self.state.expanded {
            return true;
        }
        self.state.config.bar_show_freshness
            && crate::focus::resolve_focus(snap, self.state.pinned_conv_id.as_deref())
                .freshness_remaining_sec
                .is_some()
    }

    fn on_timer_tick(&mut self) {
        self.flush_pending_snapshot_redraw();
        let idle = self.ui_is_idle();
        let live_ticking = self.has_live_ticking_ui();
        let target_ms = if !idle {
            TIMER_TICK_MS
        } else if live_ticking {
            TIMER_LIVE_CLOCK_MS
        } else {
            TIMER_IDLE_TICK_MS
        };
        self.set_timer_interval(target_ms);
        if self.detail.copy_feedback_ticks > 0 {
            self.detail.copy_feedback_ticks -= 1;
            if self.detail.visible && self.detail.copy_feedback_ticks == 0 && !self.state.dragging_any {
                let dpi = DpiScale::for_hwnd(self.detail_hwnd);
                let _ = self.detail.render(dpi, &self.state);
                present_immediate(self.detail_hwnd, &self.detail.canvas);
            }
        }
        if self.slots.visible
            && self.slots.confirm_clean_until.is_some()
            && !self.slots.is_clean_armed()
            && !self.state.dragging_any
        {
            self.slots.confirm_clean_until = None;
            if self.slots.status_banner.starts_with("⚠ 请") {
                self.slots.status_banner.clear();
            }
            let dpi = DpiScale::for_hwnd(self.slots_hwnd);
            let _ = self.slots.render(dpi, &self.state);
            present_immediate(self.slots_hwnd, &self.slots.canvas);
        }
        if let Some((_, _, exp)) = self.state.toast_banner {
            if Instant::now() >= exp {
                self.state.toast_banner = None;
                if self.state.visible && self.state.expanded {
                    if self.state.dragging_any {
                        self.state.pending_snapshot_redraw = true;
                    } else {
                        self.dock_and_render_panel();
                    }
                }
            }
        }
        // Smooth 1-second countdown & clock rollover (pure in-memory repaint, zero disk/SQLite I/O)
        if live_ticking && !self.state.dragging_any {
            let cur_sec = now_epoch_f64().floor() as i64;
            if cur_sec != self.last_clock_sec {
                self.last_clock_sec = cur_sec;
                if self.state.expanded {
                    self.repaint_panel_only();
                    let dpi = DpiScale::for_hwnd(self.capsule_hwnd);
                    let w = self.panel.last_width.max(self.capsule.last_width);
                    let _ = self.capsule.render_at_width(dpi, &self.state, w);
                    present_immediate(self.capsule_hwnd, &self.capsule.canvas);
                } else {
                    self.render_and_size_capsule();
                }
                // Keep open freshness tooltip 100% in sync with the capsule bar & freshness card!
                if self.hover_shown {
                    let is_fresh_tip = (self.hover_source == 1
                        && self.capsule.hover_kind == CapsuleHitKind::Freshness)
                        || (self.hover_source == 2
                            && matches!(self.panel.hover, PanelHit::FreshnessCard));
                    if is_fresh_tip {
                        let lines = match self.hover_source {
                            1 => self.capsule.build_tooltip_for(self.capsule.hover_kind, &self.state),
                            2 => self.panel.build_tooltip_for(&self.panel.hover, &self.state),
                            _ => None,
                        };
                        if let Some(l) = lines {
                            self.tooltip.show(
                                self.hover_cursor.0,
                                self.hover_cursor.1,
                                l,
                                &self.state.theme,
                            );
                        }
                    }
                }
            }
        }
        // Poll scheduling
        let poll_ms = self.state.config.poll_interval_ms.clamp(1000, 30_000) as u64;
        if !self.state.dragging_any
            && self
                .last_poll_sent
                .map_or(true, |t| t.elapsed() >= Duration::from_millis(poll_ms))
        {
            self.request_poll(false);
        }
        // Topmost watchdog (~700ms while interacting, relaxed when idle)
        let watchdog_ms = if idle { WATCHDOG_IDLE_MS } else { WATCHDOG_ACTIVE_MS };
        if !self.state.dragging_any
            && self.state.visible
            && self.last_watchdog.elapsed() >= Duration::from_millis(watchdog_ms)
        {
            self.last_watchdog = Instant::now();
            let hwnds = self.all_topmost_hwnds();
            self.watchdog.tick(&hwnds, self.state.config.topmost);
        }
        // Delayed tooltip reveal (350ms hover dwell)
        if !self.hover_shown && !self.state.dragging_any {
            if let Some(st) = self.hover_start {
                if st.elapsed() >= Duration::from_millis(350) {
                    let lines = match self.hover_source {
                        1 => self.capsule.build_tooltip_for(self.capsule.hover_kind, &self.state),
                        2 => self.panel.build_tooltip_for(&self.panel.hover, &self.state),
                        _ => None,
                    };
                    if let Some(l) = lines {
                        self.tooltip.show(
                            self.hover_cursor.0,
                            self.hover_cursor.1,
                            l,
                            &self.state.theme,
                        );
                        self.hover_shown = true;
                    }
                }
            }
        }
        // Periodic update check (forward deadline; never subtract Duration from Instant on low-uptime Windows boot!)
        if self.state.config.update_check_enabled && Instant::now() >= self.next_update_check_at {
            let mins = self.state.config.update_check_interval_min.max(15) as u64;
            self.next_update_check_at = Instant::now() + Duration::from_secs(mins * 60);
            let _ = self.cmd_tx.send(EngineCmd::CheckUpdate { is_manual: false });
        }
    }

    fn cleanup_and_quit(&mut self) {
        let _ = self.cmd_tx.send(EngineCmd::Shutdown);
        self.tooltip.destroy();
        self.tray.remove_icon();
        self.panel.release_resources(&mut self.state.wallpaper_mgr);
        self.detail.release_resources();
        self.slots.release_resources();
        self.state.full_slot_inventory = None;
        self.settings.release_resources();
        self.appearance.release_resources();
        cleanup_edit_style_brush();
        unsafe {
            KillTimer(self.capsule_hwnd, TIMER_TICK_ID);
            for h in [
                self.appearance_hwnd,
                self.settings_hwnd,
                self.slots_hwnd,
                self.detail_hwnd,
                self.panel_hwnd,
                self.capsule_hwnd,
            ] {
                if !h.is_null() {
                    DestroyWindow(h);
                }
            }
            PostQuitMessage(0);
        }
        if let Some(h) = self.worker_handle.take() {
            let _ = h.join();
        }
    }
}

fn with_app<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut AppRuntime) -> R,
{
    APP.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return None;
        };
        borrow.as_mut().map(f)
    })
}

/// Dispatch a UI action safely: modal menus and native file/folder pickers execute
/// strictly OUTSIDE `APP`'s RefCell borrow so WM_TIMER / WM_PAINT / WM_APP_SNAPSHOT
/// can never cause re-entrant BorrowMutError panics.
fn dispatch_ui_action(action: UiAction) {
    match action {
        UiAction::OpenAccountMenu => {
            let info = with_app(|app| {
                app.tooltip.hide();
                let accts = app
                    .state
                    .snapshot
                    .as_ref()
                    .map(|s| s.available_accounts.clone())
                    .unwrap_or_default();
                (
                    app.panel_hwnd,
                    app.state.view_account.clone(),
                    accts,
                    app.state.theme.clone(),
                )
            });
            if let Some((hwnd, view_acct, accts, theme)) = info {
                if let Some(next_act) = show_account_menu_detached(hwnd, &view_acct, &accts, &theme) {
                    dispatch_ui_action(next_act);
                }
            }
        }
        UiAction::OpenConvRowMenu(cid) => {
            let info = with_app(|app| {
                app.tooltip.hide();
                let is_pin = app.state.pinned_conv_id.as_deref() == Some(cid.as_str());
                (app.panel_hwnd, is_pin, app.state.theme.clone())
            });
            if let Some((hwnd, is_pin, theme)) = info {
                if let Some(next_act) = show_conv_row_menu_detached(hwnd, &cid, is_pin, &theme) {
                    dispatch_ui_action(next_act);
                }
            }
        }
        UiAction::BrowseSettingsArchive => {
            let (owner, dark) = with_app(|app| (app.settings_hwnd, !app.state.theme.is_light))
                .unwrap_or((std::ptr::null_mut(), true));
            if let Some(dir) = browse_folder_dialog(owner, "选择子代理清理归档目录", dark) {
                with_app(|app| {
                    app.settings.apply_browsed_archive_dir(&dir);
                    let dpi = DpiScale::for_hwnd(app.settings_hwnd);
                    let _ = app.settings.render(dpi, &app.state);
                    present_immediate(app.settings_hwnd, &app.settings.canvas);
                });
            }
        }
        UiAction::PickAppearanceWallpaper => {
            let (owner, dark) = with_app(|app| (app.appearance_hwnd, app.appearance.current_is_dark()))
                .unwrap_or((std::ptr::null_mut(), true));
            if let Some(p) = open_file_dialog(
                owner,
                "选择壁纸图片",
                &[("图片文件 (*.png;*.jpg;*.jpeg;*.webp;*.bmp)", "*.png;*.jpg;*.jpeg;*.webp;*.bmp")],
                dark,
            ) {
                let next_act = with_app(|app| {
                    let act = app.appearance.apply_picked_wallpaper(&p);
                    let dpi = DpiScale::for_hwnd(app.appearance_hwnd);
                    let _ = app.appearance.render(dpi, &app.state);
                    present_immediate(app.appearance_hwnd, &app.appearance.canvas);
                    act
                })
                .flatten();
                if let Some(a) = next_act {
                    dispatch_ui_action(a);
                }
            }
        }
        UiAction::ExportAppearancePreset => {
            let (owner, dark) = with_app(|app| (app.appearance_hwnd, app.appearance.current_is_dark()))
                .unwrap_or((std::ptr::null_mut(), true));
            if let Some(p) = save_file_dialog(
                owner,
                "导出外观预设 JSON（自动剔除本地壁纸路径）",
                "appearance-preset.json",
                &[("JSON 文件 (*.json)", "*.json")],
                "json",
                dark,
            ) {
                with_app(|app| {
                    app.appearance.export_preset_to(&p);
                    let dpi = DpiScale::for_hwnd(app.appearance_hwnd);
                    let _ = app.appearance.render(dpi, &app.state);
                    present_immediate(app.appearance_hwnd, &app.appearance.canvas);
                });
            }
        }
        UiAction::ImportAppearancePreset => {
            let (owner, dark) = with_app(|app| (app.appearance_hwnd, app.appearance.current_is_dark()))
                .unwrap_or((std::ptr::null_mut(), true));
            if let Some(p) = open_file_dialog(
                owner,
                "导入外观预设 JSON",
                &[("JSON 文件 (*.json)", "*.json")],
                dark,
            ) {
                let next_act = with_app(|app| {
                    let act = app.appearance.import_preset_from(&p);
                    let dpi = DpiScale::for_hwnd(app.appearance_hwnd);
                    let _ = app.appearance.render(dpi, &app.state);
                    present_immediate(app.appearance_hwnd, &app.appearance.canvas);
                    act
                })
                .flatten();
                if let Some(a) = next_act {
                    dispatch_ui_action(a);
                }
            }
        }
        other => {
            with_app(|app| app.apply_action(other));
        }
    }
}

fn handle_ctlcolor_edit(wparam: WPARAM) -> LRESULT {
    EDIT_STYLE.with(|cell| {
        if let Ok(st) = cell.try_borrow() {
            if !st.brush.is_null() {
                let hdc = wparam as HDC;
                unsafe {
                    SetTextColor(hdc, st.fg_colorref);
                    SetBkColor(hdc, st.bg_colorref);
                }
                return st.brush as LRESULT;
            }
        }
        0
    })
}

unsafe extern "system" fn capsule_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tb_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if tb_msg != 0 && msg == tb_msg {
        with_app(|app| app.tray.on_taskbar_recreated());
        return 0;
    }

    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if with_app(|app| app.capsule.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_PRINTCLIENT => {
            let hdc = wparam as HDC;
            if with_app(|app| app.capsule.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            0
        }
        WM_DPICHANGED => {
            with_app(|app| {
                if app.state.expanded {
                    app.dock_and_render_panel();
                } else {
                    app.render_and_size_capsule();
                }
            });
            0
        }
        WM_MOUSEMOVE => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            with_app(|app| {
                app.note_ui_interaction();
                if !app.mouse_tracking_capsule {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut tme);
                    app.mouse_tracking_capsule = true;
                }
                if app.capsule.drag.mouse_down {
                    app.tooltip.hide();
                    app.hover_shown = false;
                    if let Some((_nx, _ny)) = app.capsule.on_mouse_move_drag(hwnd, sx, sy) {
                        app.state.dragging_any = true;
                        if app.state.expanded {
                            app.reposition_panel_only();
                        }
                    }
                    return;
                }
                let hit = app.capsule.hit_test(cx, cy);
                if hit != app.capsule.hover_kind {
                    app.capsule.hover_kind = hit;
                    app.tooltip.hide();
                    app.hover_shown = false;
                    app.hover_source = if hit == CapsuleHitKind::None { 0 } else { 1 };
                    app.hover_start = if hit == CapsuleHitKind::None { None } else { Some(Instant::now()) };
                    app.hover_cursor = (sx, sy);
                    app.render_and_size_capsule();
                } else {
                    app.hover_cursor = (sx, sy);
                }
            });
            0
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                app.mouse_tracking_capsule = false;
                if app.capsule.hover_kind != CapsuleHitKind::None {
                    app.capsule.hover_kind = CapsuleHitKind::None;
                    app.render_and_size_capsule();
                }
                if app.hover_source == 1 {
                    app.hover_source = 0;
                    app.hover_start = None;
                    app.hover_shown = false;
                    app.tooltip.hide();
                }
            });
            0
        }
        WM_LBUTTONDOWN => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            SetCapture(hwnd);
            with_app(|app| {
                app.tooltip.hide();
                app.hover_shown = false;
                app.capsule.begin_mouse_down(hwnd, cx, cy, sx, sy);
            });
            0
        }
        WM_LBUTTONUP => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let action = with_app(|app| {
                app.state.dragging_any = false;
                let act = app.capsule.finish_mouse_up(cx, cy);
                app.note_ui_interaction();
                app.flush_pending_snapshot_redraw();
                act
            })
            .flatten();
            // ReleaseCapture AFTER finish_mouse_up consumes drag.mouse_down/dragging;
            // ReleaseCapture synchronously dispatches WM_CAPTURECHANGED which clears mouse_down!
            ReleaseCapture();
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_CAPTURECHANGED => {
            with_app(|app| {
                if app.capsule.drag.mouse_down || app.capsule.drag.dragging || app.state.dragging_any {
                    app.capsule.drag.mouse_down = false;
                    app.capsule.drag.dragging = false;
                    app.state.dragging_any = false;
                    app.flush_pending_snapshot_redraw();
                }
            });
            0
        }
        WM_RBUTTONUP => {
            let snap = with_app(|app| {
                app.tooltip.hide();
                MenuSnapshot::from_state(&app.state, true)
            });
            if let Some(ms) = snap {
                if let Some(act) = TrayController::show_popup_menu_detached(hwnd, &ms) {
                    dispatch_ui_action(act);
                }
            }
            0
        }
        WM_APP_TRAY => {
            let ev = (lparam & 0xFFFF) as u32;
            match ev {
                WM_LBUTTONUP => {
                    with_app(|app| {
                        if app.state.visible {
                            app.hide_to_tray();
                        } else {
                            app.show_main();
                        }
                    });
                }
                WM_RBUTTONUP => {
                    let snap = with_app(|app| {
                        app.tooltip.hide();
                        MenuSnapshot::from_state(&app.state, true)
                    });
                    if let Some(ms) = snap {
                        if let Some(act) = TrayController::show_popup_menu_detached(hwnd, &ms) {
                            dispatch_ui_action(act);
                        }
                    }
                }
                _ => {}
            }
            0
        }
        WM_APP_SNAPSHOT | WM_APP_DETAIL_READY | WM_APP_SLOTS_READY | WM_APP_CLEANUP_DONE
        | WM_APP_UPDATE_RESULT => {
            with_app(|app| app.drain_engine_events());
            0
        }
        WM_APP_WAKEUP => {
            with_app(|app| app.show_main());
            0
        }
        WM_TIMER => {
            if wparam == TIMER_TICK_ID {
                with_app(|app| app.on_timer_tick());
            }
            0
        }
        WM_CLOSE => {
            with_app(|app| app.cleanup_and_quit());
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn panel_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if with_app(|app| app.panel.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_PRINTCLIENT => {
            let hdc = wparam as HDC;
            if with_app(|app| app.panel.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            0
        }
        WM_DPICHANGED => {
            with_app(|app| app.dock_and_render_panel());
            0
        }
        WM_MOUSEMOVE => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            with_app(|app| {
                app.note_ui_interaction();
                if !app.mouse_tracking_panel {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut tme);
                    app.mouse_tracking_panel = true;
                }
                if app.panel.resize_dragging {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let dy = sy - app.panel.resize_start_y;
                    let row_step = dpi.px(26).max(16);
                    let delta_rows = (dy as f64 / row_step as f64).round() as i32;
                    let new_rows = (app.panel.resize_start_rows + delta_rows).clamp(3, 12);
                    if new_rows != app.state.config.conv_list_rows {
                        app.state.config.conv_list_rows = new_rows;
                        app.dock_and_render_panel();
                    }
                    return;
                }
                let hit = app.panel.hit_test(cx, cy);
                if hit != app.panel.hover {
                    app.panel.hover = hit.clone();
                    app.tooltip.hide();
                    app.hover_shown = false;
                    app.hover_source = if hit == PanelHit::None { 0 } else { 2 };
                    app.hover_start = if hit == PanelHit::None { None } else { Some(Instant::now()) };
                    app.hover_cursor = (sx, sy);
                    app.repaint_panel_only();
                } else {
                    app.hover_cursor = (sx, sy);
                }
            });
            0
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                app.mouse_tracking_panel = false;
                if app.panel.hover != PanelHit::None {
                    app.panel.hover = PanelHit::None;
                    app.repaint_panel_only();
                }
                if app.hover_source == 2 {
                    app.hover_source = 0;
                    app.hover_start = None;
                    app.hover_shown = false;
                    app.tooltip.hide();
                }
            });
            0
        }
        WM_LBUTTONDOWN => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (_sx, sy) = get_cursor_screen();
            with_app(|app| {
                app.tooltip.hide();
                app.hover_shown = false;
                if app.panel.hit_test(cx, cy) == PanelHit::ResizeGrip {
                    app.panel.resize_dragging = true;
                    app.panel.resize_start_y = sy;
                    app.panel.resize_start_rows = app.state.config.conv_list_rows;
                    app.state.dragging_any = true;
                    SetCapture(hwnd);
                }
            });
            0
        }
        WM_LBUTTONUP => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (was_resizing, action) = with_app(|app| {
                app.note_ui_interaction();
                if app.panel.resize_dragging {
                    app.panel.resize_dragging = false;
                    app.state.dragging_any = false;
                    app.flush_pending_snapshot_redraw();
                    return (true, Some(UiAction::SetConvListRows(app.state.config.conv_list_rows)));
                }
                (false, app.panel.on_click(hwnd, cx, cy, &app.state))
            })
            .unwrap_or((false, None));
            if was_resizing {
                ReleaseCapture();
            }
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_CAPTURECHANGED => {
            with_app(|app| {
                if app.panel.resize_dragging {
                    app.panel.resize_dragging = false;
                    app.state.dragging_any = false;
                    app.flush_pending_snapshot_redraw();
                }
            });
            0
        }
        WM_RBUTTONUP => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let action = with_app(|app| {
                app.tooltip.hide();
                app.panel.on_right_click(hwnd, cx, cy, &app.state)
            })
            .flatten();
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) as i16) as i32;
            let mut pt = POINT {
                x: loword_i16(lparam),
                y: hiword_i16(lparam),
            };
            ScreenToClient(hwnd, &mut pt);
            with_app(|app| {
                app.note_ui_interaction();
                if app.panel.on_wheel(pt.x, pt.y, delta, &mut app.state) {
                    app.tooltip.hide();
                    app.hover_shown = false;
                    app.repaint_panel_only();
                    let new_hit = app.panel.hit_test(pt.x, pt.y);
                    if new_hit != app.panel.hover {
                        app.panel.hover = new_hit;
                        app.repaint_panel_only();
                    }
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn detail_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if with_app(|app| app.detail.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_PRINTCLIENT => {
            let hdc = wparam as HDC;
            if with_app(|app| app.detail.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            0
        }
        WM_DPICHANGED => {
            with_app(|app| {
                let dpi = DpiScale::for_hwnd(hwnd);
                let (w, h) = app.detail.render(dpi, &app.state);
                SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
                present_immediate(hwnd, &app.detail.canvas);
            });
            0
        }
        WM_MOUSEMOVE => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            with_app(|app| {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                if app.detail.on_mouse_move(cx, cy, sx, sy) {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.detail.render(dpi, &app.state);
                    present_immediate(hwnd, &app.detail.canvas);
                }
            });
            0
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                if app.detail.hover_idx.is_some()
                    || app.detail.hover_hit != crate::detail_window::DetailHit::None
                {
                    app.detail.hover_idx = None;
                    app.detail.hover_hit = crate::detail_window::DetailHit::None;
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.detail.render(dpi, &app.state);
                    present_immediate(hwnd, &app.detail.canvas);
                }
            });
            0
        }
        WM_LBUTTONDOWN => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            with_app(|app| {
                let redraw = app.detail.on_mouse_down(cx, cy, sx, sy);
                if app.detail.has_active_capture() {
                    SetCapture(hwnd);
                    if app.detail.dragging || app.detail.drag_armed {
                        app.state.dragging_any = true;
                    }
                }
                if redraw && !app.detail.dragging {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.detail.render(dpi, &app.state);
                    present_immediate(hwnd, &app.detail.canvas);
                }
            });
            0
        }
        WM_LBUTTONUP => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (had_capture, action) = with_app(|app| {
                app.note_ui_interaction();
                let had_cap = app.detail.has_active_capture();
                let was_dragging = app.detail.dragging || app.detail.drag_armed;
                if was_dragging {
                    app.state.dragging_any = false;
                }
                let (act, redraw) = app.detail.on_mouse_up(cx, cy, &app.state);
                if !app.detail.visible {
                    ShowWindow(hwnd, SW_HIDE);
                    app.release_detail_window();
                } else if redraw {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.detail.render(dpi, &app.state);
                    present_immediate(hwnd, &app.detail.canvas);
                }
                if was_dragging {
                    app.flush_pending_snapshot_redraw();
                }
                (had_cap, act)
            })
            .unwrap_or((false, None));
            if had_capture {
                ReleaseCapture();
            }
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_CAPTURECHANGED => {
            with_app(|app| {
                if app.detail.has_active_capture() || app.state.dragging_any {
                    app.detail.cancel_interaction();
                    app.state.dragging_any = false;
                    app.flush_pending_snapshot_redraw();
                }
            });
            0
        }
        WM_KEYDOWN => {
            let vk = wparam as u16;
            with_app(|app| {
                if vk == VK_ESCAPE {
                    ShowWindow(hwnd, SW_HIDE);
                    app.release_detail_window();
                } else if vk == VK_LEFT || vk == VK_RIGHT {
                    let rep = app.state.detail_reports.get(&app.detail.conv_id);
                    if app.detail.step_selection(if vk == VK_LEFT { -1 } else { 1 }, rep) {
                        let dpi = DpiScale::for_hwnd(hwnd);
                        let _ = app.detail.render(dpi, &app.state);
                        present_immediate(hwnd, &app.detail.canvas);
                    }
                }
            });
            0
        }
        WM_CLOSE => {
            with_app(|app| {
                ShowWindow(hwnd, SW_HIDE);
                app.release_detail_window();
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn slots_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_CTLCOLOREDIT => with_app(|app| app.slots.handle_ctlcolor_edit(wparam as HDC))
            .filter(|&r| r != 0)
            .unwrap_or_else(|| handle_ctlcolor_edit(wparam)),
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if with_app(|app| app.slots.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_PRINTCLIENT => {
            let hdc = wparam as HDC;
            if with_app(|app| app.slots.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            0
        }
        WM_DPICHANGED => {
            with_app(|app| {
                let dpi = DpiScale::for_hwnd(hwnd);
                let (w, h) = app.slots.render(dpi, &app.state);
                SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
                present_immediate(hwnd, &app.slots.canvas);
            });
            0
        }
        WM_COMMAND => {
            if ((wparam >> 16) as u32) == EN_CHANGE {
                with_app(|app| {
                    if app.slots.sync_search_text() {
                        let dpi = DpiScale::for_hwnd(hwnd);
                        let _ = app.slots.render(dpi, &app.state);
                        trigger_repaint(hwnd);
                    }
                });
            }
            0
        }
        WM_MOUSEMOVE => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            with_app(|app| {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                if app.slots.on_mouse_move(cx, cy, sx, sy) {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.slots.render(dpi, &app.state);
                    present_immediate(hwnd, &app.slots.canvas);
                }
            });
            0
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                if app.slots.hover_hit != crate::slots_window::SlotsHit::None {
                    app.slots.hover_hit = crate::slots_window::SlotsHit::None;
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.slots.render(dpi, &app.state);
                    present_immediate(hwnd, &app.slots.canvas);
                }
            });
            0
        }
        WM_LBUTTONDOWN => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            with_app(|app| {
                let started_drag = app.slots.on_mouse_down(cx, cy, sx, sy);
                if app.slots.has_active_capture() {
                    SetCapture(hwnd);
                    if started_drag {
                        app.state.dragging_any = true;
                    }
                }
            });
            0
        }
        WM_LBUTTONUP => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (had_capture, action) = with_app(|app| {
                app.note_ui_interaction();
                let had_cap = app.slots.has_active_capture();
                let was_dragging = app.slots.dragging;
                if was_dragging {
                    app.state.dragging_any = false;
                }
                let (act, redraw) = app.slots.on_mouse_up(cx, cy, &app.state);
                if !app.slots.visible {
                    ShowWindow(hwnd, SW_HIDE);
                    app.slots.release_resources();
                    app.state.full_slot_inventory = None;
                } else if redraw {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.slots.render(dpi, &app.state);
                    present_immediate(hwnd, &app.slots.canvas);
                }
                if was_dragging {
                    app.flush_pending_snapshot_redraw();
                }
                (had_cap, act)
            })
            .unwrap_or((false, None));
            if had_capture {
                ReleaseCapture();
            }
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_CAPTURECHANGED => {
            with_app(|app| {
                if app.slots.has_active_capture() || app.state.dragging_any {
                    app.slots.cancel_interaction();
                    app.state.dragging_any = false;
                    app.flush_pending_snapshot_redraw();
                }
            });
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) as i16) as i32;
            with_app(|app| {
                if app.slots.on_wheel(delta) {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.slots.render(dpi, &app.state);
                    present_immediate(hwnd, &app.slots.canvas);
                }
            });
            0
        }
        WM_KEYDOWN if (wparam as u16) == VK_ESCAPE => {
            with_app(|app| {
                ShowWindow(hwnd, SW_HIDE);
                app.slots.release_resources();
                app.state.full_slot_inventory = None;
            });
            0
        }
        WM_CLOSE => {
            with_app(|app| {
                ShowWindow(hwnd, SW_HIDE);
                app.slots.release_resources();
                app.state.full_slot_inventory = None;
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_CTLCOLOREDIT => with_app(|app| app.settings.handle_ctlcolor_edit(wparam as HDC))
            .filter(|&r| r != 0)
            .unwrap_or_else(|| handle_ctlcolor_edit(wparam)),
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if with_app(|app| app.settings.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_PRINTCLIENT => {
            let hdc = wparam as HDC;
            if with_app(|app| app.settings.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            0
        }
        WM_DPICHANGED => {
            with_app(|app| {
                let dpi = DpiScale::for_hwnd(hwnd);
                let (w, h) = app.settings.render(dpi, &app.state);
                SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
                present_immediate(hwnd, &app.settings.canvas);
            });
            0
        }
        WM_MOUSEMOVE => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            let action = with_app(|app| {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                let (act, redraw) = app.settings.on_mouse_move(cx, cy, sx, sy);
                if redraw {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.settings.render(dpi, &app.state);
                    present_immediate(hwnd, &app.settings.canvas);
                }
                act
            })
            .flatten();
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                if app.settings.hover_hit != crate::settings_window::SettingsHit::None {
                    app.settings.hover_hit = crate::settings_window::SettingsHit::None;
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.settings.render(dpi, &app.state);
                    present_immediate(hwnd, &app.settings.canvas);
                }
            });
            0
        }
        WM_LBUTTONDOWN => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            let action = with_app(|app| {
                let (act, redraw) = app.settings.on_mouse_down(cx, cy, sx, sy);
                if app.settings.has_active_capture() {
                    SetCapture(hwnd);
                    if app.settings.dragging || app.settings.slider_dragging {
                        app.state.dragging_any = true;
                    }
                }
                if redraw {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.settings.render(dpi, &app.state);
                    present_immediate(hwnd, &app.settings.canvas);
                }
                act
            })
            .flatten();
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_LBUTTONUP => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (had_capture, action) = with_app(|app| {
                app.note_ui_interaction();
                let had_cap = app.settings.has_active_capture();
                let was_dragging = app.settings.dragging || app.settings.slider_dragging;
                if was_dragging {
                    app.state.dragging_any = false;
                }
                let root = app.app_root.clone();
                let (act, redraw) = app.settings.on_mouse_up(cx, cy, &root);
                if !app.settings.visible {
                    ShowWindow(hwnd, SW_HIDE);
                    app.settings.release_resources();
                } else if redraw {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.settings.render(dpi, &app.state);
                    present_immediate(hwnd, &app.settings.canvas);
                }
                if was_dragging {
                    app.flush_pending_snapshot_redraw();
                }
                (had_cap, act)
            })
            .unwrap_or((false, None));
            if had_capture {
                ReleaseCapture();
            }
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_CAPTURECHANGED => {
            with_app(|app| {
                if app.settings.has_active_capture() || app.state.dragging_any {
                    app.settings.cancel_interaction();
                    app.state.dragging_any = false;
                    app.flush_pending_snapshot_redraw();
                }
            });
            0
        }
        WM_KEYDOWN if (wparam as u16) == VK_ESCAPE => {
            with_app(|app| {
                ShowWindow(hwnd, SW_HIDE);
                app.settings.release_resources();
                app.apply_action(UiAction::PreviewAlpha(None));
            });
            0
        }
        WM_CLOSE => {
            with_app(|app| {
                ShowWindow(hwnd, SW_HIDE);
                app.settings.release_resources();
                app.apply_action(UiAction::PreviewAlpha(None));
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn appearance_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_CTLCOLOREDIT => with_app(|app| app.appearance.handle_ctlcolor_edit(wparam as HDC))
            .filter(|&r| r != 0)
            .unwrap_or_else(|| handle_ctlcolor_edit(wparam)),
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if with_app(|app| app.appearance.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_PRINTCLIENT => {
            let hdc = wparam as HDC;
            if with_app(|app| app.appearance.canvas.present_to(hdc)).is_none() {
                present_userdata_canvas(hwnd, hdc);
            }
            0
        }
        WM_DPICHANGED => {
            with_app(|app| {
                let dpi = DpiScale::for_hwnd(hwnd);
                let (w, h) = app.appearance.render(dpi, &app.state);
                SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
                present_immediate(hwnd, &app.appearance.canvas);
            });
            0
        }
        WM_COMMAND => {
            if ((wparam >> 16) as u32) == EN_CHANGE {
                let act = with_app(|app| app.appearance.sync_edits()).flatten();
                if let Some(a) = act {
                    dispatch_ui_action(a);
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            let action = with_app(|app| {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                let (act, redraw) = app.appearance.on_mouse_move(cx, cy, sx, sy);
                if redraw {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.appearance.render(dpi, &app.state);
                    present_immediate(hwnd, &app.appearance.canvas);
                }
                act
            })
            .flatten();
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                if app.appearance.hover_hit != crate::appearance_window::AppearanceHit::None {
                    app.appearance.hover_hit = crate::appearance_window::AppearanceHit::None;
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.appearance.render(dpi, &app.state);
                    present_immediate(hwnd, &app.appearance.canvas);
                }
            });
            0
        }
        WM_LBUTTONDOWN => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (sx, sy) = get_cursor_screen();
            let action = with_app(|app| {
                let (act, redraw) = app.appearance.on_mouse_down(cx, cy, sx, sy);
                if app.appearance.has_active_capture() {
                    SetCapture(hwnd);
                    if app.appearance.dragging || act.is_some() {
                        app.state.dragging_any = true;
                    }
                }
                if redraw {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.appearance.render(dpi, &app.state);
                    present_immediate(hwnd, &app.appearance.canvas);
                }
                act
            })
            .flatten();
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_LBUTTONUP => {
            let cx = loword_i16(lparam);
            let cy = hiword_i16(lparam);
            let (had_capture, action) = with_app(|app| {
                app.note_ui_interaction();
                let had_cap = app.appearance.has_active_capture() || app.state.dragging_any;
                app.state.dragging_any = false;
                let (act, redraw) = app.appearance.on_mouse_up(cx, cy);
                if !app.appearance.visible {
                    ShowWindow(hwnd, SW_HIDE);
                    app.appearance.release_resources();
                } else if redraw {
                    let dpi = DpiScale::for_hwnd(hwnd);
                    let _ = app.appearance.render(dpi, &app.state);
                    present_immediate(hwnd, &app.appearance.canvas);
                }
                app.flush_pending_snapshot_redraw();
                (had_cap, act)
            })
            .unwrap_or((false, None));
            if had_capture {
                ReleaseCapture();
            }
            if let Some(act) = action {
                dispatch_ui_action(act);
            }
            0
        }
        WM_CAPTURECHANGED => {
            with_app(|app| {
                if app.appearance.has_active_capture() || app.state.dragging_any {
                    app.appearance.cancel_interaction();
                    app.state.dragging_any = false;
                    app.flush_pending_snapshot_redraw();
                }
            });
            0
        }
        WM_KEYDOWN if (wparam as u16) == VK_ESCAPE => {
            with_app(|app| {
                ShowWindow(hwnd, SW_HIDE);
                app.appearance.release_resources();
                app.apply_action(UiAction::PreviewAppearance(None));
            });
            0
        }
        WM_CLOSE => {
            with_app(|app| {
                ShowWindow(hwnd, SW_HIDE);
                app.appearance.release_resources();
                app.apply_action(UiAction::PreviewAppearance(None));
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Job-Object-safe self-restart: try `CREATE_BREAKAWAY_FROM_JOB`, then directly fall back
/// to `ShellExecuteW` (which launches via Explorer outside any restrictive Job Object).
fn spawn_restarting_self() {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let cmd_str = format!("\"{}\" --restarting", exe.to_string_lossy());
    let mut cmd_w: Vec<u16> = to_wide(&cmd_str);
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let ok1 = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmd_w.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_BREAKAWAY_FROM_JOB,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok1 != 0 {
        unsafe {
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
        }
        return;
    }

    let verb = to_wide("open");
    let file = to_wide(&exe.to_string_lossy());
    let params = to_wide("--restarting");
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_SHOW as i32,
        ) as isize
    };
    if rc > 32 {
        return;
    }

    let mut cmd_w2: Vec<u16> = to_wide(&cmd_str);
    let ok2 = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmd_w2.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok2 != 0 {
        unsafe {
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
        }
    }
}

struct SingleInstanceGuard {
    mutex: HANDLE,
    wake_event: HANDLE,
    stop_flag: Arc<AtomicBool>,
    wake_thread: Option<JoinHandle<()>>,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if !self.wake_event.is_null() {
            unsafe {
                SetEvent(self.wake_event);
            }
        }
        // Deterministically join wakeup listener BEFORE closing wake_event handle!
        if let Some(th) = self.wake_thread.take() {
            let _ = th.join();
        }
        if !self.wake_event.is_null() {
            unsafe {
                CloseHandle(self.wake_event);
            }
        }
        if !self.mutex.is_null() {
            unsafe {
                CloseHandle(self.mutex);
            }
        }
    }
}

/// Cross-version single-instance mutex matching Python `main.py:87` (`bInitialOwner = 0`,
/// checking `GetLastError() == ERROR_ALREADY_EXISTS` so an active Python instance can NEVER
/// be bypassed by `WaitForSingleObject` on a signaled non-owned mutex!).
fn acquire_single_instance(mutex_name: &str, wake_name: &str, restarting: bool) -> Option<SingleInstanceGuard> {
    let m_w = to_wide(mutex_name);
    let w_w = to_wide(wake_name);
    let deadline = Instant::now() + Duration::from_secs(if restarting { 12 } else { 0 });

    loop {
        let h = unsafe { CreateMutexW(std::ptr::null(), 0, m_w.as_ptr()) };
        if h.is_null() {
            return None;
        }
        let err = unsafe { GetLastError() };
        if err != ERROR_ALREADY_EXISTS {
            let ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, w_w.as_ptr()) };
            return Some(SingleInstanceGuard {
                mutex: h,
                wake_event: ev,
                stop_flag: Arc::new(AtomicBool::new(false)),
                wake_thread: None,
            });
        }
        unsafe {
            CloseHandle(h);
        }
        if restarting && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        // Signal existing instance (Python or Rust) to wake up!
        let existing_ev = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, w_w.as_ptr()) };
        if !existing_ev.is_null() {
            unsafe {
                SetEvent(existing_ev);
                CloseHandle(existing_ev);
            }
        }
        return None;
    }
}

fn try_run_cli_compat(args: &[String], app_root: &Path) -> Option<i32> {
    let is_cli = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--json" | "--cli" | "--version" | "--check-update" | "--clean-subagents" | "-h" | "--help"
        )
    });
    if !is_cli {
        return None;
    }
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    // Delegate to sibling `antigravity-monitor-cli.exe` for 100% full CLI parameter & output parity
    if let Ok(cur) = env::current_exe() {
        let sibling = cur.with_file_name("antigravity-monitor-cli.exe");
        if sibling.is_file() {
            if let Ok(status) = Command::new(&sibling).args(args).status() {
                return Some(status.code().unwrap_or(1));
            }
        }
    }
    let json_mode = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| a == "--version") {
        let info = read_local_version_info(app_root);
        let out = if json_mode {
            serde_json::to_string_pretty(&info).unwrap_or_else(|_| "{}".to_string())
        } else {
            format!("Antigravity Monitor v{} ({}@{})", info.version, info.repo, info.branch)
        };
        let _ = writeln!(std::io::stdout(), "{out}");
        return Some(0);
    }
    let cfg = ConfigStore::new(app_root.join("config.json")).load();
    let mut engine = AntigravityMonitorEngine::new(app_root.to_path_buf(), cfg, true);
    let snap = engine.poll(None, true, "", "", "30m");
    let out = if json_mode {
        format_json_snapshot(&snap)
    } else {
        format_text_summary(&snap)
    };
    let _ = writeln!(std::io::stdout(), "{out}");
    Some(compute_cli_exit_code(&snap))
}

fn spawn_engine_worker(
    app_root: PathBuf,
    cfg: MonitorConfig,
    read_only: bool,
    capsule_hwnd_raw: usize,
    cmd_rx: Receiver<EngineCmd>,
    evt_tx: Sender<EngineEvt>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut engine = AntigravityMonitorEngine::new(app_root.clone(), cfg, read_only);
        // Long-lived GUI worker always retains incremental transcript offsets in RAM even under --readonly
        engine.set_retain_transcript_cache(true);
        let updater = UpdateManager::new(app_root);
        let post = |msg: u32| unsafe {
            PostMessageW(capsule_hwnd_raw as HWND, msg, 0, 0);
        };
        let mut deferred: std::collections::VecDeque<EngineCmd> = std::collections::VecDeque::new();
        loop {
            let cmd = match deferred.pop_front() {
                Some(c) => c,
                None => match cmd_rx.recv() {
                    Ok(c) => c,
                    Err(_) => break,
                },
            };
            match cmd {
                EngineCmd::PollNow {
                    mut force_account,
                    mut view_account,
                    mut history_range,
                } => {
                    // Single-flight poll coalescing: drain stale queued PollNow bursts & fast-exit on Shutdown
                    let mut shutting_down = false;
                    while let Ok(next_cmd) = cmd_rx.try_recv() {
                        match next_cmd {
                            EngineCmd::PollNow {
                                force_account: fa,
                                view_account: va,
                                history_range: hr,
                            } => {
                                force_account |= fa;
                                view_account = va;
                                history_range = hr;
                            }
                            EngineCmd::Shutdown => {
                                shutting_down = true;
                                break;
                            }
                            other => deferred.push_back(other),
                        }
                    }
                    if shutting_down {
                        break;
                    }
                    let snap = engine.poll(None, force_account, "", &view_account, &history_range);
                    let _ = evt_tx.send(EngineEvt::Snapshot(snap));
                    post(WM_APP_SNAPSHOT);
                }
                EngineCmd::UpdateConfig(c) => engine.update_config(c),
                EngineCmd::SetQuotaFamily(f) => engine.set_quota_family(&f),
                EngineCmd::LoadDetail {
                    conv_id,
                    view_account,
                } => {
                    if let Some(rep) = engine.build_conversation_detail(&conv_id, None, &view_account) {
                        let _ = evt_tx.send(EngineEvt::Detail(rep));
                        post(WM_APP_DETAIL_READY);
                    }
                }
                EngineCmd::LoadFullSlots => {
                    let full = engine.read_slot_inventory(None, true, true);
                    let _ = evt_tx.send(EngineEvt::SlotsLoaded(full));
                    post(WM_APP_SLOTS_READY);
                }
                EngineCmd::RunCleanup {
                    protect_min,
                    mode,
                    archive_dir,
                    dry_run,
                } => {
                    let res = engine.clean_old_subagents(
                        protect_min,
                        &mode,
                        &archive_dir,
                        "manual",
                        dry_run,
                    );
                    let _ = evt_tx.send(EngineEvt::CleanupDone(res));
                    post(WM_APP_CLEANUP_DONE);
                }
                EngineCmd::CheckUpdate { is_manual } => {
                    let res = updater.check_for_update(is_manual);
                    let _ = evt_tx.send(EngineEvt::UpdateResult(res));
                    post(WM_APP_UPDATE_RESULT);
                }
                EngineCmd::ClearExpandedCaches => {
                    engine.clear_expanded_caches();
                }
                EngineCmd::Shutdown => break,
            }
        }
    })
}

fn main() -> ExitCode {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = env::args().skip(1).collect();
    let app_root = resolve_app_root();

    // Check `--self-test-capture <dir>` first (strictly isolated hidden-desktop mode)
    let mut self_test_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--self-test-capture" && i + 1 < args.len() {
            self_test_dir = Some(PathBuf::from(&args[i + 1]));
            break;
        }
        i += 1;
    }

    if self_test_dir.is_none() {
        if let Some(code) = try_run_cli_compat(&args, &app_root) {
            return ExitCode::from((code.clamp(0, 255)) as u8);
        }
    }

    let restarting = args.iter().any(|a| a == "--restarting");
    let no_tray = self_test_dir.is_some() || args.iter().any(|a| a == "--no-tray");
    let read_only = self_test_dir.is_some() || args.iter().any(|a| a == "--readonly");
    let start_minimized_arg = args.iter().any(|a| a == "--minimized");

    let pid = unsafe { GetCurrentProcessId() };
    let (mutex_name, wake_name) = if self_test_dir.is_some() {
        (
            format!("Local\\AntigravityMonitorSelfTestMutex_{pid}"),
            format!("Local\\AntigravityMonitorSelfTestWake_{pid}"),
        )
    } else {
        (
            SINGLE_INSTANCE_MUTEX_NAME.to_string(),
            SINGLE_INSTANCE_WAKE_EVENT_NAME.to_string(),
        )
    };

    let Some(mut guard) = acquire_single_instance(&mutex_name, &wake_name, restarting) else {
        return ExitCode::SUCCESS;
    };

    let config_store = if let Some(ref out_dir) = self_test_dir {
        let _ = std::fs::create_dir_all(out_dir);
        let tmp_cfg = out_dir.join("test_config.json");
        let src_cfg = app_root.join("config.json");
        if src_cfg.is_file() {
            let _ = std::fs::copy(&src_cfg, &tmp_cfg);
        }
        ConfigStore::new(tmp_cfg)
    } else {
        ConfigStore::new(app_root.join("config.json"))
    };
    let cfg = config_store.load();

    // Register all 6 lightweight zero-child window classes
    register_class(CLS_CAPSULE, capsule_wnd_proc);
    register_class(CLS_PANEL, panel_wnd_proc);
    register_class(CLS_DETAIL, detail_wnd_proc);
    register_class(CLS_SLOTS, slots_wnd_proc);
    register_class(CLS_SETTINGS, settings_wnd_proc);
    register_class(CLS_APPEARANCE, appearance_wnd_proc);

    let top_flag = if cfg.topmost { WS_EX_TOPMOST } else { 0 };
    let capsule_hwnd = create_popup(
        CLS_CAPSULE,
        "Antigravity 监控器",
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | top_flag,
        WS_CLIPCHILDREN,
    );
    let panel_hwnd = create_popup(
        CLS_PANEL,
        "Antigravity 诊断面板",
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | top_flag,
        0,
    );
    // Modals: strictly opaque (NEVER WS_EX_LAYERED), allow keyboard/EDIT focus (no WS_EX_NOACTIVATE)
    let detail_hwnd = create_popup(CLS_DETAIL, "对话长线详情", WS_EX_TOOLWINDOW | top_flag, 0);
    let slots_hwnd = create_popup(CLS_SLOTS, "本地会话分布与清理", WS_EX_TOOLWINDOW | top_flag, WS_CLIPCHILDREN);
    let settings_hwnd = create_popup(CLS_SETTINGS, "监控器参数设置", WS_EX_TOOLWINDOW | top_flag, WS_CLIPCHILDREN);
    let appearance_hwnd = create_popup(CLS_APPEARANCE, "外观与壁纸工作室", WS_EX_TOOLWINDOW | top_flag, WS_CLIPCHILDREN);

    // Self-test isolated capture + real live-loop verification mode (hidden desktop only!)
    if let Some(out_dir) = self_test_dir {
        let mut engine = AntigravityMonitorEngine::new(app_root.clone(), cfg.clone(), true);
        let mut state = SharedUiState::new(app_root.clone(), cfg.clone(), true);
        sync_edit_style_for_theme(&state.theme);
        let mut capsule_view = CapsuleBarView::default();
        let mut panel_view = ExpandedPanelView::default();
        let mut detail_view = DetailWindowView { hwnd: detail_hwnd, ..Default::default() };
        let mut slots_view = SlotsWindowView { hwnd: slots_hwnd, ..Default::default() };
        let mut settings_view = SettingsWindowView { hwnd: settings_hwnd, ..Default::default() };
        let mut appearance_view = AppearanceWindowView::default();
        appearance_view.hwnd = appearance_hwnd;
        let mut tooltip = TooltipWindow::default();
        let code = test_hooks::run_self_test_suite(
            &out_dir,
            &mut engine,
            &mut state,
            capsule_hwnd,
            panel_hwnd,
            detail_hwnd,
            slots_hwnd,
            settings_hwnd,
            appearance_hwnd,
            &mut capsule_view,
            &mut panel_view,
            &mut detail_view,
            &mut slots_view,
            &mut settings_view,
            &mut appearance_view,
            &mut tooltip,
            &present_immediate,
            &sync_edit_style_for_theme,
        );
        drop(engine);
        tooltip.destroy();

        // Phase B: Real live-loop smoke test inside the SAME hidden desktop!
        // Boots real AppRuntime + background worker + 350ms timer + 700ms watchdog + real WM_APP_SNAPSHOT
        // + waits for first cold snapshot BEFORE sampling 3.0s steady-state live CPU (covering real
        // 350ms timer ticks, 700ms topmost watchdog, and at least one real incremental 2.5s PollNow!).
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let worker_handle = spawn_engine_worker(
            app_root.clone(),
            cfg.clone(),
            true,
            capsule_hwnd as usize,
            cmd_rx,
            evt_tx,
        );
        let tray = TrayController::new(capsule_hwnd, &app_root, false);
        let mut live_state = SharedUiState::new(app_root.clone(), cfg.clone(), true);
        sync_edit_style_for_theme(&live_state.theme);
        live_state.visible = true;
        let mut live_app_view = AppearanceWindowView::default();
        live_app_view.hwnd = appearance_hwnd;
        let runtime = AppRuntime {
            app_root: app_root.clone(),
            config_store,
            state: live_state,
            capsule_hwnd,
            panel_hwnd,
            detail_hwnd,
            slots_hwnd,
            settings_hwnd,
            appearance_hwnd,
            capsule: CapsuleBarView::default(),
            panel: ExpandedPanelView::default(),
            detail: DetailWindowView { hwnd: detail_hwnd, ..Default::default() },
            slots: SlotsWindowView { hwnd: slots_hwnd, ..Default::default() },
            settings: SettingsWindowView { hwnd: settings_hwnd, ..Default::default() },
            appearance: live_app_view,
            tooltip: TooltipWindow::default(),
            tray,
            watchdog: TopmostWatchdog::default(),
            cmd_tx,
            evt_rx,
            worker_handle: Some(worker_handle),
            hover_start: None,
            hover_shown: false,
            hover_source: 0,
            hover_cursor: (0, 0),
            last_watchdog: Instant::now(),
            last_poll_sent: None,
            next_update_check_at: Instant::now() + Duration::from_secs(3600),
            mouse_tracking_capsule: false,
            mouse_tracking_panel: false,
            restart_requested: false,
            last_clock_sec: 0,
        };
        APP.with(|cell| {
            *cell.borrow_mut() = Some(runtime);
        });
        with_app(|app| {
            app.show_main();
            app.request_poll(true);
        });

        let cap_raw = capsule_hwnd as usize;
        let pan_raw = panel_hwnd as usize;
        let first_snap_ready = Arc::new(AtomicBool::new(false));
        let first_snap_ready_ui = first_snap_ready.clone();
        let (smoke_tx, smoke_rx) = mpsc::channel::<(f64, f64, bool, bool, bool)>();
        let driver = thread::spawn(move || {
            // Wait up to 20s for the initial cold snapshot to finish before measuring steady-state CPU
            let wait_start = Instant::now();
            while !first_snap_ready.load(Ordering::Acquire)
                && wait_start.elapsed() < Duration::from_secs(20)
            {
                thread::sleep(Duration::from_millis(80));
            }
            let got_first = first_snap_ready.load(Ordering::Acquire);
            unsafe {
                PostMessageW(cap_raw as HWND, WM_APP_WAKEUP, 0, 0);
            }
            thread::sleep(Duration::from_millis(400));
            // Real WM_LBUTTONDOWN -> WM_LBUTTONUP click roundtrip on the capsule bar (guards against
            // ReleaseCapture/WM_CAPTURECHANGED ordering regressions that swallow clicks).
            let click_lp = ((12isize) << 16) | 40isize;
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(cap_raw as HWND, WM_LBUTTONDOWN, 1, click_lp);
                windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(cap_raw as HWND, WM_LBUTTONUP, 0, click_lp);
            }
            thread::sleep(Duration::from_millis(120));
            let opened = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(pan_raw as HWND) != 0 };
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(cap_raw as HWND, WM_LBUTTONDOWN, 1, click_lp);
                windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(cap_raw as HWND, WM_LBUTTONUP, 0, click_lp);
            }
            thread::sleep(Duration::from_millis(120));
            let closed = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(pan_raw as HWND) == 0 };
            let click_expand_ok = opened && closed;
            let n_cpus = std::thread::available_parallelism()
                .map(|n| n.get() as f64)
                .unwrap_or(1.0)
                .max(1.0);
            let cpu_t0 = Instant::now();
            let c0 = test_hooks::process_cpu_100ns();
            // 3.2s window spans ~9 timer ticks, ~4 watchdog ticks, and >=1 live incremental PollNow
            thread::sleep(Duration::from_millis(3200));
            let c1 = test_hooks::process_cpu_100ns();
            let wall_100ns = (cpu_t0.elapsed().as_nanos() / 100) as f64;
            let single_core_pct = if wall_100ns > 0.0 {
                (((c1.saturating_sub(c0)) as f64) / wall_100ns * 100.0 * 100.0).round() / 100.0
            } else {
                0.0
            };
            let total_cpu_pct = ((single_core_pct / n_cpus) * 100.0).round() / 100.0;
            let _ = smoke_tx.send((total_cpu_pct, single_core_pct, got_first, true, click_expand_ok));
            unsafe {
                PostMessageW(cap_raw as HWND, WM_CLOSE, 0, 0);
            }
        });

        unsafe {
            SetTimer(capsule_hwnd, TIMER_TICK_ID, TIMER_TICK_MS, None);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                let is_snap = msg.message == WM_APP_SNAPSHOT;
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
                if is_snap {
                    first_snap_ready_ui.store(true, Ordering::Release);
                }
            }
        }
        let _ = driver.join();

        let live_snap_ok = APP.with(|cell| {
            let mut b = cell.borrow_mut();
            let ok = b.as_ref().is_some_and(|a| a.state.snapshot.is_some());
            *b = None;
            ok
        });
        let (live_total_cpu_pct, live_single_core_pct, got_first_snap, loop_completed, click_expand_ok) =
            smoke_rx.recv().unwrap_or((99.0, 99.0, false, false, false));
        // Patch live_loop_smoke into metrics.json
        let mp = out_dir.join("metrics.json");
        let live_ok = loop_completed && got_first_snap && live_snap_ok && click_expand_ok && live_total_cpu_pct < 0.5;
        if let Ok(raw) = std::fs::read_to_string(&mp) {
            if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert(
                        "live_loop_smoke".to_string(),
                        json!({
                            "loop_completed_zero_panic": loop_completed,
                            "live_snapshot_received": live_snap_ok && got_first_snap,
                            "click_expand_roundtrip_ok": click_expand_ok,
                            "live_idle_cpu_total_pct_3s": live_total_cpu_pct,
                            "live_idle_cpu_single_core_pct_3s": live_single_core_pct,
                            "ok": live_ok,
                        }),
                    );
                    let prev_ok = obj.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                    obj.insert("ok".to_string(), json!(prev_ok && live_ok));
                }
                let _ = std::fs::write(&mp, serde_json::to_string_pretty(&v).unwrap_or_default());
            }
        }
        cleanup_edit_style_brush();
        drop(guard);
        let final_code = if code == 0 && live_ok { 0 } else { 1 };
        return ExitCode::from(final_code);
    }

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (evt_tx, evt_rx) = mpsc::channel();
    let worker_handle = spawn_engine_worker(
        app_root.clone(),
        cfg.clone(),
        read_only,
        capsule_hwnd as usize,
        cmd_rx,
        evt_tx,
    );

    // Wakeup listener thread for second-instance activation (joined cleanly in SingleInstanceGuard::drop)
    if !guard.wake_event.is_null() {
        let ev_raw = guard.wake_event as usize;
        let stop = guard.stop_flag.clone();
        let cap_raw = capsule_hwnd as usize;
        guard.wake_thread = Some(thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let rc = unsafe { WaitForSingleObject(ev_raw as HANDLE, 1000) };
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if rc == WAIT_OBJECT_0 {
                    unsafe {
                        PostMessageW(cap_raw as HWND, WM_APP_WAKEUP, 0, 0);
                    }
                }
            }
        }));
    }

    let taskbar_msg = unsafe {
        let w = to_wide("TaskbarCreated");
        RegisterWindowMessageW(w.as_ptr())
    };
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::Relaxed);
    let tray = TrayController::new(capsule_hwnd, &app_root, !no_tray);

    let start_min = start_minimized_arg || cfg.start_minimized;
    let mut state = SharedUiState::new(app_root.clone(), cfg.clone(), read_only);
    sync_edit_style_for_theme(&state.theme);
    state.visible = !start_min;

    let mut appearance = AppearanceWindowView::default();
    appearance.hwnd = appearance_hwnd;
    let runtime = AppRuntime {
        app_root,
        config_store,
        state,
        capsule_hwnd,
        panel_hwnd,
        detail_hwnd,
        slots_hwnd,
        settings_hwnd,
        appearance_hwnd,
        capsule: CapsuleBarView::default(),
        panel: ExpandedPanelView::default(),
        detail: DetailWindowView { hwnd: detail_hwnd, ..Default::default() },
        slots: SlotsWindowView { hwnd: slots_hwnd, ..Default::default() },
        settings: SettingsWindowView { hwnd: settings_hwnd, ..Default::default() },
        appearance,
        tooltip: TooltipWindow::default(),
        tray,
        watchdog: TopmostWatchdog::default(),
        cmd_tx,
        evt_rx,
        worker_handle: Some(worker_handle),
        hover_start: None,
        hover_shown: false,
        hover_source: 0,
        hover_cursor: (0, 0),
        last_watchdog: Instant::now(),
        last_poll_sent: None,
        next_update_check_at: Instant::now() + Duration::from_secs(8),
        mouse_tracking_capsule: false,
        mouse_tracking_panel: false,
        restart_requested: false,
        last_clock_sec: 0,
    };

    let _ = now_epoch_f64();
    let should_show = runtime.state.visible;
    APP.with(|cell| {
        *cell.borrow_mut() = Some(runtime);
    });
    with_app(|app| {
        if should_show {
            app.show_main();
        }
        app.request_poll(true);
    });

    unsafe {
        SetTimer(capsule_hwnd, TIMER_TICK_ID, TIMER_TICK_MS, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let need_restart = APP.with(|cell| {
        let mut b = cell.borrow_mut();
        let r = b.as_ref().is_some_and(|a| a.restart_requested);
        *b = None;
        r
    });

    drop(guard);
    if need_restart {
        spawn_restarting_self();
    }
    ExitCode::SUCCESS
}
