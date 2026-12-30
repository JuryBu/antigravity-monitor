//! Memory-bounded wallpaper engine: 4 procedural presets + safe local image loader
//! (EXIF orientation, reparse/UNC/reserved-name/pixel-bomb guards, <=1280px cap,
//! separable integer box blur, 3 blend modes, dominant accent extractor, instant collapse drop).
//! 1:1 port of `ui/wallpaper.py`.

use crate::themes::{Rgb, ThemePalette};
use image::{imageops::FilterType, ImageDecoder, ImageReader};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Component, Path};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub const WALLPAPER_PRESETS: &[(&str, &str, &str)] = &[
    ("summer_sky", "夏空微云", "#5BA8E6"),
    ("starlight_aurora", "星夜极光", "#38D9B8"),
    ("sakura_wash", "樱吹淡彩", "#F29BC0"),
    ("atelier_grid", "静谧画室", "#8CA8D4"),
];

const MAX_WALLPAPER_FILE_BYTES: u64 = 30 * 1024 * 1024;
const MAX_IMAGE_EDGE_PX: u32 = 12_000;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;
const MAX_SOURCE_DIM: u32 = 960;
const MAX_RENDER_DIM: u32 = 1600;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const STAMP_CACHE_TTL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct RgbBuffer {
    pub width: u32,
    pub height: u32,
    /// Packed RGB bytes (len = width * height * 3).
    pub data: Vec<u8>,
}

impl RgbBuffer {
    pub fn new(width: u32, height: u32, fill: Rgb) -> Self {
        let len = (width as usize).saturating_mul(height as usize).saturating_mul(3);
        let mut data = vec![0u8; len];
        for px in data.chunks_exact_mut(3) {
            px[0] = fill.r;
            px[1] = fill.g;
            px[2] = fill.b;
        }
        Self { width, height, data }
    }
}

fn is_win_reserved_name(base: &str) -> bool {
    let low = base.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// Zero-I/O lexical check rejecting UNC, device prefixes, NTFS ADS streams, and reserved names.
pub fn is_safe_local_path_lexical(raw_path: &str) -> Result<(), &'static str> {
    let text = raw_path.trim();
    if text.is_empty() {
        return Err("未选择文件路径");
    }
    if text.contains('\0') {
        return Err("路径含非法字符");
    }
    if text.starts_with("\\\\") || text.starts_with("//") || text.starts_with("\\.") || text.starts_with("\\?") {
        return Err("不支持网络共享或设备路径");
    }
    let p = Path::new(text);
    for comp in p.components() {
        if let Component::Normal(os) = comp {
            let s = os.to_string_lossy();
            // Block NTFS Alternate Data Streams (e.g. `CON:stream.png` or `file.png:zone`)
            if s.contains(':') {
                return Err("不支持含冒号的设备流或 ADS 路径");
            }
            let base = s.split('.').next().unwrap_or("");
            if is_win_reserved_name(base) {
                return Err("不支持系统保留设备名");
            }
        }
    }
    Ok(())
}

/// Safe local path check for non-wallpaper files (e.g. JSON preset import/export or archive dir).
pub fn is_safe_local_io_path(raw_path: &str, must_exist: bool) -> Result<(), &'static str> {
    is_safe_local_path_lexical(raw_path)?;
    let p = Path::new(raw_path.trim());
    match fs::symlink_metadata(p) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err("不支持符号链接路径");
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err("不支持符号链接或重解析点");
                }
            }
            let canon = fs::canonicalize(p).map_err(|_| "无法解析本地真实路径")?;
            let canon_s = canon.to_string_lossy();
            let stripped = canon_s.strip_prefix(r"\\?\").unwrap_or(&canon_s);
            if stripped.starts_with("UNC\\") || stripped.starts_with("\\\\") || stripped.starts_with("//") {
                return Err("不支持网络共享路径（UNC）");
            }
            Ok(())
        }
        Err(_) => {
            if must_exist {
                return Err("找不到目标文件或目录");
            }
            // Validate existing nearest parent directory is local and not a reparse point
            let mut cur = p.parent();
            while let Some(dir) = cur {
                if let Ok(meta) = fs::symlink_metadata(dir) {
                    if meta.file_type().is_symlink() {
                        return Err("父目录不支持符号链接");
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            return Err("父目录不支持重解析点");
                        }
                    }
                    let canon = fs::canonicalize(dir).map_err(|_| "无法解析父目录真实路径")?;
                    let canon_s = canon.to_string_lossy();
                    let stripped = canon_s.strip_prefix(r"\\?\").unwrap_or(&canon_s);
                    if stripped.starts_with("UNC\\") || stripped.starts_with("\\\\") || stripped.starts_with("//") {
                        return Err("不支持网络共享路径（UNC）");
                    }
                    break;
                }
                cur = dir.parent();
            }
            Ok(())
        }
    }
}

