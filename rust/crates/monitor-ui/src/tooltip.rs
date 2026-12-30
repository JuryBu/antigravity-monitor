//! Single-instance opaque, no-activate, zero-WS_EX_LAYERED anti-flash tooltip window.
//! Always positions off-screen / before `ShowWindow(SW_SHOWNOACTIVATE)` to eliminate `(0, 0)` flashes.

use crate::canvas::{to_wide, DibCanvas, DpiScale, FontCache};
use crate::themes::{Rgb, ThemePalette};
use crate::topmost::{
    apply_win11_rounded_corners, get_dpi_for_point, get_monitor_work_area_for_point,
};
use std::cell::RefCell;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowPos, ShowWindow,
    HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOPMOST, MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
    SWP_NOREDRAW, SW_HIDE, SW_SHOWNOACTIVATE, WM_DPICHANGED, WM_ERASEBKGND, WM_MOUSEACTIVATE,
    WM_NCHITTEST, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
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
        // Click/hover pass-through so a flipped tooltip near bottom-right NEVER steals WM_MOUSELEAVE and flickers!
        WM_NCHITTEST => HTTRANSPARENT as isize,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_DPICHANGED => 0,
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
                style: 0,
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
        // Query target monitor work area & effective DPI from cursor position FIRST (fixes cross-monitor DPI mismatch)
        let (vx, vy, vr, vb) = get_monitor_work_area_for_point(cursor_x, cursor_y);
        let dpi = DpiScale::from_dpi(get_dpi_for_point(cursor_x, cursor_y));
        let pad_x = dpi.px(10);
        let pad_y = dpi.px(8);
        let max_text_w = dpi.px(520).min(((vr - vx) - pad_x * 2 - dpi.px(24)).max(dpi.px(200)));
        let max_win_h = dpi.px(560).min(((vb - vy) - dpi.px(24)).max(dpi.px(160)));
        let line_gap = dpi.px(3);
        let muted_col = theme.text_muted;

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
            // Lightweight measurement DC without allocating a temporary DIBSection
            st.canvas.ensure_measure_dc();

            // Pass 1: measure natural single-line width to determine final content_w
            let mut max_w = dpi.px(140);
            for (txt, _, bold) in &st.lines {
                let font = st.fonts.get(dpi, false, if *bold { 92 } else { 88 }, *bold);
                let (tw, _th) = st.canvas.measure_text(txt, font);
                let clamped_w = (tw + dpi.px(2)).min(max_text_w);
                if clamped_w > max_w {
                    max_w = clamped_w;
                }
            }
            let content_w = max_w.min(max_text_w);

            // Pass 2: measure wrapped heights at the EXACT final `content_w` (eliminates wrap-height mismatch clipping)
            let mut total_h = pad_y * 2;
            let mut row_heights = Vec::with_capacity(st.lines.len());
            for (txt, _, bold) in &st.lines {
                let font = st.fonts.get(dpi, false, if *bold { 92 } else { 88 }, *bold);
                let mh = st
                    .canvas
                    .measure_wrapped_height(txt, font, content_w)
                    .max(dpi.px(16));
                row_heights.push(mh);
                total_h += mh + line_gap;
            }
            if !row_heights.is_empty() {
                total_h -= line_gap;
            }
            let w = content_w + pad_x * 2;
            let h = total_h.min(max_win_h).max(dpi.px(28));

            if !st.canvas.ensure_size(w, h) {
                return (w, h);
            }
            st.canvas.clear(st.bg);
            let mut cy = pad_y;
            let foot_reserve = dpi.px(18);
            let total_rows = st.lines.len();
            for (idx, ((txt, col, bold), rh)) in st.lines.iter().zip(row_heights.iter()).enumerate() {
                let remaining = total_rows.saturating_sub(idx);
                let bottom_limit = if remaining > 1 {
                    h - pad_y - foot_reserve
                } else {
                    h - pad_y
                };
                if cy + *rh > bottom_limit && idx > 0 {
                    let f_foot = st.fonts.get(dpi, false, 84, false);
                    let more_txt = format!("… 其余 {remaining} 行已折叠（单击打开详情窗查看）");
                    st.canvas.draw_text_single(
                        pad_x,
                        (h - pad_y - foot_reserve).max(cy),
                        content_w,
                        foot_reserve,
                        &more_txt,
                        f_foot,
                        muted_col,
                        false,
                    );
                    break;
                }
                let font = st.fonts.get(dpi, false, if *bold { 92 } else { 88 }, *bold);
                let avail_h = (h - pad_y - cy).max(0);
                if avail_h > 0 {
                    st.canvas
                        .draw_text_wrapped(pad_x, cy, content_w, (*rh).min(avail_h), txt, font, *col);
                }
                cy += *rh + line_gap;
            }
            // Draw outer border LAST so no text can ever paint over the bottom edge
            st.canvas.stroke_rect(0, 0, w, h, st.border);
            (w, h)
        });

        let mut x = cursor_x + dpi.px(14);
        let mut y = cursor_y + dpi.px(18);
        if x + win_w > vr - 6 {
            x = (cursor_x - win_w - dpi.px(10)).max(vx + 6);
        }
        if y + win_h > vb - 6 {
            y = (cursor_y - win_h - dpi.px(12)).max(vy + 6);
        }
        x = x.clamp(vx + 4, (vr - win_w - 4).max(vx + 4));
        y = y.clamp(vy + 4, (vb - win_h - 4).max(vy + 4));

        unsafe {
            let z = if self.topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
            SetWindowPos(
                self.hwnd,
                z,
                x,
                y,
                win_w,
                win_h,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOREDRAW,
            );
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
        // Release tooltip DIBSection immediately on hide so high-DPI idle RSS stays ultra-low
        TOOLTIP_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.canvas.release();
                st.lines.clear();
            }
        });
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
