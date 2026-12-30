//! Theme-aware custom Win32 popup menu (zero native white `TrackPopupMenuEx`, zero `WS_EX_LAYERED`,
//! zero GPU). Supports checkmarks, separators, hover highlight, keyboard Up/Down/Enter/Esc, and
//! nested one-level submenus (e.g. 8-theme & alpha pickers) rendered with the active `ThemePalette`.

use crate::canvas::{to_wide, DibCanvas, DpiScale, FontCache};
use crate::themes::ThemePalette;
use crate::topmost::{apply_win11_rounded_corners, get_monitor_work_area_for_point};
use std::cell::RefCell;
use std::sync::Once;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetDC, ReleaseDC, PAINTSTRUCT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT,
    VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetWindowRect, LoadCursorW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowPos,
    ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST, IDC_ARROW, MSG,
    SWP_NOACTIVATE, SWP_NOOWNERZORDER, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, WA_INACTIVE,
    WM_ACTIVATE, WM_CANCELMODE, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
    WM_RBUTTONUP, WNDCLASSW, WS_CLIPSIBLINGS, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const WM_MOUSELEAVE: u32 = 0x02A3;

const POPUP_MENU_CLASS: &str = "AgyMonitorThemedMenuV8";
static REG_MENU_CLASS: Once = Once::new();

#[derive(Debug, Clone)]
pub enum PopupMenuItem {
    Action {
        id: u32,
        label: String,
        checked: bool,
    },
    Separator,
    Submenu {
        label: String,
        items: Vec<PopupMenuItem>,
    },
}

struct MenuSurface {
    hwnd: HWND,
    items: Vec<PopupMenuItem>,
    row_rects: Vec<(i32, i32)>, // (y0, y1) per item
    hover_idx: Option<usize>,
    width: i32,
    height: i32,
    canvas: DibCanvas,
    fonts: FontCache,
    tracking: bool,
}

impl MenuSurface {
    fn new(hwnd: HWND, items: Vec<PopupMenuItem>) -> Self {
        Self {
            hwnd,
            items,
            row_rects: Vec::new(),
            hover_idx: None,
            width: 0,
            height: 0,
            canvas: DibCanvas::default(),
            fonts: FontCache::default(),
            tracking: false,
        }
    }

    fn hit_row(&self, y: i32) -> Option<usize> {
        for (i, &(y0, y1)) in self.row_rects.iter().enumerate() {
            if y >= y0 && y < y1 {
                if !matches!(self.items[i], PopupMenuItem::Separator) {
                    return Some(i);
                }
                return None;
            }
        }
        None
    }

