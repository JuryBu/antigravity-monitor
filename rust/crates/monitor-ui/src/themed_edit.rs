//! Theme-aware borderless Win32 `EDIT` control wrapper & per-window `WM_CTLCOLOREDIT` brush.
//!
//! Eliminates:
//! 1. Native ComCtl32 v6 1px bright-white `WS_BORDER` inside dark modals (replaced by canvas-drawn
//!    rounded themed frame with focus highlight).
//! 2. Native pure-white Win32 right-click `WM_CONTEXTMENU` on `EDIT` controls (intercepted via
//!    per-HWND subclass and rendered through our zero-GPU `popup_menu::show_themed_popup_menu`).
//! 3. Cross-window brush contamination between Appearance live preview (light/dark) and Settings /
//!    Slots modals (each modal owns its own `WindowEditBrush`).
//! 4. Hover-induced `MoveWindow`/`WM_SETFONT` flicker & first-frame `(0,0)` flash.

use crate::canvas::{to_wide, DibCanvas, DpiScale, HitRect};
use crate::popup_menu::{show_themed_popup_menu, PopupMenuItem};
use crate::themes::{get_base_theme, ThemePalette};
use std::cell::RefCell;
use std::collections::HashMap;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, InvalidateRect, SetBkColor, SetTextColor, HBRUSH, HDC, HFONT,
    HGDIOBJ,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DestroyWindow, GetParent, GetWindowTextLengthW,
    GetWindowTextW, MoveWindow, PostMessageW, SendMessageW, SetWindowLongPtrW, SetWindowTextW,
    ShowWindow, ES_AUTOHSCROLL, GWLP_WNDPROC, SW_SHOW, WM_CHAR, WM_KEYDOWN, WM_NCDESTROY,
    WM_SETFONT, WS_CHILD, WS_TABSTOP,
};

const WM_SETFOCUS_MSG: u32 = 0x0007;
const WM_KILLFOCUS_MSG: u32 = 0x0008;
const WM_CONTEXTMENU_MSG: u32 = 0x007B;
const WM_CUT_MSG: u32 = 0x0300;
const WM_COPY_MSG: u32 = 0x0301;
const WM_PASTE_MSG: u32 = 0x0302;
const EM_GETSEL_MSG: u32 = 0x00B0;
const EM_SETSEL_MSG: u32 = 0x00B1;
const EM_SETLIMITTEXT_MSG: u32 = 0x00C5;
const EM_CANUNDO_MSG: u32 = 0x00C6;
const EM_UNDO_MSG: u32 = 0x00C7;
const EM_SETMARGINS_MSG: u32 = 0x00D3;
const EC_LEFTMARGIN: usize = 0x0001;
const EC_RIGHTMARGIN: usize = 0x0002;

type WndProcFn = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

struct EditSubclassEntry {
    orig_proc: WndProcFn,
    theme: ThemePalette,
}

thread_local! {
    static EDIT_SUBCLASSES: RefCell<HashMap<usize, EditSubclassEntry>> = RefCell::new(HashMap::new());
}

fn apply_uxtheme_window_theme(hwnd: HWND, dark: bool) {
    if hwnd.is_null() {
        return;
    }
    let dll_w: Vec<u16> = "uxtheme.dll\0".encode_utf16().collect();
    let theme_w = to_wide(if dark { "DarkMode_Explorer" } else { "" });
    unsafe {
        let hmod = LoadLibraryW(dll_w.as_ptr());
        if hmod.is_null() {
            return;
        }
        let proc = GetProcAddress(hmod, b"SetWindowTheme\0".as_ptr());
        if let Some(p) = proc {
            let f: unsafe extern "system" fn(HWND, *const u16, *const u16) -> i32 =
                std::mem::transmute(p);
            let _ = f(hwnd, theme_w.as_ptr(), std::ptr::null());
        }
    }
}