fn validate_wallpaper_path_and_stamp(raw_path: &str) -> Result<(u64, u128), &'static str> {
    let text = raw_path.trim();
    if text.is_empty() {
        return Err("未选择壁纸文件");
    }
    is_safe_local_path_lexical(text)?;
    let p = Path::new(text);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp") {
        return Err("仅支持 PNG / JPG / WEBP / BMP 图片");
    }
    let meta = fs::symlink_metadata(p).map_err(|_| "找不到该壁纸文件")?;
    if meta.file_type().is_symlink() {
        return Err("不支持符号链接作为壁纸路径");
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err("不支持符号链接或重解析点");
        }
    }
    if !meta.is_file() {
        return Err("目标不是有效图片文件");
    }
    if meta.len() == 0 {
        return Err("图片文件为空");
    }
    if meta.len() > MAX_WALLPAPER_FILE_BYTES {
        return Err("图片超过 30MB 上限");
    }
    let canon = fs::canonicalize(p).map_err(|_| "无法解析图片真实路径")?;
    let canon_s = canon.to_string_lossy();
    let stripped = canon_s.strip_prefix(r"\\?\").unwrap_or(&canon_s);
    if stripped.starts_with("UNC\\") || stripped.starts_with("\\\\") || stripped.starts_with("//") {
        return Err("不支持网络共享路径（UNC）");
    }
    let mt = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok((meta.len(), mt))
}

pub fn is_safe_wallpaper_path(raw_path: &str) -> Result<(), &'static str> {
    validate_wallpaper_path_and_stamp(raw_path).map(|_| ())
}

/// Fast 3-pass separable integer box blur (approximates Gaussian blur with zero f32 heap blowup).
pub fn fast_blur_rgb(buf: &mut RgbBuffer, radius: u32) {
    if radius == 0 || buf.width < 2 || buf.height < 2 {
        return;
    }
    let r = radius.min(28) as i32;
    let w = buf.width as i32;
    let h = buf.height as i32;
    let mut tmp = vec![0u8; buf.data.len()];
    let div = (2 * r + 1) as i32;

    for _pass in 0..3 {
        // Horizontal pass: buf -> tmp
        for y in 0..h {
            let row = (y * w * 3) as usize;
            let mut sr = 0i32;
            let mut sg = 0i32;
            let mut sb = 0i32;
            for k in -r..=r {
                let cx = k.clamp(0, w - 1) as usize * 3;
                sr += buf.data[row + cx] as i32;
                sg += buf.data[row + cx + 1] as i32;
                sb += buf.data[row + cx + 2] as i32;
            }
            for x in 0..w {
                let dst = row + (x as usize) * 3;
                tmp[dst] = (sr / div).clamp(0, 255) as u8;
                tmp[dst + 1] = (sg / div).clamp(0, 255) as u8;
                tmp[dst + 2] = (sb / div).clamp(0, 255) as u8;
                let add_x = (x + r + 1).clamp(0, w - 1) as usize * 3;
                let rem_x = (x - r).clamp(0, w - 1) as usize * 3;
                sr += buf.data[row + add_x] as i32 - buf.data[row + rem_x] as i32;
                sg += buf.data[row + add_x + 1] as i32 - buf.data[row + rem_x + 1] as i32;
                sb += buf.data[row + add_x + 2] as i32 - buf.data[row + rem_x + 2] as i32;
            }
        }
        // Vertical pass: tmp -> buf
        let stride = (w * 3) as usize;
        for x in 0..w {
            let col = (x as usize) * 3;
            let mut sr = 0i32;
            let mut sg = 0i32;
            let mut sb = 0i32;
            for k in -r..=r {
                let cy = k.clamp(0, h - 1) as usize * stride + col;
                sr += tmp[cy] as i32;
                sg += tmp[cy + 1] as i32;
                sb += tmp[cy + 2] as i32;
            }
            for y in 0..h {
                let dst = (y as usize) * stride + col;
                buf.data[dst] = (sr / div).clamp(0, 255) as u8;
                buf.data[dst + 1] = (sg / div).clamp(0, 255) as u8;
                buf.data[dst + 2] = (sb / div).clamp(0, 255) as u8;
                let add_y = (y + r + 1).clamp(0, h - 1) as usize * stride + col;
                let rem_y = (y - r).clamp(0, h - 1) as usize * stride + col;
                sr += tmp[add_y] as i32 - tmp[rem_y] as i32;
                sg += tmp[add_y + 1] as i32 - tmp[rem_y + 1] as i32;
                sb += tmp[add_y + 2] as i32 - tmp[rem_y + 2] as i32;
            }
        }
    }
}