    fn render(&mut self, dpi: DpiScale, t: &ThemePalette) -> (i32, i32) {
        let pad_x = dpi.px(6);
        let pad_y = dpi.px(6);
        let check_w = dpi.px(22);
        let arrow_w = dpi.px(18);
        let row_h = dpi.px(28);
        let sep_h = dpi.px(9);

        let f_ui = self.fonts.get(dpi, false, 92, false);
        let f_ui_b = self.fonts.get(dpi, false, 92, true);
        let f_chk = self.fonts.get(dpi, false, 96, true);

        self.canvas.ensure_size(dpi.px(280), dpi.px(48));
        let mut max_lbl_w = dpi.px(120);
        let mut has_sub = false;
        let mut total_h = pad_y * 2;
        self.row_rects.clear();
        for item in &self.items {
            match item {
                PopupMenuItem::Separator => {
                    self.row_rects.push((total_h, total_h + sep_h));
                    total_h += sep_h;
                }
                PopupMenuItem::Action { label, checked, .. } => {
                    let f = if *checked { f_ui_b } else { f_ui };
                    let (tw, _) = self.canvas.measure_text(label, f);
                    max_lbl_w = max_lbl_w.max(tw);
                    self.row_rects.push((total_h, total_h + row_h));
                    total_h += row_h;
                }
                PopupMenuItem::Submenu { label, .. } => {
                    has_sub = true;
                    let (tw, _) = self.canvas.measure_text(label, f_ui);
                    max_lbl_w = max_lbl_w.max(tw);
                    self.row_rects.push((total_h, total_h + row_h));
                    total_h += row_h;
                }
            }
        }
        let right_pad = if has_sub { arrow_w + dpi.px(10) } else { dpi.px(14) };
        let w = (pad_x * 2 + check_w + max_lbl_w + right_pad).clamp(dpi.px(164), dpi.px(360));
        let h = total_h.max(dpi.px(32));

        self.canvas.ensure_size(w, h);
        self.canvas.clear(t.card_bg);

        let r_hl = dpi.px(5);
        for (idx, item) in self.items.iter().enumerate() {
            let (y0, y1) = self.row_rects[idx];
            let hovered = self.hover_idx == Some(idx);
            match item {
                PopupMenuItem::Separator => {
                    let ly = (y0 + y1) / 2;
                    self.canvas.fill_rect(pad_x + dpi.px(4), ly, w - (pad_x + dpi.px(4)) * 2, 1, t.border_soft);
                }
                PopupMenuItem::Action { label, checked, .. } => {
                    if hovered {
                        self.canvas.fill_round_rect(
                            pad_x,
                            y0 + 1,
                            w - pad_x * 2,
                            (y1 - y0 - 2).max(1),
                            r_hl,
                            t.btn_hover,
                            None,
                        );
                    }
                    if *checked {
                        self.canvas.draw_text_single(
                            pad_x + dpi.px(5),
                            y0,
                            check_w - dpi.px(4),
                            y1 - y0,
                            "✓",
                            f_chk,
                            t.cyan,
                            false,
                        );
                    }
                    let txt_col = if *checked && !hovered { t.cyan } else { t.text_primary };
                    let f = if *checked { f_ui_b } else { f_ui };
                    self.canvas.draw_text_single(
                        pad_x + check_w,
                        y0,
                        w - pad_x * 2 - check_w - dpi.px(8),
                        y1 - y0,
                        label,
                        f,
                        txt_col,
                        false,
                    );
                }
                PopupMenuItem::Submenu { label, .. } => {
                    if hovered {
                        self.canvas.fill_round_rect(
                            pad_x,
                            y0 + 1,
                            w - pad_x * 2,
                            (y1 - y0 - 2).max(1),
                            r_hl,
                            t.btn_hover,
                            None,
                        );
                    }
                    self.canvas.draw_text_single(
                        pad_x + check_w,
                        y0,
                        w - pad_x * 2 - check_w - arrow_w - dpi.px(6),
                        y1 - y0,
                        label,
                        f_ui,
                        t.text_primary,
                        false,
                    );
                    self.canvas.draw_text_single(
                        w - pad_x - arrow_w,
                        y0,
                        arrow_w - dpi.px(2),
                        y1 - y0,
                        "▸",
                        f_ui,
                        if hovered { t.text_primary } else { t.text_secondary },
                        true,
                    );
                }
            }
        }
        self.canvas.stroke_rect(0, 0, w, h, t.border);
        self.width = w;
        self.height = h;
        (w, h)
    }

    fn present(&self) {
        if self.hwnd.is_null() {
            return;
        }
        unsafe {
            let dc = GetDC(self.hwnd);
            if !dc.is_null() {
                self.canvas.present_to(dc);
                ReleaseDC(self.hwnd, dc);
            }
        }
    }
}

struct ActivePopupState {
    theme: ThemePalette,
    dpi: DpiScale,
    root: MenuSurface,
    sub: Option<MenuSurface>,
    sub_parent_idx: Option<usize>,
    selected_id: Option<u32>,
    done: bool,
}

thread_local! {
    static POPUP_STATE: RefCell<Option<ActivePopupState>> = const { RefCell::new(None) };
}

fn ensure_menu_class() {
    REG_MENU_CLASS.call_once(|| unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls_w = to_wide(POPUP_MENU_CLASS);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(menu_wnd_proc),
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
    });
}