unsafe extern "system" fn themed_edit_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let key = hwnd as usize;
    let orig = EDIT_SUBCLASSES.with(|cell| {
        cell.borrow().get(&key).map(|e| e.orig_proc)
    });
    let Some(orig_proc) = orig else {
        return 0;
    };

    match msg {
        WM_CONTEXTMENU_MSG => {
            SetFocus(hwnd);
            let mut sel_start: u32 = 0;
            let mut sel_end: u32 = 0;
            SendMessageW(
                hwnd,
                EM_GETSEL_MSG,
                &mut sel_start as *mut u32 as usize,
                &mut sel_end as *mut u32 as isize,
            );
            let has_sel = sel_end > sel_start;
            let can_undo = SendMessageW(hwnd, EM_CANUNDO_MSG, 0, 0) != 0;
            let text_len = GetWindowTextLengthW(hwnd);
            let theme = EDIT_SUBCLASSES.with(|cell| {
                cell.borrow()
                    .get(&key)
                    .map(|e| e.theme.clone())
                    .unwrap_or_else(|| get_base_theme("obsidian_dark"))
            });

            let mut items = Vec::with_capacity(6);
            if can_undo {
                items.push(PopupMenuItem::Action {
                    id: 1,
                    label: "撤销".to_string(),
                    checked: false,
                });
                items.push(PopupMenuItem::Separator);
            }
            if has_sel {
                items.push(PopupMenuItem::Action {
                    id: 2,
                    label: "剪切".to_string(),
                    checked: false,
                });
                items.push(PopupMenuItem::Action {
                    id: 3,
                    label: "复制".to_string(),
                    checked: false,
                });
            }
            items.push(PopupMenuItem::Action {
                id: 4,
                label: "粘贴".to_string(),
                checked: false,
            });
            if text_len > 0 {
                items.push(PopupMenuItem::Separator);
                items.push(PopupMenuItem::Action {
                    id: 5,
                    label: "全选".to_string(),
                    checked: false,
                });
            }

            let lx = (lparam as i16) as i32;
            let ly = ((lparam >> 16) as i16) as i32;
            let anchor = if lx == -1 && ly == -1 {
                None
            } else {
                Some((lx, ly))
            };
            let owner = GetParent(hwnd);
            let cmd = show_themed_popup_menu(
                if !owner.is_null() { owner } else { hwnd },
                anchor,
                false,
                items,
                &theme,
            );
            match cmd {
                Some(1) => {
                    SendMessageW(hwnd, EM_UNDO_MSG, 0, 0);
                }
                Some(2) => {
                    SendMessageW(hwnd, WM_CUT_MSG, 0, 0);
                }
                Some(3) => {
                    SendMessageW(hwnd, WM_COPY_MSG, 0, 0);
                }
                Some(4) => {
                    SendMessageW(hwnd, WM_PASTE_MSG, 0, 0);
                }
                Some(5) => {
                    SendMessageW(hwnd, EM_SETSEL_MSG, 0, -1);
                }
                _ => {}
            }
            0
        }
        WM_SETFOCUS_MSG | WM_KILLFOCUS_MSG => {
            let res = CallWindowProcW(Some(orig_proc), hwnd, msg, wparam, lparam);
            let parent = GetParent(hwnd);
            if !parent.is_null() {
                InvalidateRect(parent, std::ptr::null(), 0);
            }
            res
        }
        WM_CHAR => {
            let ch = wparam as u16;
            if ch == VK_ESCAPE {
                let parent = GetParent(hwnd);
                if !parent.is_null() {
                    PostMessageW(parent, WM_KEYDOWN, VK_ESCAPE as usize, 0);
                }
                return 0;
            }
            if ch == VK_RETURN {
                // Suppress single-line EDIT MessageBeep on Enter
                return 0;
            }
            CallWindowProcW(Some(orig_proc), hwnd, msg, wparam, lparam)
        }
        WM_NCDESTROY => {
            EDIT_SUBCLASSES.with(|cell| {
                if let Ok(mut map) = cell.try_borrow_mut() {
                    map.remove(&key);
                }
            });
            CallWindowProcW(Some(orig_proc), hwnd, msg, wparam, lparam)
        }
        _ => CallWindowProcW(Some(orig_proc), hwnd, msg, wparam, lparam),
    }
}