fn blend_soft_ellipse(buf: &mut RgbBuffer, cx: f32, cy: f32, rx: f32, ry: f32, col: Rgb, alpha: u8) {
    if rx <= 1.0 || ry <= 1.0 || alpha == 0 {
        return;
    }
    let w = buf.width as i32;
    let h = buf.height as i32;
    let x0 = ((cx - rx * 1.4).floor() as i32).max(0);
    let x1 = ((cx + rx * 1.4).ceil() as i32).min(w - 1);
    let y0 = ((cy - ry * 1.4).floor() as i32).max(0);
    let y1 = ((cy + ry * 1.4).ceil() as i32).min(h - 1);
    let a_max = (alpha as f32) / 255.0;
    for y in y0..=y1 {
        let dy = ((y as f32) - cy) / ry;
        let dy2 = dy * dy;
        if dy2 > 1.96 {
            continue;
        }
        let row = (y as usize) * (buf.width as usize) * 3;
        for x in x0..=x1 {
            let dx = ((x as f32) - cx) / rx;
            let d2 = dx * dx + dy2;
            if d2 >= 1.96 {
                continue;
            }
            let falloff = (1.0 - d2 / 1.96).powf(1.6) * a_max;
            let idx = row + (x as usize) * 3;
            buf.data[idx] = ((buf.data[idx] as f32) * (1.0 - falloff) + (col.r as f32) * falloff) as u8;
            buf.data[idx + 1] =
                ((buf.data[idx + 1] as f32) * (1.0 - falloff) + (col.g as f32) * falloff) as u8;
            buf.data[idx + 2] =
                ((buf.data[idx + 2] as f32) * (1.0 - falloff) + (col.b as f32) * falloff) as u8;
        }
    }
}