fn create_menu_hwnd(owner: HWND) -> HWND {
    ensure_menu_class();
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls_w = to_wide(POPUP_MENU_CLASS);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            cls_w.as_ptr(),
            std::ptr::null(),
            WS_POPUP | WS_CLIPSIBLINGS,
            -32000,
            -32000,
            16,
            16,
            owner,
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

fn close_submenu(st: &mut ActivePopupState) {
    if let Some(sub) = st.sub.take() {
        if !sub.hwnd.is_null() {
            unsafe {
                ShowWindow(sub.hwnd, SW_HIDE);
                DestroyWindow(sub.hwnd);
            }
        }
    }
    st.sub_parent_idx = None;
}

fn open_submenu_for(st: &mut ActivePopupState, parent_idx: usize) {
    if st.sub_parent_idx == Some(parent_idx) && st.sub.is_some() {
        return;
    }
    close_submenu(st);
    let sub_items = match st.root.items.get(parent_idx) {
        Some(PopupMenuItem::Submenu { items, .. }) if !items.is_empty() => items.clone(),
        _ => return,
    };
    let sub_hwnd = create_menu_hwnd(st.root.hwnd);
    if sub_hwnd.is_null() {
        return;
    }
    let mut sub = MenuSurface::new(sub_hwnd, sub_items);
    let (sw, sh) = sub.render(st.dpi, &st.theme);

    let mut rrc: RECT = unsafe { std::mem::zeroed() };
    unsafe {
        GetWindowRect(st.root.hwnd, &mut rrc);
    }
    let row_y0 = st.root.row_rects.get(parent_idx).map(|r| r.0).unwrap_or(0);
    let (vx, vy, vr, vb) = get_monitor_work_area_for_point(rrc.right, rrc.top + row_y0);
    let mut sx = rrc.right - 2;
    if sx + sw > vr - 4 {
        sx = (rrc.left - sw + 2).max(vx + 4);
    }
    let mut sy = rrc.top + row_y0 - st.dpi.px(6);
    if sy + sh > vb - 4 {
        sy = (vb - sh - 4).max(vy + 4);
    }
    sy = sy.max(vy + 4);

    unsafe {
        SetWindowPos(
            sub_hwnd,
            HWND_TOPMOST,
            sx,
            sy,
            sw,
            sh,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
        ShowWindow(sub_hwnd, SW_SHOWNOACTIVATE);
    }
    sub.present();
    st.sub = Some(sub);
    st.sub_parent_idx = Some(parent_idx);
}

fn step_hover(surface: &mut MenuSurface, dir: i32) {
    let n = surface.items.len();
    if n == 0 {
        return;
    }
    let mut idx = match surface.hover_idx {
        Some(cur) => {
            if dir > 0 {
                (cur + 1) % n
            } else {
                (cur + n - 1) % n
            }
        }
        None => {
            if dir > 0 { 0 } else { n - 1 }
        }
    };
    for _ in 0..n {
        if !matches!(surface.items[idx], PopupMenuItem::Separator) {
            surface.hover_idx = Some(idx);
            return;
        }
        idx = if dir > 0 { (idx + 1) % n } else { (idx + n - 1) % n };
    }
}

unsafe extern "system" fn menu_wnd_proc(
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
            POPUP_STATE.with(|cell| {
                if let Ok(b) = cell.try_borrow() {
                    if let Some(st) = b.as_ref() {
                        if hwnd == st.root.hwnd {
                            st.root.canvas.present_to(hdc);
                        } else if let Some(sub) = &st.sub {
                            if hwnd == sub.hwnd {
                                sub.canvas.present_to(hdc);
                            }
                        }
                    }
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_CANCELMODE => {
            POPUP_STATE.with(|cell| {
                if let Ok(mut b) = cell.try_borrow_mut() {
                    if let Some(st) = b.as_mut() {
                        st.done = true;
                    }
                }
            });
            0
        }
        WM_ACTIVATE => {
            let state_lo = (wparam & 0xFFFF) as u32;
            let other_hwnd = lparam as HWND;
            if state_lo == WA_INACTIVE {
                POPUP_STATE.with(|cell| {
                    if let Ok(mut b) = cell.try_borrow_mut() {
                        if let Some(st) = b.as_mut() {
                            let is_root = other_hwnd == st.root.hwnd;
                            let is_sub = st.sub.as_ref().is_some_and(|s| s.hwnd == other_hwnd);
                            if !is_root && !is_sub {
                                st.done = true;
                            }
                        }
                    }
                });
            }
            0
        }
        WM_MOUSEMOVE => {
            let cy = ((lparam >> 16) as i16) as i32;
            POPUP_STATE.with(|cell| {
                if let Ok(mut b) = cell.try_borrow_mut() {
                    let Some(st) = b.as_mut() else { return };
                    let dpi = st.dpi;
                    let theme = st.theme.clone();
                    if hwnd == st.root.hwnd {
                        if !st.root.tracking {
                            let mut tme = TRACKMOUSEEVENT {
                                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                dwHoverTime: 0,
                            };
                            TrackMouseEvent(&mut tme);
                            st.root.tracking = true;
                        }
                        let hit = st.root.hit_row(cy);
                        if hit != st.root.hover_idx {
                            st.root.hover_idx = hit;
                            st.root.render(dpi, &theme);
                            st.root.present();
                            match hit.and_then(|i| st.root.items.get(i)) {
                                Some(PopupMenuItem::Submenu { .. }) => {
                                    if let Some(i) = hit {
                                        open_submenu_for(st, i);
                                    }
                                }
                                Some(_) => close_submenu(st),
                                None => {}
                            }
                        }
                    } else if let Some(sub) = st.sub.as_mut() {
                        if hwnd == sub.hwnd {
                            if !sub.tracking {
                                let mut tme = TRACKMOUSEEVENT {
                                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                                    dwFlags: TME_LEAVE,
                                    hwndTrack: hwnd,
                                    dwHoverTime: 0,
                                };
                                TrackMouseEvent(&mut tme);
                                sub.tracking = true;
                            }
                            let hit = sub.hit_row(cy);
                            if hit != sub.hover_idx {
                                sub.hover_idx = hit;
                                sub.render(dpi, &theme);
                                sub.present();
                            }
                        }
                    }
                }
            });
            0
        }
        WM_MOUSELEAVE => {
            POPUP_STATE.with(|cell| {
                if let Ok(mut b) = cell.try_borrow_mut() {
                    let Some(st) = b.as_mut() else { return };
                    let dpi = st.dpi;
                    let theme = st.theme.clone();
                    if hwnd == st.root.hwnd {
                        st.root.tracking = false;
                        // Keep highlight on the parent submenu item while pointer moves into the submenu
                        if st.sub.is_none() && st.root.hover_idx.is_some() {
                            st.root.hover_idx = None;
                            st.root.render(dpi, &theme);
                            st.root.present();
                        }
                    } else if let Some(sub) = st.sub.as_mut() {
                        if hwnd == sub.hwnd {
                            sub.tracking = false;
                            if sub.hover_idx.is_some() {
                                sub.hover_idx = None;
                                sub.render(dpi, &theme);
                                sub.present();
                            }
                        }
                    }
                }
            });
            0
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            let cy = ((lparam >> 16) as i16) as i32;
            POPUP_STATE.with(|cell| {
                if let Ok(mut b) = cell.try_borrow_mut() {
                    let Some(st) = b.as_mut() else { return };
                    if hwnd == st.root.hwnd {
                        if let Some(idx) = st.root.hit_row(cy) {
                            match &st.root.items[idx] {
                                PopupMenuItem::Action { id, .. } => {
                                    st.selected_id = Some(*id);
                                    st.done = true;
                                }
                                PopupMenuItem::Submenu { .. } => {
                                    open_submenu_for(st, idx);
                                }
                                PopupMenuItem::Separator => {}
                            }
                        }
                    } else if let Some(sub) = st.sub.as_ref() {
                        if hwnd == sub.hwnd {
                            if let Some(idx) = sub.hit_row(cy) {
                                if let PopupMenuItem::Action { id, .. } = &sub.items[idx] {
                                    st.selected_id = Some(*id);
                                    st.done = true;
                                }
                            }
                        }
                    }
                }
            });
            0
        }
        WM_KEYDOWN => {
            let vk = wparam as u16;
            POPUP_STATE.with(|cell| {
                if let Ok(mut b) = cell.try_borrow_mut() {
                    let Some(st) = b.as_mut() else { return };
                    let dpi = st.dpi;
                    let theme = st.theme.clone();
                    if vk == VK_ESCAPE {
                        if st.sub.is_some() {
                            close_submenu(st);
                        } else {
                            st.done = true;
                        }
                    } else if vk == VK_DOWN || vk == VK_UP {
                        let dir = if vk == VK_DOWN { 1 } else { -1 };
                        if let Some(sub) = st.sub.as_mut() {
                            step_hover(sub, dir);
                            sub.render(dpi, &theme);
                            sub.present();
                        } else {
                            step_hover(&mut st.root, dir);
                            st.root.render(dpi, &theme);
                            st.root.present();
                        }
                    } else if vk == VK_RIGHT {
                        if let Some(i) = st.root.hover_idx {
                            if matches!(st.root.items.get(i), Some(PopupMenuItem::Submenu { .. })) {
                                open_submenu_for(st, i);
                                if let Some(sub) = st.sub.as_mut() {
                                    step_hover(sub, 1);
                                    sub.render(dpi, &theme);
                                    sub.present();
                                }
                            }
                        }
                    } else if vk == VK_LEFT {
                        close_submenu(st);
                    } else if vk == VK_RETURN {
                        if let Some(sub) = st.sub.as_ref() {
                            if let Some(i) = sub.hover_idx {
                                if let PopupMenuItem::Action { id, .. } = &sub.items[i] {
                                    st.selected_id = Some(*id);
                                    st.done = true;
                                }
                            }
                        } else if let Some(i) = st.root.hover_idx {
                            match &st.root.items[i] {
                                PopupMenuItem::Action { id, .. } => {
                                    st.selected_id = Some(*id);
                                    st.done = true;
                                }
                                PopupMenuItem::Submenu { .. } => open_submenu_for(st, i),
                                PopupMenuItem::Separator => {}
                            }
                        }
                    }
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Show a theme-styled custom popup menu at cursor (or explicit `(anchor_x, anchor_y)`) completely
/// outside any `APP` RefCell borrow. Returns the selected action `id` or `None` if dismissed.
pub fn show_themed_popup_menu(
    owner: HWND,
    anchor: Option<(i32, i32)>,
    align_bottom: bool,
    items: Vec<PopupMenuItem>,
    theme: &ThemePalette,
) -> Option<u32> {
    if items.is_empty() {
        return None;
    }
    // Re-entrancy guard: refuse overlapping popup session instead of clobbering active HWNDs
    let already_active = POPUP_STATE.with(|cell| cell.borrow().is_some());
    if already_active {
        return None;
    }
    let root_hwnd = create_menu_hwnd(owner);
    if root_hwnd.is_null() {
        return None;
    }
    let dpi = DpiScale::for_hwnd(if !owner.is_null() { owner } else { root_hwnd });
    let mut root = MenuSurface::new(root_hwnd, items);
    let (w, h) = root.render(dpi, theme);

    let (ax, ay) = anchor.unwrap_or_else(|| {
        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
        }
        (pt.x, pt.y)
    });
    let (vx, vy, vr, vb) = get_monitor_work_area_for_point(ax, ay);
    let x = ax.clamp(vx + 4, (vr - w - 4).max(vx + 4));
    let mut y = if align_bottom { ay - h } else { ay };
    if y + h > vb - 4 {
        y = (ay - h).max(vy + 4);
    }
    y = y.clamp(vy + 4, (vb - h - 4).max(vy + 4));

    POPUP_STATE.with(|cell| {
        *cell.borrow_mut() = Some(ActivePopupState {
            theme: theme.clone(),
            dpi,
            root,
            sub: None,
            sub_parent_idx: None,
            selected_id: None,
            done: false,
        });
    });

    unsafe {
        SetWindowPos(
            root_hwnd,
            HWND_TOPMOST,
            x,
            y,
            w,
            h,
            SWP_NOOWNERZORDER,
        );
        ShowWindow(root_hwnd, SW_SHOW);
        SetForegroundWindow(root_hwnd);
    }
    POPUP_STATE.with(|cell| {
        if let Some(st) = cell.borrow().as_ref() {
            st.root.present();
        }
    });

    let mut deferred_quit_code: Option<i32> = None;
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        loop {
            let is_done = POPUP_STATE.with(|cell| {
                cell.borrow().as_ref().map_or(true, |st| st.done)
            });
            if is_done {
                break;
            }
            let r = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
            if r == 0 {
                // Preserve WM_QUIT exit code and re-post after destroying popup windows
                deferred_quit_code = Some(msg.wParam as i32);
                break;
            }
            if r < 0 {
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let result = POPUP_STATE.with(|cell| {
        let mut st_opt = cell.borrow_mut().take();
        if let Some(st) = st_opt.as_mut() {
            close_submenu(st);
            if !st.root.hwnd.is_null() {
                unsafe {
                    ShowWindow(st.root.hwnd, SW_HIDE);
                    DestroyWindow(st.root.hwnd);
                }
            }
            st.selected_id
        } else {
            None
        }
    });
    if let Some(code) = deferred_quit_code {
        unsafe {
            PostQuitMessage(code);
        }
    }
    result
}

/// Render a standalone menu preview into a `DibCanvas` for hidden-desktop visual self-test.
pub fn render_menu_preview(
    dpi: DpiScale,
    items: Vec<PopupMenuItem>,
    theme: &ThemePalette,
    hover_idx: Option<usize>,
) -> DibCanvas {
    let mut s = MenuSurface::new(std::ptr::null_mut(), items);
    s.hover_idx = hover_idx;
    let _ = s.render(dpi, theme);
    s.canvas
}