/// Per-window `WM_CTLCOLOREDIT` brush + color cache (prevents light/dark cross-contamination
/// across simultaneously open modals and guarantees deterministic GDI cleanup).
pub struct WindowEditBrush {
    bg_colorref: u32,
    fg_colorref: u32,
    brush: HBRUSH,
}

impl Default for WindowEditBrush {
    fn default() -> Self {
        Self {
            bg_colorref: 0,
            fg_colorref: 0x00FFFFFF,
            brush: std::ptr::null_mut(),
        }
    }
}

impl WindowEditBrush {
    pub fn sync(&mut self, theme: &ThemePalette) {
        let bg = theme.card_alt_bg.to_colorref();
        let fg = theme.text_primary.to_colorref();
        self.fg_colorref = fg;
        if self.brush.is_null() || self.bg_colorref != bg {
            if !self.brush.is_null() {
                unsafe {
                    DeleteObject(self.brush as HGDIOBJ);
                }
            }
            self.brush = unsafe { CreateSolidBrush(bg) };
            self.bg_colorref = bg;
        }
    }

    pub fn handle_ctlcolor(&self, hdc: HDC) -> LRESULT {
        if self.brush.is_null() {
            return 0;
        }
        unsafe {
            SetTextColor(hdc, self.fg_colorref);
            SetBkColor(hdc, self.bg_colorref);
        }
        self.brush as LRESULT
    }

    pub fn release(&mut self) {
        if !self.brush.is_null() {
            unsafe {
                DeleteObject(self.brush as HGDIOBJ);
            }
            self.brush = std::ptr::null_mut();
            self.bg_colorref = 0;
        }
    }
}

impl Drop for WindowEditBrush {
    fn drop(&mut self) {
        self.release();
    }
}

/// Borderless themed `EDIT` control with cached layout (zero hover flicker, zero white border,
/// zero white right-click context menu).
pub struct ThemedEditControl {
    pub hwnd: HWND,
    last_font: HFONT,
    last_rect: (i32, i32, i32, i32),
    shown: bool,
    last_dark: Option<bool>,
}

impl Default for ThemedEditControl {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            last_font: std::ptr::null_mut(),
            last_rect: (0, 0, 0, 0),
            shown: false,
            last_dark: None,
        }
    }
}

impl ThemedEditControl {
    pub fn is_created(&self) -> bool {
        !self.hwnd.is_null()
    }

    pub fn create(parent: HWND, id: isize, font: HFONT, max_chars: Option<usize>) -> Self {
        if parent.is_null() {
            return Self::default();
        }
        let cls = to_wide("EDIT");
        let empty = to_wide("");
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                cls.as_ptr(),
                empty.as_ptr(),
                // Deliberately NO WS_BORDER (eliminates ComCtl32 1px white border) and
                // NO WS_VISIBLE (shown only after first MoveWindow -> zero (0,0) flash!).
                WS_CHILD | WS_TABSTOP | ES_AUTOHSCROLL as u32,
                0,
                0,
                64,
                20,
                parent,
                id as _,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if !hwnd.is_null() {
            unsafe {
                if !font.is_null() {
                    SendMessageW(hwnd, WM_SETFONT, font as usize, 0);
                }
                if let Some(lim) = max_chars {
                    SendMessageW(hwnd, EM_SETLIMITTEXT_MSG, lim, 0);
                }
                let margins = ((2usize) << 16) | 2usize;
                SendMessageW(hwnd, EM_SETMARGINS_MSG, EC_LEFTMARGIN | EC_RIGHTMARGIN, margins as isize);
                let prev = SetWindowLongPtrW(
                    hwnd,
                    GWLP_WNDPROC,
                    themed_edit_subclass_proc as *const () as isize,
                );
                if prev != 0 {
                    let orig_proc: WndProcFn = std::mem::transmute(prev);
                    EDIT_SUBCLASSES.with(|cell| {
                        cell.borrow_mut().insert(
                            hwnd as usize,
                            EditSubclassEntry {
                                orig_proc,
                                theme: get_base_theme("obsidian_dark"),
                            },
                        );
                    });
                }
            }
        }
        Self {
            hwnd,
            last_font: font,
            last_rect: (0, 0, 0, 0),
            shown: false,
            last_dark: None,
        }
    }

