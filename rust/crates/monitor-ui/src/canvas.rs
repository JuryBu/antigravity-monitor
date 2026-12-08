//! Zero-GPU 32-bit opaque DIBSection software anti-aliased canvas + GDI ClearType text engine
//! with unified PerMonitorV2 `DpiScale`, cached HFONT pool (zero GDI leaks), and HitTest table.

use crate::themes::Rgb;
use crate::wallpaper::RgbBuffer;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
    DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    DT_WORDBREAK, FF_DONTCARE, FW_BOLD, FW_NORMAL, HBITMAP, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS,
    SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;

pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DpiScale {
    pub dpi: u32,
}

impl DpiScale {
    pub fn for_hwnd(hwnd: HWND) -> Self {
        let dpi = if !hwnd.is_null() {
            let d = unsafe { GetDpiForWindow(hwnd) };
            if d >= 72 { d } else { 96 }
        } else {
            96
        };
        Self { dpi }
    }

    #[allow(dead_code)]
    pub const fn from_dpi(dpi: u32) -> Self {
        Self { dpi: if dpi >= 72 { dpi } else { 96 } }
    }

    /// Convert logical 96-DPI pixel to physical pixel.
    #[inline]
    pub fn px(self, logical: i32) -> i32 {
        ((logical as f64) * (self.dpi as f64) / 96.0).round() as i32
    }

    /// Convert physical pixel back to logical 96-DPI pixel.
    #[allow(dead_code)]
    #[inline]
    pub fn unpx(self, physical: i32) -> i32 {
        ((physical as f64) * 96.0 / (self.dpi as f64)).round() as i32
    }

    /// Font height for `CreateFontW` (`-MulDiv(pt, dpi, 72)`).
    #[inline]
    pub fn font_height(self, pt_tenths: i32) -> i32 {
        -(((pt_tenths as f64) * (self.dpi as f64) / 720.0).round() as i32).max(8)
    }
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
struct FontKey {
    mono: bool,
    pt_tenths: i32,
    bold: bool,
    dpi: u32,
}

pub struct FontCache {
    fonts: HashMap<FontKey, HFONT>,
}

impl Default for FontCache {
    fn default() -> Self {
        Self {
            fonts: HashMap::new(),
        }
    }
}

impl FontCache {
    pub fn get(&mut self, dpi: DpiScale, mono: bool, pt_tenths: i32, bold: bool) -> HFONT {
        let key = FontKey {
            mono,
            pt_tenths,
            bold,
            dpi: dpi.dpi,
        };
        if let Some(&hf) = self.fonts.get(&key) {
            return hf;
        }
        // Keep cache bounded so DPI switches never leak HFONTs
        if self.fonts.len() > 48 {
            self.clear();
        }
        let face = if mono { "Consolas" } else { "Microsoft YaHei UI" };
        let face_w = to_wide(face);
        let hf = unsafe {
            CreateFontW(
                dpi.font_height(pt_tenths),
                0,
                0,
                0,
                if bold { FW_BOLD as i32 } else { FW_NORMAL as i32 },
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face_w.as_ptr(),
            )
        };
        if !hf.is_null() {
            self.fonts.insert(key, hf);
        }
        hf
    }