pub fn generate_procedural_preset(preset: &str, width: u32, height: u32, light_theme: bool) -> RgbBuffer {
    let w = width.clamp(64, MAX_RENDER_DIM);
    let h = height.clamp(48, MAX_RENDER_DIM);
    let mut buf = RgbBuffer::new(w, h, Rgb::new(20, 28, 44));
    let wf = w as f32;
    let hf = h as f32;

    let fill_vgrad3 = |b: &mut RgbBuffer, top: Rgb, mid: Rgb, bot: Rgb, split: f64| {
        for y in 0..b.height {
            let t = (y as f64) / ((b.height.saturating_sub(1)).max(1) as f64);
            let c = if t < split {
                top.blend(mid, t / split)
            } else {
                mid.blend(bot, (t - split) / (1.0 - split))
            };
            let row = (y as usize) * (b.width as usize) * 3;
            for x in 0..(b.width as usize) {
                b.data[row + x * 3] = c.r;
                b.data[row + x * 3 + 1] = c.g;
                b.data[row + x * 3 + 2] = c.b;
            }
        }
    };

    match preset {
        "summer_sky" => {
            let top = if light_theme { Rgb::new(76, 152, 232) } else { Rgb::new(28, 72, 134) };
            let mid = if light_theme { Rgb::new(158, 206, 248) } else { Rgb::new(68, 118, 178) };
            let bot = if light_theme { Rgb::new(248, 214, 208) } else { Rgb::new(152, 108, 128) };
            fill_vgrad3(&mut buf, top, mid, bot, 0.62);
            blend_soft_ellipse(&mut buf, wf * 0.81, hf * 0.26, wf * 0.28, hf * 0.42, Rgb::new(255, 228, 206), if light_theme { 115 } else { 78 });
            blend_soft_ellipse(&mut buf, wf * 0.19, hf * 0.35, wf * 0.27, hf * 0.28, Rgb::new(230, 244, 255), if light_theme { 110 } else { 64 });
            for &(cx, cy, rx, ry, al, ad) in &[
                (0.16_f32, 0.66_f32, 0.25_f32, 0.19_f32, 145u8, 84u8),
                (0.36, 0.56, 0.27, 0.21, 165, 96),
                (0.62, 0.50, 0.30, 0.22, 170, 98),
                (0.84, 0.62, 0.26, 0.19, 150, 86),
            ] {
                blend_soft_ellipse(&mut buf, wf * cx, hf * cy, wf * rx, hf * ry, Rgb::new(255, 250, 248), if light_theme { al } else { ad });
            }
            for &(cx, cy, rx, ry, al, ad) in &[
                (0.24_f32, 0.54_f32, 0.14_f32, 0.11_f32, 130u8, 68u8),
                (0.52, 0.45, 0.16, 0.12, 145, 76),
                (0.76, 0.52, 0.15, 0.11, 135, 70),
            ] {
                blend_soft_ellipse(&mut buf, wf * cx, hf * cy, wf * rx, hf * ry, Rgb::new(255, 253, 252), if light_theme { al } else { ad });
            }
        }
        "starlight_aurora" => {
            let top = if !light_theme { Rgb::new(14, 24, 46) } else { Rgb::new(188, 214, 242) };
            let bot = if !light_theme { Rgb::new(24, 42, 68) } else { Rgb::new(228, 242, 248) };
            fill_vgrad3(&mut buf, top, top.blend(bot, 0.5), bot, 0.5);
            for i in 0..=24 {
                let frac = (i as f32) / 24.0;
                let x = frac * wf;
                let y1 = hf * (0.34 + 0.14 * (frac * std::f32::consts::PI * 2.1 + 0.5).sin());
                let y2 = hf * (0.56 + 0.12 * (frac * std::f32::consts::PI * 1.8).cos());
                blend_soft_ellipse(&mut buf, x, y1, wf * 0.08, (hf * 0.14).max(12.0), Rgb::new(52, 211, 153), if !light_theme { 44 } else { 34 });
                blend_soft_ellipse(&mut buf, x, y2, wf * 0.08, (hf * 0.12).max(10.0), Rgb::new(96, 213, 250), if !light_theme { 40 } else { 30 });
            }
            let sa = if !light_theme { 0.78_f32 } else { 0.48_f32 };
            for idx in 0..32usize {
                let sx = ((((idx * 97 + 23) % 100) as f32) / 100.0 * wf) as i32;
                let sy = ((((idx * 53 + 11) % 85) as f32) / 100.0 * hf) as i32;
                let rad = if idx % 3 == 0 { 2i32 } else { 1i32 };
                for dy in -rad..=rad {
                    for dx in -rad..=rad {
                        if dx * dx + dy * dy <= rad * rad {
                            let px = sx + dx;
                            let py = sy + dy;
                            if px >= 0 && py >= 0 && px < w as i32 && py < h as i32 {
                                let off = (py as usize * w as usize + px as usize) * 3;
                                buf.data[off] = ((buf.data[off] as f32) * (1.0 - sa) + 245.0 * sa) as u8;
                                buf.data[off + 1] = ((buf.data[off + 1] as f32) * (1.0 - sa) + 250.0 * sa) as u8;
                                buf.data[off + 2] = ((buf.data[off + 2] as f32) * (1.0 - sa) + 255.0 * sa) as u8;
                            }
                        }
                    }
                }
            }
        }
        "sakura_wash" => {
            let top = if light_theme { Rgb::new(248, 224, 232) } else { Rgb::new(46, 30, 52) };
            let mid = if light_theme { Rgb::new(252, 240, 242) } else { Rgb::new(78, 46, 74) };
            let bot = if light_theme { Rgb::new(232, 236, 250) } else { Rgb::new(42, 34, 58) };
            fill_vgrad3(&mut buf, top, mid, bot, 0.55);
            blend_soft_ellipse(&mut buf, wf * 0.78, hf * 0.28, wf * 0.36, hf * 0.45, Rgb::new(246, 178, 206), if light_theme { 130 } else { 105 });
            blend_soft_ellipse(&mut buf, wf * 0.24, hf * 0.54, wf * 0.32, hf * 0.46, Rgb::new(192, 178, 238), if light_theme { 100 } else { 78 });
            blend_soft_ellipse(&mut buf, wf * 0.30, hf * 0.50, wf * 0.25, hf * 0.40, Rgb::new(255, 214, 226), if light_theme { 115 } else { 75 });
            for idx in 0..16usize {
                let bx = (((idx * 67 + 19) % 92 + 4) as f32) / 100.0 * wf;
                let by_pct = if idx < 9 { (idx * 19 + 7) % 28 + 4 } else { (idx * 41 + 13) % 76 + 12 };
                let by = (by_pct as f32) / 100.0 * hf;
                let rad = (wf.min(hf) * (0.032 + ((idx % 4) as f32) * 0.016)).clamp(5.0, 26.0);
                let col = if idx % 2 == 0 { Rgb::new(255, 218, 232) } else { Rgb::new(255, 240, 226) };
                let a = if idx % 2 == 0 { if light_theme { 96 } else { 82 } } else if light_theme { 84 } else { 68 };
                blend_soft_ellipse(&mut buf, bx, by, rad, rad, col, a);
            }
        }
        _ => {
            // atelier_grid
            let top = if light_theme { Rgb::new(238, 243, 250) } else { Rgb::new(21, 29, 44) };
            let bot = if light_theme { Rgb::new(247, 245, 242) } else { Rgb::new(30, 38, 54) };
            fill_vgrad3(&mut buf, top, top.blend(bot, 0.5), bot, 0.5);
            blend_soft_ellipse(&mut buf, wf * 0.85, hf * 0.25, wf * 0.28, hf * 0.50, Rgb::new(110, 178, 240), if light_theme { 88 } else { 65 });
            blend_soft_ellipse(&mut buf, wf * 0.15, hf * 0.80, wf * 0.27, hf * 0.38, Rgb::new(244, 172, 148), if light_theme { 72 } else { 48 });
            let lc = if light_theme { Rgb::new(100, 122, 152) } else { Rgb::new(148, 176, 212) };
            let la = if light_theme { 34.0_f32 / 255.0 } else { 26.0_f32 / 255.0 };
            for x in (28..w).step_by(28) {
                for y in 0..h {
                    let off = (y as usize * w as usize + x as usize) * 3;
                    buf.data[off] = ((buf.data[off] as f32) * (1.0 - la) + (lc.r as f32) * la) as u8;
                    buf.data[off + 1] = ((buf.data[off + 1] as f32) * (1.0 - la) + (lc.g as f32) * la) as u8;
                    buf.data[off + 2] = ((buf.data[off + 2] as f32) * (1.0 - la) + (lc.b as f32) * la) as u8;
                }
            }
            for y in (28..h).step_by(28) {
                let row = y as usize * w as usize * 3;
                for x in 0..w as usize {
                    let off = row + x * 3;
                    buf.data[off] = ((buf.data[off] as f32) * (1.0 - la) + (lc.r as f32) * la) as u8;
                    buf.data[off + 1] = ((buf.data[off + 1] as f32) * (1.0 - la) + (lc.g as f32) * la) as u8;
                    buf.data[off + 2] = ((buf.data[off + 2] as f32) * (1.0 - la) + (lc.b as f32) * la) as u8;
                }
            }
        }
    }
    buf
}

