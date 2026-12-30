//! Win32 topmost Z-order watchdog (22-class system/IME/fullscreen yield), DWM rounding,
//! virtual screen bounds, and exact WS_EX_LAYERED alpha synchronization.
//! 1:1 port of `ui/win32_topmost.py`.

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, RedrawWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows_sys::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetSystemMetrics, GetWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GW_HWNDPREV,
    HWND_NOTOPMOST, HWND_TOPMOST, LWA_ALPHA, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, WS_EX_LAYERED, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWCP_ROUND: i32 = 2;

const SWP_TOPMOST_FLAGS: u32 = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
const SWP_STYLE_REFRESH_FLAGS: u32 =
    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;

pub const TOPMOST_YIELD_CLASSES: &[&str] = &[
    "shell_traywnd",
    "shell_secondarytraywnd",
    "notifyiconoverflowwindow",
    "toplevelwindowforoverflowxamlisland",
    "windows.ui.core.corewindow",
    "xamlexplorerhostislandwindow",
    "xaml_windowedpopupclass",
    "taskmanagerwindow",
    "multitaskingviewframe",
    "tasklistthumbnailwnd",
    "shell_inputswitchtoplevelwindow",
    "foregroundstaging",
    "livepreview",
    "winuidesktopwin32windowclass",
    "popuphost",
    "msctfime ui",
    "ime",
    "cicmarshalwndclass",
    "tooltips_class32",
    "#32768",
    "progman",
    "workerw",
];

pub fn apply_win11_rounded_corners(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    let pref: i32 = DWMWCP_ROUND;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

pub fn get_virtual_screen_bounds() -> (i32, i32, i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vw > 0 && vh > 0 {
            return (vx, vy, vx + vw, vy + vh);
        }
    }
    (0, 0, 1920, 1080)
}

/// Return the work-area rectangle `(left, top, right, bottom)` (excluding taskbar) of the
/// monitor nearest to `(x, y)`, falling back to virtual screen bounds if unavailable.
pub fn get_monitor_work_area_for_point(x: i32, y: i32) -> (i32, i32, i32, i32) {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_null() {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let r = mi.rcWork;
                if r.right > r.left && r.bottom > r.top {
                    return (r.left, r.top, r.right, r.bottom);
                }
            }
        }
    }
    get_virtual_screen_bounds()
}

/// Return the effective DPI of the monitor nearest to `(x, y)` (falls back to 96).
pub fn get_dpi_for_point(x: i32, y: i32) -> u32 {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_null() {
            let mut dx: u32 = 96;
            let mut dy: u32 = 96;
            if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) == 0 && dx >= 72 {
                return dx;
            }
        }
    }
    96
}

/// Toggle undocumented Win10 1903+/Win11 `uxtheme.dll` preferred dark mode (#135/#136) so
/// native file/folder dialogs & scrollbars automatically adopt dark styling in dark themes.
pub fn apply_preferred_app_dark_mode(dark: bool) {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    // PreferredAppMode: 0=Default, 1=AllowDark, 2=ForceDark, 3=ForceLight
    let mode: i32 = if dark { 2 } else { 3 };
    let dll_w: Vec<u16> = "uxtheme.dll\0".encode_utf16().collect();
    unsafe {
        let hmod = LoadLibraryW(dll_w.as_ptr());
        if hmod.is_null() {
            return;
        }
        // Ordinal 135: SetPreferredAppMode(int) -> int
        if let Some(p135) = GetProcAddress(hmod, 135usize as *const u8) {
            let f: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(p135);
            let _ = f(mode);
        }
        // Ordinal 136: FlushMenuThemes()
        if let Some(p136) = GetProcAddress(hmod, 136usize as *const u8) {
            let f: unsafe extern "system" fn() = std::mem::transmute(p136);
            f();
        }
    }
}

/// Apply DWM dark/light immersive titlebar attribute to an HWND (Win10 2004+ / Win11).
pub fn apply_hwnd_dark_mode(hwnd: HWND, dark: bool) {
    if hwnd.is_null() {
        return;
    }
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    let val: i32 = if dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &val as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

pub fn is_fullscreen_or_presentation() -> bool {
    let mut state: i32 = 0;
    let hr = unsafe { SHQueryUserNotificationState(&mut state) };
    hr == 0 && (state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE)
}

pub fn is_window_cloaked(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr == 0 && cloaked != 0
}

pub fn is_window_topmost(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        if IsWindow(hwnd) == 0 {
            return false;
        }
        ((GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST) != 0
    }
}

pub fn is_window_disabled(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    unsafe { IsWindow(hwnd) != 0 && IsWindowEnabled(hwnd) == 0 }
}

pub fn is_own_foreground_popup_or_dialog(own_pid: u32) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(fg, &mut pid);
        if pid != own_pid {
            return false;
        }
        let mut buf = [0u16; 128];
        let n = GetClassNameW(fg, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 {
            return false;
        }
        let cls = String::from_utf16_lossy(&buf[..n as usize])
            .trim()
            .to_ascii_lowercase();
        cls == "#32768" || cls == "#32770" || cls == "agymonitorthemedmenuv8"
    }
}