    pub fn text(&self) -> String {
        if self.hwnd.is_null() {
            return String::new();
        }
        unsafe {
            let len = GetWindowTextLengthW(self.hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let n = GetWindowTextW(self.hwnd, buf.as_mut_ptr(), buf.len() as i32);
            String::from_utf16_lossy(&buf[..n.max(0) as usize])
        }
    }

    pub fn set_text(&self, s: &str) {
        if self.hwnd.is_null() {
            return;
        }
        let w = to_wide(s);
        unsafe {
            SetWindowTextW(self.hwnd, w.as_ptr());
        }
    }

    /// Paint rounded themed outer frame on the parent canvas and position the borderless inner
    /// `EDIT` HWND only when geometry / font / dark-mode actually changed.
    pub fn layout(
        &mut self,
        canvas: &mut DibCanvas,
        dpi: DpiScale,
        outer: HitRect,
        font: HFONT,
        theme: &ThemePalette,
    ) {
        let focused = !self.hwnd.is_null() && unsafe { GetFocus() == self.hwnd };
        let border_col = if focused { theme.cyan } else { theme.border_soft };
        canvas.fill_round_rect(
            outer.x,
            outer.y,
            outer.w,
            outer.h,
            dpi.px(5),
            theme.card_alt_bg,
            Some(border_col),
        );

        if self.hwnd.is_null() {
            return;
        }

        let key = self.hwnd as usize;
        EDIT_SUBCLASSES.with(|cell| {
            if let Ok(mut map) = cell.try_borrow_mut() {
                if let Some(entry) = map.get_mut(&key) {
                    entry.theme = theme.clone();
                }
            }
        });

        let want_dark = !theme.is_light;
        if self.last_dark != Some(want_dark) {
            apply_uxtheme_window_theme(self.hwnd, want_dark);
            self.last_dark = Some(want_dark);
        }

        let inset_x = dpi.px(5).max(3);
        let text_h = dpi.px(16).max(14);
        let inset_y = ((outer.h - text_h) / 2).max(2);
        let ix = outer.x + inset_x;
        let iy = outer.y + inset_y;
        let iw = (outer.w - inset_x * 2).max(8);
        let ih = (outer.h - inset_y * 2).max(12);
        let rect = (ix, iy, iw, ih);

        unsafe {
            if font != self.last_font && !font.is_null() {
                SendMessageW(self.hwnd, WM_SETFONT, font as usize, 0);
                self.last_font = font;
            }
            if rect != self.last_rect {
                MoveWindow(self.hwnd, ix, iy, iw, ih, 1);
                self.last_rect = rect;
            }
            if !self.shown {
                ShowWindow(self.hwnd, SW_SHOW);
                self.shown = true;
            }
        }
    }

    pub fn invalidate(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                InvalidateRect(self.hwnd, std::ptr::null(), 1);
            }
        }
    }

    pub fn destroy(&mut self) {
        if !self.hwnd.is_null() {
            unsafe {
                DestroyWindow(self.hwnd);
            }
            self.hwnd = std::ptr::null_mut();
        }
        self.last_font = std::ptr::null_mut();
        self.last_rect = (0, 0, 0, 0);
        self.shown = false;
        self.last_dark = None;
    }
}