fn cover_crop_rgb(src: &RgbBuffer, target_w: u32, target_h: u32, anchor: &str) -> RgbBuffer {
    let tw = target_w.clamp(16, MAX_RENDER_DIM);
    let th = target_h.clamp(16, MAX_RENDER_DIM);
    let needed = (src.width as usize)
        .saturating_mul(src.height as usize)
        .saturating_mul(3);
    if src.width == 0 || src.height == 0 || src.data.len() < needed {
        return RgbBuffer::new(tw, th, Rgb::new(0, 0, 0));
    }
    if src.width == tw && src.height == th {
        return src.clone();
    }
    let scale = (tw as f64 / src.width.max(1) as f64).max(th as f64 / src.height.max(1) as f64);
    let nw = ((src.width as f64 * scale).round() as u32).max(tw);
    let nh = ((src.height as f64 * scale).round() as u32).max(th);
    let left = (nw - tw) / 2;
    let extra_h = nh - th;
    let top = match anchor {
        "top" => 0,
        "bottom" => extra_h,
        _ => extra_h / 2,
    }
    .min(extra_h);

    let mut out = RgbBuffer::new(tw, th, Rgb::new(0, 0, 0));
    let sx_ratio = (src.width as f64) / (nw as f64);
    let sy_ratio = (src.height as f64) / (nh as f64);
    let sw = src.width as usize;
    let sh = src.height as usize;

    // Fast bilinear resize + cover crop directly into target dimensions (zero full-size intermediate allocation)
    for y in 0..th {
        let fy = ((y + top) as f64 + 0.5) * sy_ratio - 0.5;
        let y0 = (fy.floor() as isize).clamp(0, sh as isize - 1) as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (fy - y0 as f64).clamp(0.0, 1.0);
        let row_dst = (y as usize) * (tw as usize) * 3;
        for x in 0..tw {
            let fx = ((x + left) as f64 + 0.5) * sx_ratio - 0.5;
            let x0 = (fx.floor() as isize).clamp(0, sw as isize - 1) as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = (fx - x0 as f64).clamp(0.0, 1.0);
            let i00 = (y0 * sw + x0) * 3;
            let i10 = (y0 * sw + x1) * 3;
            let i01 = (y1 * sw + x0) * 3;
            let i11 = (y1 * sw + x1) * 3;
            let dst = row_dst + (x as usize) * 3;
            for c in 0..3 {
                let top_v = src.data[i00 + c] as f64 * (1.0 - wx) + src.data[i10 + c] as f64 * wx;
                let bot_v = src.data[i01 + c] as f64 * (1.0 - wx) + src.data[i11 + c] as f64 * wx;
                out.data[dst + c] = (top_v * (1.0 - wy) + bot_v * wy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

pub fn extract_dominant_accent(buf: &RgbBuffer) -> String {
    if buf.width == 0 || buf.height == 0 {
        return String::new();
    }
    let step_x = (buf.width / 72).max(1) as usize;
    let step_y = (buf.height / 72).max(1) as usize;
    let mut buckets: [Vec<(u8, u8, u8, f64)>; 18] = Default::default();
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut cnt = 0u64;

    for y in (0..buf.height as usize).step_by(step_y) {
        let row = y * buf.width as usize * 3;
        for x in (0..buf.width as usize).step_by(step_x) {
            let r = buf.data[row + x * 3];
            let g = buf.data[row + x * 3 + 1];
            let b = buf.data[row + x * 3 + 2];
            sum_r += r as u64;
            sum_g += g as u64;
            sum_b += b as u64;
            cnt += 1;
            let (rf, gf, bf) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
            let mx = rf.max(gf).max(bf);
            let mn = rf.min(gf).min(bf);
            let diff = mx - mn;
            if mx < 0.20 || mn > 0.92 || diff < 0.10 {
                continue;
            }
            let sat = diff / mx;
            if sat < 0.18 {
                continue;
            }
            let mut hue = if (mx - rf).abs() < 1e-9 {
                (gf - bf) / diff
            } else if (mx - gf).abs() < 1e-9 {
                (bf - rf) / diff + 2.0
            } else {
                (rf - gf) / diff + 4.0
            };
            while hue < 0.0 {
                hue += 6.0;
            }
            let b_idx = (((hue / 6.0) * 18.0) as usize) % 18;
            let weight = sat * (0.5 + 0.5 * mx);
            buckets[b_idx].push((r, g, b, weight));
        }
    }

    let best = buckets
        .iter()
        .filter(|b| !b.is_empty())
        .max_by(|a, b| {
            let wa: f64 = a.iter().map(|i| i.3).sum();
            let wb: f64 = b.iter().map(|i| i.3).sum();
            wa.partial_cmp(&wb).unwrap_or(std::cmp::Ordering::Equal)
        });

    if let Some(bkt) = best {
        let tw: f64 = bkt.iter().map(|i| i.3).sum::<f64>().max(1e-6);
        let ar = (bkt.iter().map(|i| i.0 as f64 * i.3).sum::<f64>() / tw).round().clamp(0.0, 255.0) as u8;
        let ag = (bkt.iter().map(|i| i.1 as f64 * i.3).sum::<f64>() / tw).round().clamp(0.0, 255.0) as u8;
        let ab = (bkt.iter().map(|i| i.2 as f64 * i.3).sum::<f64>() / tw).round().clamp(0.0, 255.0) as u8;
        return Rgb::new(ar, ag, ab).to_hex();
    }
    if cnt == 0 {
        return String::new();
    }
    Rgb::new((sum_r / cnt) as u8, (sum_g / cnt) as u8, (sum_b / cnt) as u8).to_hex()
}

pub struct WallpaperManager {
    source_key: Option<String>,
    source_img: Option<RgbBuffer>,
    render_key: Option<String>,
    render_img: Option<RgbBuffer>,
    accent_cache: HashMap<String, String>,
    stamp_cache: HashMap<String, (Instant, Result<(u64, u128), &'static str>)>,
    /// Keep bounded <=960px decoded source image alive across interactive slider/theme tweaks (e.g. Appearance studio).
    pub retain_source: bool,
    pub last_error: String,
}

impl Default for WallpaperManager {
    fn default() -> Self {
        Self {
            source_key: None,
            source_img: None,
            render_key: None,
            render_img: None,
            accent_cache: HashMap::new(),
            stamp_cache: HashMap::new(),
            retain_source: false,
            last_error: String::new(),
        }
    }
}

impl WallpaperManager {
    /// Release all source & rendered pixel buffers immediately (called when collapsing panel to keep RSS <= 12MB).
    pub fn release_pixel_buffers(&mut self) {
        self.source_key = None;
        self.source_img = None;
        self.render_key = None;
        self.render_img = None;
    }

    pub fn clear_all(&mut self) {
        self.release_pixel_buffers();
        self.accent_cache.clear();
        self.stamp_cache.clear();
        self.last_error.clear();
    }

    /// Cached safe validation + `(len, mtime_ns)` stamp. Never invokes `fs::metadata` before lexical/reparse safety!
    fn safe_file_stamp_cached(&mut self, path: &str) -> Result<(u64, u128), &'static str> {
        let trimmed = path.trim();
        is_safe_local_path_lexical(trimmed)?;
        let now = Instant::now();
        if let Some((ts, res)) = self.stamp_cache.get(trimmed) {
            if now.duration_since(*ts) < STAMP_CACHE_TTL {
                return *res;
            }
        }
        let res = validate_wallpaper_path_and_stamp(trimmed);
        if self.stamp_cache.len() > 16 {
            self.stamp_cache.clear();
        }
        self.stamp_cache.insert(trimmed.to_string(), (now, res));
        res
    }

    fn load_source(
        &mut self,
        source: &str,
        preset: &str,
        file_path: &str,
        w: u32,
        h: u32,
        light_theme: bool,
    ) -> Option<RgbBuffer> {
        self.last_error.clear();
        match source {
            "none" => None,
            "preset" => {
                let p_key = if WALLPAPER_PRESETS.iter().any(|&(k, _, _)| k == preset) {
                    preset
                } else {
                    "summer_sky"
                };
                let key = format!("preset:{p_key}:{w}:{h}:{light_theme}");
                if self.source_key.as_deref() == Some(&key) {
                    if let Some(ref img) = self.source_img {
                        return Some(img.clone());
                    }
                }
                let img = generate_procedural_preset(p_key, w, h, light_theme);
                if self.retain_source {
                    self.source_key = Some(key);
                    self.source_img = Some(img.clone());
                } else {
                    self.source_key = None;
                    self.source_img = None;
                }
                Some(img)
            }
            "file" => {
                let (sz, mt) = match self.safe_file_stamp_cached(file_path) {
                    Ok(st) => st,
                    Err(err) => {
                        self.last_error = err.to_string();
                        return None;
                    }
                };
                let trimmed = file_path.trim();
                let key = format!("file:{trimmed}:{sz}:{mt}");
                if self.source_key.as_deref() == Some(&key) {
                    if let Some(ref img) = self.source_img {
                        return Some(img.clone());
                    }
                }
                // Single File::open handle -> decoder -> dimensions check BEFORE decoding (zero TOCTOU).
                let file = match File::open(trimmed) {
                    Ok(f) => f,
                    Err(_) => {
                        self.last_error = "无法打开壁纸文件，已回退默认背景".to_string();
                        return None;
                    }
                };
                let mut decoder = match ImageReader::new(BufReader::new(file))
                    .with_guessed_format()
                    .ok()
                    .and_then(|r| r.into_decoder().ok())
                {
                    Some(d) => d,
                    None => {
                        self.last_error = "图片解析失败，已回退默认背景".to_string();
                        return None;
                    }
                };
                let (iw, ih) = decoder.dimensions();
                if iw == 0
                    || ih == 0
                    || iw > MAX_IMAGE_EDGE_PX
                    || ih > MAX_IMAGE_EDGE_PX
                    || (iw as u64) * (ih as u64) > MAX_IMAGE_PIXELS
                {
                    self.last_error = "图片分辨率过高（超过 4000 万像素上限），已回退默认背景".to_string();
                    return None;
                }
                let orientation = decoder.orientation().ok();
                let mut dyn_img = match image::DynamicImage::from_decoder(decoder) {
                    Ok(im) => im,
                    Err(_) => {
                        self.last_error = "图片解析失败，已回退默认背景".to_string();
                        return None;
                    }
                };
                // Downsample BEFORE orientation transpose / RGB conversion to cut peak RAM on 4K/8K images
                if dyn_img.width() > MAX_SOURCE_DIM || dyn_img.height() > MAX_SOURCE_DIM {
                    dyn_img = dyn_img.resize(MAX_SOURCE_DIM, MAX_SOURCE_DIM, FilterType::Triangle);
                }
                if let Some(ori) = orientation {
                    dyn_img.apply_orientation(ori);
                }
                let rgb = dyn_img.to_rgb8();
                drop(dyn_img);
                let buf = RgbBuffer {
                    width: rgb.width(),
                    height: rgb.height(),
                    data: rgb.into_raw(),
                };
                if self.retain_source {
                    self.source_key = Some(key);
                    self.source_img = Some(buf.clone());
                } else {
                    // Temporarily cache for the immediately following render_composed() in the same frame
                    self.source_key = Some(key);
                    self.source_img = Some(buf.clone());
                }
                Some(buf)
            }
            _ => None,
        }
    }

    pub fn extract_accent(&mut self, source: &str, preset: &str, file_path: &str, light_theme: bool) -> String {
        match source {
            "none" => String::new(),
            "preset" => {
                for &(k, _, hex) in WALLPAPER_PRESETS {
                    if k == preset {
                        return hex.to_string();
                    }
                }
                "#5BA8E6".to_string()
            }
            "file" => {
                let (sz, mt) = match self.safe_file_stamp_cached(file_path) {
                    Ok(st) => st,
                    Err(err) => {
                        self.last_error = err.to_string();
                        return String::new();
                    }
                };
                let trimmed = file_path.trim();
                let ck = format!("acc:{trimmed}:{sz}:{mt}");
                if let Some(cached) = self.accent_cache.get(&ck) {
                    return cached.clone();
                }
                let Some(img) = self.load_source(source, preset, file_path, 480, 270, light_theme) else {
                    return String::new();
                };
                let acc = extract_dominant_accent(&img);
                // Keep source_img alive if retain_source is set (or for immediate follow-up render_composed in same frame);
                // main panel steady-state drops it right after render_composed finishes!
                if self.accent_cache.len() > 12 {
                    self.accent_cache.clear();
                }
                self.accent_cache.insert(ck, acc.clone());
                acc
            }
            _ => String::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_composed(
        &mut self,
        source: &str,
        preset: &str,
        file_path: &str,
        mode: &str,
        width: u32,
        height: u32,
        blur_radius: i32,
        dim_pct: i32,
        anchor: &str,
        theme: &ThemePalette,
        showcase_window_h: u32,
    ) -> Option<&RgbBuffer> {
        if source == "none" {
            self.release_pixel_buffers();
            self.last_error.clear();
            return None;
        }
        let w = width.clamp(64, MAX_RENDER_DIM);
        let h = height.clamp(48, MAX_RENDER_DIM);
        let stamp_s = if source == "file" {
            match self.safe_file_stamp_cached(file_path) {
                Ok((s, m)) => format!("{s}:{m}"),
                Err(err) => {
                    self.last_error = err.to_string();
                    self.render_key = None;
                    self.render_img = None;
                    return None;
                }
            }
        } else {
            String::new()
        };
        let rkey = format!(
            "{source}|{preset}|{file_path}|{stamp_s}|{mode}|{w}|{h}|{blur_radius}|{dim_pct}|{anchor}|{}|{}|{showcase_window_h}",
            theme.panel_bg.to_hex(),
            theme.is_light
        );
        if self.render_key.as_deref() == Some(&rkey) && self.render_img.is_some() {
            return self.render_img.as_ref();
        }

        // Drop previous render buffer BEFORE allocating new working buffers so peak RAM never doubles
        self.render_key = None;
        self.render_img = None;

        let src = self.load_source(source, preset, file_path, w, h, theme.is_light)?;
        let blur = blur_radius.clamp(0, 16) as u32;
        let dim = dim_pct.clamp(0, 90) as f64;
        let panel_rgb = theme.panel_bg;
        let mut base = cover_crop_rgb(&src, w, h, anchor);
        drop(src);

        match mode {
            "banner" => {
                let eff_blur = ((blur.min(6) as f64) * 0.55).round() as u32;
                if eff_blur > 0 {
                    fast_blur_rgb(&mut base, eff_blur);
                }
                let base_a = (dim / 100.0) * 0.42;
                let fade_start = ((h as f64) * 0.52) as u32;
                for y in 0..h {
                    let a = if y < fade_start {
                        base_a
                    } else {
                        let frac = (y - fade_start) as f64 / (h.saturating_sub(fade_start).saturating_sub(1).max(1) as f64);
                        (base_a + (1.0 - base_a) * frac * frac).clamp(0.0, 1.0)
                    };
                    let row = (y as usize) * (w as usize) * 3;
                    let inv = 1.0 - a;
                    for x in 0..w as usize {
                        let off = row + x * 3;
                        base.data[off] = (base.data[off] as f64 * inv + panel_rgb.r as f64 * a) as u8;
                        base.data[off + 1] = (base.data[off + 1] as f64 * inv + panel_rgb.g as f64 * a) as u8;
                        base.data[off + 2] = (base.data[off + 2] as f64 * inv + panel_rgb.b as f64 * a) as u8;
                    }
                }
            }
            "showcase" => {
                let win_h = showcase_window_h.clamp(48, h.saturating_sub(24).max(48));
                let mut blurred = base.clone();
                fast_blur_rgb(&mut blurred, blur.max(2));
                let ramp = ((w as f64) * 0.055).round().clamp(24.0, 64.0) as u32;
                let top_a = (dim / 100.0) * 0.32;
                let bot_a = dim / 100.0;
                for y in 0..h {
                    let (mix_b, veil_a) = if y <= win_h.saturating_sub(ramp) {
                        (0.0, top_a)
                    } else if y < win_h {
                        let frac = (y - win_h.saturating_sub(ramp)) as f64 / (ramp as f64);
                        (frac, top_a + (bot_a - top_a) * frac)
                    } else {
                        (1.0, bot_a)
                    };
                    let row = (y as usize) * (w as usize) * 3;
                    let inv_v = 1.0 - veil_a;
                    for x in 0..w as usize {
                        let off = row + x * 3;
                        for c in 0..3 {
                            let m = base.data[off + c] as f64 * (1.0 - mix_b)
                                + blurred.data[off + c] as f64 * mix_b;
                            let pr = [panel_rgb.r, panel_rgb.g, panel_rgb.b][c] as f64;
                            base.data[off + c] = (m * inv_v + pr * veil_a).clamp(0.0, 255.0) as u8;
                        }
                    }
                }
            }
            _ => {
                // backdrop
                if blur > 0 {
                    fast_blur_rgb(&mut base, blur);
                }
                let a = (dim / 100.0).clamp(0.0, 1.0);
                let inv = 1.0 - a;
                for px in base.data.chunks_exact_mut(3) {
                    px[0] = (px[0] as f64 * inv + panel_rgb.r as f64 * a) as u8;
                    px[1] = (px[1] as f64 * inv + panel_rgb.g as f64 * a) as u8;
                    px[2] = (px[2] as f64 * inv + panel_rgb.b as f64 * a) as u8;
                }
            }
        }

        // Release raw source_img in steady-state main panel so we never double-hold buffers;
        // keep bounded <=960px source_img only when `retain_source` is enabled (e.g. Appearance studio slider dragging).
        if !self.retain_source {
            self.source_key = None;
            self.source_img = None;
        }
        self.render_key = Some(rkey);
        self.render_img = Some(base);
        self.render_img.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::themes::get_base_theme;

    #[test]
    fn v812_zero_io_lexical_unc_ads_reject_and_retain_source() {
        assert!(is_safe_local_path_lexical(r"\\192.168.1.9\share\wall.png").is_err());
        assert!(is_safe_local_path_lexical(r"//server/share/wall.png").is_err());
        assert!(is_safe_local_path_lexical(r"C:\tmp\wall.png:ads").is_err());
        assert!(is_safe_local_path_lexical(r"C:\tmp\NUL.png").is_err());
        assert!(is_safe_local_path_lexical(r"C:\tmp\valid_wall.png").is_ok());

        let t = get_base_theme("obsidian_dark");
        let mut mgr_normal = WallpaperManager::default();
        assert!(mgr_normal
            .render_composed("preset", "starlight_aurora", "", "banner", 200, 80, 2, 30, "center", &t, 48)
            .is_some());
        assert!(mgr_normal.source_img.is_none(), "main panel releases raw source_img");

        let mut mgr_studio = WallpaperManager::default();
        mgr_studio.retain_source = true;
        assert!(mgr_studio
            .render_composed("preset", "starlight_aurora", "", "banner", 200, 80, 2, 30, "center", &t, 48)
            .is_some());
        assert!(mgr_studio.source_img.is_some(), "appearance studio retains source_img for smooth sliders");
        mgr_studio.clear_all();
        assert!(mgr_studio.source_img.is_none());
    }
}