/// Apply window opacity with strict `0.995` WS_EX_LAYERED strip/restore rule (v7.4.1 parity).
/// For opaque modals/tooltips, NEVER call this with `< 1.0`.
pub fn apply_window_alpha(hwnd: HWND, alpha: f64) {
    if hwnd.is_null() {
        return;
    }
    let clamped = alpha.clamp(0.72, 1.0);
    unsafe {
        if IsWindow(hwnd) == 0 {
            return;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if clamped >= 0.995 {
            if (ex & WS_EX_LAYERED) != 0 {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_LAYERED) as isize);
                SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 0, 0, SWP_STYLE_REFRESH_FLAGS);
                if IsWindowVisible(hwnd) != 0 {
                    // Do NOT pass RDW_UPDATENOW here: synchronous WM_PAINT inside WndProc callers
                    // can re-enter UI state; callers immediately BitBlt via present_immediate.
                    RedrawWindow(
                        hwnd,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                    );
                }
            }
        } else {
            if (ex & WS_EX_LAYERED) == 0 {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED) as isize);
            }
            let a_byte = (clamped * 255.0).round().clamp(25.0, 255.0) as u8;
            SetLayeredWindowAttributes(hwnd, 0, a_byte, LWA_ALPHA);
        }
    }
}

pub fn set_window_topmost_state(hwnd: HWND, topmost: bool, pulse_reset: bool) -> bool {
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        if IsWindow(hwnd) == 0 {
            return false;
        }
        if topmost {
            if pulse_reset {
                SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_TOPMOST_FLAGS);
            }
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_TOPMOST_FLAGS) != 0
        } else {
            SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_TOPMOST_FLAGS) != 0
        }
    }
}

/// Read-only topmost Z-order health check (yields cleanly to system/IME/topmost/transparent layers).
pub fn check_topmost_health(hwnd: HWND, own_pid: u32) -> (bool, &'static str, HWND) {
    if hwnd.is_null() {
        return (false, "null", std::ptr::null_mut());
    }
    unsafe {
        if IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return (false, "not_visible", std::ptr::null_mut());
        }
        let mut trect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetWindowRect(hwnd, &mut trect) == 0
            || (trect.right - trect.left) <= 0
            || (trect.bottom - trect.top) <= 0
        {
            return (false, "empty_rect", std::ptr::null_mut());
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & WS_EX_TOPMOST) == 0 {
            return (true, "exstyle_lost", std::ptr::null_mut());
        }

        let mut cls_buf = [0u16; 256];
        let mut prect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut cur = GetWindow(hwnd, GW_HWNDPREV);
        let mut total_steps = 0usize;
        let mut vis_steps = 0usize;

        while !cur.is_null() && total_steps < 512 && vis_steps < 32 {
            total_steps += 1;
            let nxt = GetWindow(cur, GW_HWNDPREV);
            if IsWindowVisible(cur) == 0 || IsIconic(cur) != 0 {
                cur = nxt;
                continue;
            }
            let mut ppid: u32 = 0;
            GetWindowThreadProcessId(cur, &mut ppid);
            if ppid == own_pid {
                cur = nxt;
                continue;
            }
            vis_steps += 1;
            let pex = GetWindowLongPtrW(cur, GWL_EXSTYLE) as u32;
            if (pex & WS_EX_TRANSPARENT) != 0 || (pex & WS_EX_TOPMOST) != 0 {
                cur = nxt;
                continue;
            }
            let clen = GetClassNameW(cur, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
            if clen > 0 {
                let cls_low = String::from_utf16_lossy(&cls_buf[..clen as usize])
                    .trim()
                    .to_ascii_lowercase();
                if TOPMOST_YIELD_CLASSES.contains(&cls_low.as_str()) {
                    cur = nxt;
                    continue;
                }
            }
            if GetWindowRect(cur, &mut prect) == 0 {
                cur = nxt;
                continue;
            }
            let pw = prect.right - prect.left;
            let ph = prect.bottom - prect.top;
            if pw < 40 || ph < 20 || prect.right <= -10000 || prect.bottom <= -10000 {
                cur = nxt;
                continue;
            }
            if is_window_cloaked(cur) {
                cur = nxt;
                continue;
            }
            return (true, "behind_non_topmost", cur);
        }
    }
    (false, "ok", std::ptr::null_mut())
}

#[derive(Default)]
pub struct TopmostWatchdog {
    pub paused: bool,
    last_blocker: usize,
    consecutive_same_blocker: u32,
}

impl TopmostWatchdog {
    pub fn tick(&mut self, hwnds: &[HWND], enabled: bool) {
        if !enabled || self.paused || is_fullscreen_or_presentation() {
            return;
        }
        let own_pid = std::process::id();
        if is_own_foreground_popup_or_dialog(own_pid) {
            return;
        }
        for &h in hwnds {
            if h.is_null() || is_window_disabled(h) {
                return;
            }
        }
        let Some(&primary) = hwnds.first() else {
            return;
        };
        let (needs, reason, blocker) = check_topmost_health(primary, own_pid);
        if !needs {
            self.last_blocker = 0;
            self.consecutive_same_blocker = 0;
            return;
        }
        let b_addr = blocker as usize;
        if b_addr != 0 && b_addr == self.last_blocker {
            self.consecutive_same_blocker += 1;
            if self.consecutive_same_blocker >= 4 {
                // Circuit breaker: yield cleanly instead of fighting a persistent window
                return;
            }
        } else {
            self.last_blocker = b_addr;
            self.consecutive_same_blocker = 1;
        }
        let pulse = reason == "behind_non_topmost";
        for &h in hwnds {
            if !h.is_null() {
                set_window_topmost_state(h, true, pulse);
            }
        }
    }
}