    pub fn clear(&mut self) {
        for (_, hf) in self.fonts.drain() {
            if !hf.is_null() {
                unsafe {
                    DeleteObject(hf as HGDIOBJ);
                }
            }
        }
    }
}

impl Drop for FontCache {
    fn drop(&mut self) {
        self.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// 32-bit top-down opaque DIBSection surface backed by a single memory DC.
/// All resources are deterministically freed via `release()` (on collapse) and `Drop`.
pub struct DibCanvas {
    pub width: i32,
    pub height: i32,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u32,
}

impl Default for DibCanvas {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            mem_dc: std::ptr::null_mut(),
            bitmap: std::ptr::null_mut(),
            old_bitmap: std::ptr::null_mut(),
            bits: std::ptr::null_mut(),
        }
    }
}

impl DibCanvas {
    pub fn ensure_size(&mut self, width: i32, height: i32) -> bool {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h && !self.mem_dc.is_null() && !self.bits.is_null() {
            return true;
        }
        self.release();
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return false;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down DIB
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
            let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(
                dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_ptr,
                std::ptr::null_mut(),
                0,
            );
            if bmp.is_null() || bits_ptr.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp as HGDIOBJ);
                }
                DeleteDC(dc);
                return false;
            }
            let old = SelectObject(dc, bmp as HGDIOBJ);
            SetBkMode(dc, TRANSPARENT as i32);
            self.width = w;
            self.height = h;
            self.mem_dc = dc;
            self.bitmap = bmp;
            self.old_bitmap = old;
            self.bits = bits_ptr as *mut u32;
            true
        }
    }

    /// Deterministically release GDI DC + HBITMAP (used when collapsing expanded panel to reclaim 4-5 MB).
    pub fn release(&mut self) {
        unsafe {
            if !self.mem_dc.is_null() {
                if !self.old_bitmap.is_null() {
                    SelectObject(self.mem_dc, self.old_bitmap);
                }
                if !self.bitmap.is_null() {
                    DeleteObject(self.bitmap as HGDIOBJ);
                }
                DeleteDC(self.mem_dc);
            }
        }
        self.width = 0;
        self.height = 0;
        self.mem_dc = std::ptr::null_mut();
        self.bitmap = std::ptr::null_mut();
        self.old_bitmap = std::ptr::null_mut();
        self.bits = std::ptr::null_mut();
    }

    #[inline]
    fn pixels_mut(&mut self) -> &mut [u32] {
        if self.bits.is_null() || self.width <= 0 || self.height <= 0 {
            return &mut [];
        }
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.width as usize) * (self.height as usize)) }
    }

    pub fn clear(&mut self, color: Rgb) {
        let px = color.to_bgra_u32();
        for p in self.pixels_mut() {
            *p = px;
        }
    }

    #[inline]
    pub fn blend_pixel(&mut self, x: i32, y: i32, col: Rgb, alpha: u8) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height || alpha == 0 {
            return;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        let buf = self.pixels_mut();
        if alpha == 255 {
            buf[idx] = col.to_bgra_u32();
            return;
        }
        let dst = buf[idx];
        let dr = ((dst >> 16) & 0xFF) as u32;
        let dg = ((dst >> 8) & 0xFF) as u32;
        let db = (dst & 0xFF) as u32;
        let a = alpha as u32;
        let inv = 255 - a;
        let nr = (dr * inv + (col.r as u32) * a) / 255;
        let ng = (dg * inv + (col.g as u32) * a) / 255;
        let nb = (db * inv + (col.b as u32) * a) / 255;
        buf[idx] = 0xFF00_0000 | (nr << 16) | (ng << 8) | nb;
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: Rgb) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let px = col.to_bgra_u32();
        let stride = self.width as usize;
        let buf = self.pixels_mut();
        for py in y0..y1 {
            let row = (py as usize) * stride;
            for p in &mut buf[row + x0 as usize..row + x1 as usize] {
                *p = px;
            }
        }
    }

    #[allow(dead_code)]
    pub fn fill_rect_alpha(&mut self, x: i32, y: i32, w: i32, h: i32, col: Rgb, alpha: u8) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for py in y0..y1 {
            for px in x0..x1 {
                self.blend_pixel(px, py, col, alpha);
            }
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: Rgb) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.fill_rect(x, y, w, 1, col);
        self.fill_rect(x, y + h - 1, w, 1, col);
        self.fill_rect(x, y, 1, h, col);
        self.fill_rect(x + w - 1, y, 1, h, col);
    }

    /// Anti-aliased filled rounded rectangle with optional 1px border.
    pub fn fill_round_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        radius: i32,
        fill: Rgb,
        border: Option<Rgb>,
    ) {
        if w <= 0 || h <= 0 {
            return;
        }
        let r = radius.min(w / 2).min(h / 2).max(0);
        if r <= 1 {
            self.fill_rect(x, y, w, h, fill);
            if let Some(bc) = border {
                self.stroke_rect(x, y, w, h, bc);
            }
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        let rf = r as f32;
        let left_c = (x + r) as f32 - 0.5;
        let right_c = (x + w - r) as f32 - 0.5;
        let top_c = (y + r) as f32 - 0.5;
        let bot_c = (y + h - r) as f32 - 0.5;

        for py in y0..y1 {
            let fy = py as f32;
            let dy = if fy < top_c {
                top_c - fy
            } else if fy > bot_c {
                fy - bot_c
            } else {
                0.0
            };
            for px in x0..x1 {
                let fx = px as f32;
                let dx = if fx < left_c {
                    left_c - fx
                } else if fx > right_c {
                    fx - right_c
                } else {
                    0.0
                };
                if dx == 0.0 && dy == 0.0 {
                    let is_edge = px == x || px == x + w - 1 || py == y || py == y + h - 1;
                    let col = if is_edge { border.unwrap_or(fill) } else { fill };
                    self.blend_pixel(px, py, col, 255);
                    continue;
                }
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (rf - dist + 0.5).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                if let Some(bc) = border {
                    let inner_cov = ((rf - 1.0) - dist + 0.5).clamp(0.0, 1.0);
                    if inner_cov >= 1.0 {
                        self.blend_pixel(px, py, fill, 255);
                    } else if inner_cov > 0.0 {
                        let mixed = bc.blend(fill, inner_cov as f64);
                        self.blend_pixel(px, py, mixed, (cov * 255.0) as u8);
                    } else {
                        self.blend_pixel(px, py, bc, (cov * 255.0) as u8);
                    }
                } else {
                    self.blend_pixel(px, py, fill, (cov * 255.0) as u8);
                }
            }
        }
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, col: Rgb) {
        let x0 = ((cx - radius - 1.0).floor() as i32).max(0);
        let x1 = ((cx + radius + 1.0).ceil() as i32).min(self.width - 1);
        let y0 = ((cy - radius - 1.0).floor() as i32).max(0);
        let y1 = ((cy + radius + 1.0).ceil() as i32).min(self.height - 1);
        for py in y0..=y1 {
            let dy = py as f32 - cy;
            for px in x0..=x1 {
                let dx = px as f32 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (radius - dist + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel(px, py, col, (cov * 255.0) as u8);
                }
            }
        }
    }

    /// Wu-style anti-aliased line segment (with optional dashed cadence).
    pub fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, col: Rgb, thickness: f32, dashed: bool) {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist < 0.5 {
            self.fill_circle(x0, y0, (thickness * 0.5).max(0.6), col);
            return;
        }
        let steps = (dist * 1.5).ceil() as i32;
        let rad = (thickness * 0.5).max(0.6);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            if dashed && (((t * dist) as i32 / 5) % 2 == 1) {
                continue;
            }
            let px = x0 + dx * t;
            let py = y0 + dy * t;
            if rad <= 0.85 {
                self.blend_pixel(px.round() as i32, py.round() as i32, col, 235);
            } else {
                self.fill_circle(px, py, rad, col);
            }
        }
    }

    pub fn blit_rgb_buffer(&mut self, dst_x: i32, dst_y: i32, src: &RgbBuffer) {
        let sw = src.width as i32;
        let sh = src.height as i32;
        let cw = self.width;
        let ch = self.height;
        let stride = cw as usize;
        let buf = self.pixels_mut();
        for sy in 0..sh {
            let dy = dst_y + sy;
            if dy < 0 || dy >= ch {
                continue;
            }
            let dst_row = (dy as usize) * stride;
            let src_row = (sy as usize) * (sw as usize) * 3;
            for sx in 0..sw {
                let dx = dst_x + sx;
                if dx < 0 || dx >= cw {
                    continue;
                }
                let so = src_row + (sx as usize) * 3;
                let r = src.data[so] as u32;
                let g = src.data[so + 1] as u32;
                let b = src.data[so + 2] as u32;
                buf[dst_row + dx as usize] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
            }
        }
    }

    pub fn measure_text(&self, text: &str, font: HFONT) -> (i32, i32) {
        if self.mem_dc.is_null() || text.is_empty() {
            return (0, 0);
        }
        let w = to_wide(text);
        let len = w.len().saturating_sub(1) as i32;
        unsafe {
            let old = SelectObject(self.mem_dc, font as HGDIOBJ);
            let mut sz = windows_sys::Win32::Foundation::SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(self.mem_dc, w.as_ptr(), len, &mut sz);
            SelectObject(self.mem_dc, old);
            (sz.cx, sz.cy)
        }
    }

    pub fn measure_wrapped_height(&self, text: &str, font: HFONT, max_w: i32) -> i32 {
        if self.mem_dc.is_null() || text.is_empty() || max_w <= 4 {
            return 0;
        }
        let w = to_wide(text);
        let len = w.len().saturating_sub(1) as i32;
        let mut rc = RECT { left: 0, top: 0, right: max_w, bottom: 0 };
        unsafe {
            let old = SelectObject(self.mem_dc, font as HGDIOBJ);
            DrawTextW(
                self.mem_dc,
                w.as_ptr(),
                len,
                &mut rc,
                DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
            );
            SelectObject(self.mem_dc, old);
        }
        rc.bottom - rc.top
    }

    pub fn draw_text_single(&self, x: i32, y: i32, w: i32, h: i32, text: &str, font: HFONT, col: Rgb, align_right: bool) {
        if self.mem_dc.is_null() || text.is_empty() || w <= 0 || h <= 0 {
            return;
        }
        let wide = to_wide(text);
        let len = wide.len().saturating_sub(1) as i32;
        let mut rc = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        let flags = (if align_right { DT_RIGHT } else { DT_LEFT })
            | DT_VCENTER
            | DT_SINGLELINE
            | DT_END_ELLIPSIS
            | DT_NOPREFIX;
        unsafe {
            let old = SelectObject(self.mem_dc, font as HGDIOBJ);
            SetTextColor(self.mem_dc, col.to_colorref());
            DrawTextW(self.mem_dc, wide.as_ptr(), len, &mut rc, flags);
            SelectObject(self.mem_dc, old);
        }
    }

    pub fn draw_text_wrapped(&self, x: i32, y: i32, w: i32, h: i32, text: &str, font: HFONT, col: Rgb) {
        if self.mem_dc.is_null() || text.is_empty() || w <= 0 || h <= 0 {
            return;
        }
        let wide = to_wide(text);
        let len = wide.len().saturating_sub(1) as i32;
        let mut rc = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        unsafe {
            let old = SelectObject(self.mem_dc, font as HGDIOBJ);
            SetTextColor(self.mem_dc, col.to_colorref());
            DrawTextW(
                self.mem_dc,
                wide.as_ptr(),
                len,
                &mut rc,
                DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
            );
            SelectObject(self.mem_dc, old);
        }
    }

    pub fn present_to(&self, target_dc: HDC) {
        if self.mem_dc.is_null() || target_dc.is_null() || self.width <= 0 || self.height <= 0 {
            return;
        }
        unsafe {
            BitBlt(target_dc, 0, 0, self.width, self.height, self.mem_dc, 0, 0, SRCCOPY);
        }
    }

    /// Snapshot current DIBSection pixels as packed RGB bytes (for `--self-test-capture` verification).
    pub fn copy_rgb_bytes(&self) -> Vec<u8> {
        if self.bits.is_null() || self.width <= 0 || self.height <= 0 {
            return Vec::new();
        }
        let n = (self.width as usize) * (self.height as usize);
        let src = unsafe { std::slice::from_raw_parts(self.bits, n) };
        let mut out = Vec::with_capacity(n * 3);
        for &px in src {
            out.push(((px >> 16) & 0xFF) as u8);
            out.push(((px >> 8) & 0xFF) as u8);
            out.push((px & 0xFF) as u8);
        }
        out
    }
}

impl Drop for DibCanvas {
    fn drop(&mut self) {
        self.release();
    }
}
