//! Single-instance opaque, no-activate, zero-WS_EX_LAYERED anti-flash tooltip window.
//! Always positions off-screen / before `ShowWindow(SW_SHOWNOACTIVATE)` to eliminate `(0, 0)` flashes.

use crate::canvas::{to_wide, DibCanvas, DpiScale, FontCache};
use crate::themes::{Rgb, ThemePalette};
use crate::topmost::{apply_win11_rounded_corners, get_virtual_screen_bounds};
use std::cell::RefCell;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowPos, ShowWindow,
    CS_HREDRAW, CS_VREDRAW, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
    SW_HIDE, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_PAINT, WNDCLASSW, WS_POPUP,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, MA_NOACTIVATE,
};

const TOOLTIP_CLASS: &str = "AgyMonitorTooltipWndV8";

struct TooltipRenderState {
    lines: Vec<(String, Rgb, bool)>,
    bg: Rgb,
    border: Rgb,
    canvas: DibCanvas,
    fonts: FontCache,
    dpi: DpiScale,
}

thread_local! {
    static TOOLTIP_STATE: RefCell<Option<TooltipRenderState>> = const { RefCell::new(None) };
}

unsafe extern "system" fn tooltip_wnd_proc(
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
            TOOLTIP_STATE.with(|cell| {
                if let Some(st) = cell.borrow().as_ref() {
                    st.canvas.present_to(hdc);
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub struct TooltipWindow {
    hwnd: HWND,
    visible: bool,
    topmost: bool,
}

impl Default for TooltipWindow {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            visible: false,
            topmost: true,
        }
    }
}

impl TooltipWindow {
    fn ensure_created(&mut self) -> bool {
        if !self.hwnd.is_null() {
            return true;
        }
        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let cls_w = to_wide(TOOLTIP_CLASS);
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(tooltip_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: cls_w.as_ptr(),
            };
            RegisterClassW(&wc);
            // Strictly opaque: NO WS_EX_LAYERED!
            let ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | if self.topmost { WS_EX_TOPMOST } else { 0 };
            let hwnd = CreateWindowExW(
                ex,
                cls_w.as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                -32000,
                -32000,
                16,
                16,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return false;
            }
            apply_win11_rounded_corners(hwnd);
            self.hwnd = hwnd;
            true
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn set_topmost(&mut self, topmost: bool) {
        self.topmost = topmost;
        if !self.hwnd.is_null() {
            unsafe {
                let z = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
                SetWindowPos(
                    self.hwnd,
                    z,
                    0,
                    0,
                    0,
                    0,
                    windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                        | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                        | SWP_NOACTIVATE
                        | SWP_NOOWNERZORDER,
                );
            }
        }
    }

    pub fn show(
        &mut self,
        cursor_x: i32,
        cursor_y: i32,
        lines: Vec<(String, Rgb, bool)>,
        theme: &ThemePalette,
    ) {
        if lines.is_empty() || !self.ensure_created() {
            self.hide();
            return;
        }
        let dpi = DpiScale::for_hwnd(self.hwnd);
        let pad_x = dpi.px(10);
        let pad_y = dpi.px(8);
        let max_text_w = dpi.px(440);
        let line_gap = dpi.px(3);

        let (win_w, win_h) = TOOLTIP_STATE.with(|cell| {
            let mut opt = cell.borrow_mut();
            let st = opt.get_or_insert_with(|| TooltipRenderState {
                lines: Vec::new(),
                bg: theme.card_bg,
                border: theme.border,
                canvas: DibCanvas::default(),
                fonts: FontCache::default(),
                dpi,
            });
            st.dpi = dpi;
            st.bg = theme.card_bg;
            st.border = theme.border;
            st.lines = lines;
            st.canvas.ensure_size(max_text_w + pad_x * 2, dpi.px(64));

            let mut max_w = dpi.px(140);
            let mut total_h = pad_y * 2;
            let mut row_heights = Vec::with_capacity(st.lines.len());
            for (txt, _, bold) in &st.lines {
                let font = st.fonts.get(dpi, false, if *bold { 92 } else { 88 }, *bold);
                let (tw, _th) = st.canvas.measure_text(txt, font);
                let clamped_w = tw.min(max_text_w);
                if clamped_w > max_w {
                    max_w = clamped_w;
                }
                let mh = st
                    .canvas
                    .measure_wrapped_height(txt, font, max_text_w)
                    .max(dpi.px(16));
                row_heights.push(mh);
                total_h += mh + line_gap;
            }
            if !row_heights.is_empty() {
                total_h -= line_gap;
            }
            let w = (max_w + pad_x * 2).min(max_text_w + pad_x * 2);
            let h = total_h.min(dpi.px(560)).max(dpi.px(28));

            st.canvas.ensure_size(w, h);
            st.canvas.clear(st.bg);
            st.canvas.stroke_rect(0, 0, w, h, st.border);
            let mut cy = pad_y;
            for ((txt, col, bold), rh) in st.lines.iter().zip(row_heights.iter()) {
                let font = st.fonts.get(dpi, false, if *bold { 92 } else { 88 }, *bold);
                st.canvas
                    .draw_text_wrapped(pad_x, cy, w - pad_x * 2, *rh, txt, font, *col);
                cy += *rh + line_gap;
            }
            (w, h)
        });

        let (vx, vy, vr, vb) = get_virtual_screen_bounds();
        let mut x = cursor_x + dpi.px(14);
        let mut y = cursor_y + dpi.px(18);
        if x + win_w > vr - 6 {
            x = (cursor_x - win_w - dpi.px(10)).max(vx + 6);
        }
        if y + win_h > vb - 6 {
            y = (cursor_y - win_h - dpi.px(12)).max(vy + 6);
        }

        unsafe {
            let z = if self.topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
            SetWindowPos(self.hwnd, z, x, y, win_w, win_h, SWP_NOACTIVATE | SWP_NOOWNERZORDER);
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
            if !self.visible {
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.visible = true;
            }
        }
    }

    pub fn hide(&mut self) {
        if self.visible && !self.hwnd.is_null() {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    pub fn destroy(&mut self) {
        self.hide();
        if !self.hwnd.is_null() {
            unsafe {
                DestroyWindow(self.hwnd);
            }
            self.hwnd = std::ptr::null_mut();
        }
        TOOLTIP_STATE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

impl Drop for TooltipWindow {
    fn drop(&mut self) {
        self.destroy();
    }
}
