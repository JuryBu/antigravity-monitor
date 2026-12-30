"""Safe, memory-bounded Pillow wallpaper renderer, procedural art presets, and accent extractor."""

from __future__ import annotations

import math
import os
import stat
import tkinter as tk
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from ui.themes import blend_hex, is_light_theme, normalize_hex_color

try:
    from PIL import Image, ImageDraw, ImageFilter, ImageOps, ImageTk

    PIL_AVAILABLE = True
except Exception:  # pragma: no cover - Pillow is installed in both Py 3.9 and Py 3.12
    Image = None  # type: ignore[assignment]
    ImageDraw = None  # type: ignore[assignment]
    ImageFilter = None  # type: ignore[assignment]
    ImageOps = None  # type: ignore[assignment]
    ImageTk = None  # type: ignore[assignment]
    PIL_AVAILABLE = False

WALLPAPER_SOURCES: Tuple[Tuple[str, str], ...] = (
    ("none", "纯色无壁纸"),
    ("preset", "内置艺术壁纸"),
    ("file", "本地图片壁纸"),
)

WALLPAPER_PRESETS: Tuple[Tuple[str, str, str], ...] = (
    ("summer_sky", "夏空微云", "#5BA8E6"),
    ("starlight_aurora", "星夜极光", "#38D9B8"),
    ("sakura_wash", "樱吹淡彩", "#F29BC0"),
    ("atelier_grid", "静谧画室", "#8CA8D4"),
)

WALLPAPER_MODES: Tuple[Tuple[str, str], ...] = (
    ("banner", "顶部画幅横幅"),
    ("showcase", "顶窗赏图 + 柔焦底纹"),
    ("backdrop", "全幅柔焦铺底"),
)

WALLPAPER_ANCHORS: Tuple[Tuple[str, str], ...] = (
    ("top", "偏上 · 护人像"),
    ("center", "居中构图"),
    ("bottom", "偏下构图"),
)

VALID_WALLPAPER_SOURCES = tuple(k for k, _ in WALLPAPER_SOURCES)
VALID_WALLPAPER_PRESETS = tuple(k for k, _, _ in WALLPAPER_PRESETS)
VALID_WALLPAPER_MODES = tuple(k for k, _ in WALLPAPER_MODES)
VALID_WALLPAPER_ANCHORS = tuple(k for k, _ in WALLPAPER_ANCHORS)

_ALLOWED_IMAGE_EXTS = frozenset({".png", ".jpg", ".jpeg", ".webp", ".bmp"})
_WIN_RESERVED_NAMES = frozenset(
    {
        "con",
        "prn",
        "aux",
        "nul",
        *(f"com{i}" for i in range(1, 10)),
        *(f"lpt{i}" for i in range(1, 10)),
    }
)
_MAX_WALLPAPER_FILE_BYTES = 30 * 1024 * 1024
_MAX_IMAGE_EDGE_PX = 12000
_MAX_IMAGE_PIXELS = 40_000_000
_MAX_RENDER_DIM = 1280
_FILE_ATTRIBUTE_REPARSE_POINT = 0x0400


def _hex_to_rgb(hex_color: str) -> Tuple[int, int, int]:
    h = (normalize_hex_color(hex_color) or "#151E30").lstrip("#")
    return int(h[0:2], 16), int(h[2:4], 16), int(h[4:6], 16)


def is_safe_wallpaper_path(raw_path: Any) -> Tuple[bool, str]:
    """Validate local wallpaper path against UNC, device, symlink/reparse, oversize, and non-image hazards."""
    if not isinstance(raw_path, str):
        return False, "路径无效"
    text = raw_path.strip()
    if not text:
        return False, "未选择壁纸文件"
    if "\x00" in text:
        return False, "路径含非法字符"
    if text.startswith("\\\\") or text.startswith("//") or text.startswith("\\\\?\\") or text.startswith("\\\\.\\"):
        return False, "不支持网络共享或设备路径"
    if len(text) >= 2 and text[0] == "\\" and text[1] in ("\\", "."):
        return False, "不支持设备路径"
    try:
        p = Path(text)
    except Exception:
        return False, "路径格式无效"
    # Reject Windows reserved device names across all path components (including multi-dot CON.foo.png)
    for part in p.parts:
        clean_part = part.rstrip("\\/").strip()
        if not clean_part:
            continue
        base_seg = clean_part.split(".", 1)[0].strip().lower()
        if base_seg in _WIN_RESERVED_NAMES:
            return False, "不支持系统保留设备名"
    ext = p.suffix.lower()
    if ext not in _ALLOWED_IMAGE_EXTS:
        return False, "仅支持 PNG / JPG / WEBP / BMP 图片"
    # Use lstat BEFORE stat/realpath so symlinks pointing to UNC shares never trigger SMB/NTLM egress
    try:
        lst = os.lstat(text)
    except OSError:
        return False, "找不到该壁纸文件"
    if stat.S_ISLNK(lst.st_mode):
        return False, "不支持符号链接作为壁纸路径"
    if os.name == "nt" and (getattr(lst, "st_file_attributes", 0) & _FILE_ATTRIBUTE_REPARSE_POINT):
        return False, "不支持符号链接或重解析点"
    if not stat.S_ISREG(lst.st_mode):
        return False, "目标不是有效图片文件"
    if lst.st_size <= 0:
        return False, "图片文件为空"
    if lst.st_size > _MAX_WALLPAPER_FILE_BYTES:
        return False, "图片超过 30MB 上限"
    try:
        real_p = os.path.realpath(text)
    except OSError:
        return False, "无法解析图片真实路径"
    if real_p.startswith("\\\\") or real_p.startswith("//"):
        return False, "不支持网络共享路径（UNC）"
    if Path(real_p).suffix.lower() not in _ALLOWED_IMAGE_EXTS:
        return False, "目标真实文件不是受支持的图片格式"
    return True, ""


def _generate_procedural_preset(preset: str, width: int, height: int, light_theme: bool) -> Any:
    """Synthesize crisp zero-asset procedural artwork with Pillow."""
    w = max(64, min(_MAX_RENDER_DIM, int(width)))
    h = max(48, min(_MAX_RENDER_DIM, int(height)))
    img = Image.new("RGBA", (w, h), (20, 28, 44, 255))
    draw = ImageDraw.Draw(img, "RGBA")

    if preset == "summer_sky":
        top = (76, 152, 232) if light_theme else (28, 72, 134)
        mid = (158, 206, 248) if light_theme else (68, 118, 178)
        bot = (248, 214, 208) if light_theme else (152, 108, 128)
        for y in range(h):
            t = y / max(1, h - 1)
            if t < 0.62:
                k = t / 0.62
                c = tuple(int(top[i] + (mid[i] - top[i]) * k) for i in range(3))
            else:
                k = (t - 0.62) / 0.38
                c = tuple(int(mid[i] + (bot[i] - mid[i]) * k) for i in range(3))
            draw.line([(0, y), (w, y)], fill=(*c, 255))
        # Soft multi-altitude summer clouds & warm horizon glow (same-RGB zero-alpha prevents dark halo on blur)
        cloud_back = Image.new("RGBA", (w, h), (255, 248, 244, 0))
        cb = ImageDraw.Draw(cloud_back, "RGBA")
        # Upper warm sunlit cirrus haze
        cb.ellipse([int(0.55 * w), int(-0.15 * h), int(1.08 * w), int(0.68 * h)], fill=(255, 228, 206, 115 if light_theme else 78))
        cb.ellipse([int(-0.08 * w), int(0.08 * h), int(0.45 * w), int(0.62 * h)], fill=(230, 244, 255, 110 if light_theme else 64))
        for cx, cy, rx, ry, alpha in (
            (0.16, 0.66, 0.25, 0.19, 145 if light_theme else 84),
            (0.36, 0.56, 0.27, 0.21, 165 if light_theme else 96),
            (0.62, 0.50, 0.30, 0.22, 170 if light_theme else 98),
            (0.84, 0.62, 0.26, 0.19, 150 if light_theme else 86),
        ):
            cb.ellipse(
                [int((cx - rx) * w), int((cy - ry) * h), int((cx + rx) * w), int((cy + ry) * h)],
                fill=(255, 250, 248, alpha),
            )
        cloud_back = cloud_back.filter(ImageFilter.GaussianBlur(radius=max(8, min(22, int(min(w, h) * 0.09)))))
        img = Image.alpha_composite(img, cloud_back)

        # Crisp luminous foreground cloud crests for real volumetric feel
        cloud_fore = Image.new("RGBA", (w, h), (255, 253, 252, 0))
        cf = ImageDraw.Draw(cloud_fore, "RGBA")
        for cx, cy, rx, ry, alpha in (
            (0.24, 0.54, 0.14, 0.11, 130 if light_theme else 68),
            (0.52, 0.45, 0.16, 0.12, 145 if light_theme else 76),
            (0.76, 0.52, 0.15, 0.11, 135 if light_theme else 70),
        ):
            cf.ellipse(
                [int((cx - rx) * w), int((cy - ry) * h), int((cx + rx) * w), int((cy + ry) * h)],
                fill=(255, 253, 252, alpha),
            )
        cloud_fore = cloud_fore.filter(ImageFilter.GaussianBlur(radius=max(3, min(10, int(min(w, h) * 0.04)))))
        img = Image.alpha_composite(img, cloud_fore)
        return img.convert("RGB")

    if preset == "starlight_aurora":
        top = (14, 24, 46) if not light_theme else (188, 214, 242)
        bot = (24, 42, 68) if not light_theme else (228, 242, 248)
        for y in range(h):
            k = y / max(1, h - 1)
            c = tuple(int(top[i] + (bot[i] - top[i]) * k) for i in range(3))
            draw.line([(0, y), (w, y)], fill=(*c, 255))
        ribbon = Image.new("RGBA", (w, h), (74, 212, 202, 0))
        rd = ImageDraw.Draw(ribbon, "RGBA")
        # Flowing emerald/cyan aurora ribbons
        pts1: List[Tuple[int, int]] = []
        pts2: List[Tuple[int, int]] = []
        steps = 24
        for i in range(steps + 1):
            frac = i / steps
            x = int(frac * w)
            y1 = int(h * (0.34 + 0.14 * math.sin(frac * math.pi * 2.1 + 0.5)))
            y2 = int(h * (0.56 + 0.12 * math.cos(frac * math.pi * 1.8)))
            pts1.append((x, y1))
            pts2.append((x, y2))
        rd.line(pts1, fill=(52, 211, 153, 145 if not light_theme else 115), width=max(16, h // 5))
        rd.line(pts2, fill=(96, 213, 250, 130 if not light_theme else 105), width=max(14, h // 6))
        ribbon = ribbon.filter(ImageFilter.GaussianBlur(radius=max(8, min(26, int(min(w, h) * 0.11)))))
        img = Image.alpha_composite(img, ribbon)
        # Subtle crisp stars
        sd = ImageDraw.Draw(img, "RGBA")
        star_alpha = 200 if not light_theme else 120
        for idx in range(32):
            sx = int(((idx * 97 + 23) % 100) / 100.0 * w)
            sy = int(((idx * 53 + 11) % 85) / 100.0 * h)
            r = 1 if idx % 3 else 2
            sd.ellipse([sx - r, sy - r, sx + r, sy + r], fill=(245, 250, 255, star_alpha))
        return img.convert("RGB")

    if preset == "sakura_wash":
        top = (248, 224, 232) if light_theme else (46, 30, 52)
        mid = (252, 240, 242) if light_theme else (78, 46, 74)
        bot = (232, 236, 250) if light_theme else (42, 34, 58)
        for y in range(h):
            t = y / max(1, h - 1)
            if t < 0.55:
                k = t / 0.55
                c = tuple(int(top[i] + (mid[i] - top[i]) * k) for i in range(3))
            else:
                k = (t - 0.55) / 0.45
                c = tuple(int(mid[i] + (bot[i] - mid[i]) * k) for i in range(3))
            draw.line([(0, y), (w, y)], fill=(*c, 255))
        wash = Image.new("RGBA", (w, h), (246, 198, 218, 0))
        wd = ImageDraw.Draw(wash, "RGBA")
        # Layered watercolor diagonal blush & dusk atmospheric glow
        wd.polygon(
            [(int(w * 0.42), 0), (w, 0), (w, int(h * 0.88)), (int(w * 0.62), int(h * 0.70))],
            fill=(246, 178, 206, 145 if light_theme else 120),
        )
        wd.polygon(
            [(0, int(h * 0.20)), (int(w * 0.38), 0), (int(w * 0.52), int(h * 0.65)), (0, h)],
            fill=(192, 178, 238, 105 if light_theme else 85),
        )
        wd.ellipse(
            [int(0.06 * w), int(0.10 * h), int(0.54 * w), int(0.92 * h)],
            fill=(255, 214, 226, 125 if light_theme else 82),
        )
        wd.ellipse(
            [int(0.58 * w), int(0.08 * h), int(1.04 * w), int(0.86 * h)],
            fill=(255, 226, 208, 110 if light_theme else 76),
        )
        wash = wash.filter(ImageFilter.GaussianBlur(radius=max(10, min(28, int(min(w, h) * 0.11)))))
        img = Image.alpha_composite(img, wash)
        # Soft bokeh light orbs & gentle blurred translucent petals (upper-weighted so showcase top window shines)
        bokeh = Image.new("RGBA", (w, h), (255, 224, 234, 0))
        bd = ImageDraw.Draw(bokeh, "RGBA")
        for idx in range(16):
            bx = int(((idx * 67 + 19) % 92 + 4) / 100.0 * w)
            # Bias half of bokeh into top 32% band so both banner & tall showcase windows stay rich
            by_pct = ((idx * 19 + 7) % 28 + 4) if idx < 9 else ((idx * 41 + 13) % 76 + 12)
            by = int(by_pct / 100.0 * h)
            rad = max(5, min(26, int(min(w, h) * (0.032 + (idx % 4) * 0.016))))
            col = (255, 218, 232, 82 if not light_theme else 96) if idx % 2 == 0 else (255, 240, 226, 68 if not light_theme else 84)
            bd.ellipse([bx - rad, by - rad, bx + rad, by + rad], fill=col)
        bokeh = bokeh.filter(ImageFilter.GaussianBlur(radius=max(3, min(8, int(min(w, h) * 0.03)))))
        img = Image.alpha_composite(img, bokeh)
        return img.convert("RGB")

    # Default: atelier_grid (clean editorial architectural gradient + fine grid + corner glow)
    top = (238, 243, 250) if light_theme else (21, 29, 44)
    bot = (247, 245, 242) if light_theme else (30, 38, 54)
    for y in range(h):
        k = y / max(1, h - 1)
        c = tuple(int(top[i] + (bot[i] - top[i]) * k) for i in range(3))
        draw.line([(0, y), (w, y)], fill=(*c, 255))
    glow = Image.new("RGBA", (w, h), (160, 180, 220, 0))
    gd = ImageDraw.Draw(glow, "RGBA")
    gd.ellipse(
        [int(w * 0.58), int(-h * 0.25), int(w * 1.12), int(h * 0.78)],
        fill=(110, 178, 240, 88 if light_theme else 65),
    )
    gd.ellipse(
        [int(-w * 0.12), int(h * 0.42), int(w * 0.42), int(h * 1.18)],
        fill=(244, 172, 148, 72 if light_theme else 48),
    )
    glow = glow.filter(ImageFilter.GaussianBlur(radius=max(10, min(28, int(min(w, h) * 0.12)))))
    img = Image.alpha_composite(img, glow)
    grid = ImageDraw.Draw(img, "RGBA")
    line_col = (100, 122, 152, 34) if light_theme else (148, 176, 212, 26)
    step = 28
    for x in range(step, w, step):
        grid.line([(x, 0), (x, h)], fill=line_col, width=1)
    for y in range(step, h, step):
        grid.line([(0, y), (w, y)], fill=line_col, width=1)
    return img.convert("RGB")


def _cover_crop(img: Any, target_w: int, target_h: int, anchor: str = "top") -> Any:
    """Resize and cover-crop image cleanly with portrait-friendly anchor positioning."""
    tw = max(16, min(_MAX_RENDER_DIM, int(target_w)))
    th = max(16, min(_MAX_RENDER_DIM, int(target_h)))
    iw, ih = img.size
    if iw <= 0 or ih <= 0:
        return img.resize((tw, th))
    scale = max(tw / float(iw), th / float(ih))
    nw = max(tw, int(round(iw * scale)))
    nh = max(th, int(round(ih * scale)))
    resample = getattr(getattr(Image, "Resampling", Image), "LANCZOS", getattr(Image, "BICUBIC", 3))
    resized = img.resize((nw, nh), resample=resample)
    left = max(0, (nw - tw) // 2)
    extra_h = max(0, nh - th)
    if anchor == "top":
        top = int(round(extra_h * 0.18))
    elif anchor == "bottom":
        top = int(round(extra_h * 0.82))
    else:
        top = extra_h // 2
    top = max(0, min(extra_h, top))
    return resized.crop((left, top, left + tw, top + th))


def _extract_dominant_accent_from_image(img: Any) -> str:
    """Fast hue-bucket dominant vibrant accent extraction from a small thumbnail."""
    thumb = img.convert("RGB")
    thumb.thumbnail((72, 72))
    raw_px = thumb.get_flattened_data() if hasattr(thumb, "get_flattened_data") else thumb.getdata()
    pixels = list(raw_px)
    if not pixels:
        return ""
    buckets: Dict[int, List[Tuple[int, int, int, float]]] = {}
    for r, g, b in pixels:
        rf, gf, bf = r / 255.0, g / 255.0, b / 255.0
        mx = max(rf, gf, bf)
        mn = min(rf, gf, bf)
        diff = mx - mn
        if mx < 0.20 or mn > 0.92 or diff < 0.10:
            continue
        sat = diff / mx if mx > 0 else 0.0
        if sat < 0.18:
            continue
        if mx == rf:
            hue = ((gf - bf) / diff) % 6.0
        elif mx == gf:
            hue = ((bf - rf) / diff) + 2.0
        else:
            hue = ((rf - gf) / diff) + 4.0
        b_idx = int((hue / 6.0) * 18) % 18
        weight = sat * (0.5 + 0.5 * mx)
        buckets.setdefault(b_idx, []).append((r, g, b, weight))

    if not buckets:
        # Fallback to mean color if wallpaper is monochrome/muted
        ar = int(sum(p[0] for p in pixels) / len(pixels))
        ag = int(sum(p[1] for p in pixels) / len(pixels))
        ab = int(sum(p[2] for p in pixels) / len(pixels))
        return f"#{ar:02X}{ag:02X}{ab:02X}"

    best_bucket = max(buckets.values(), key=lambda items: sum(it[3] for it in items))
    total_w = sum(it[3] for it in best_bucket) or 1.0
    ar = int(round(sum(it[0] * it[3] for it in best_bucket) / total_w))
    ag = int(round(sum(it[1] * it[3] for it in best_bucket) / total_w))
    ab = int(round(sum(it[2] * it[3] for it in best_bucket) / total_w))
    return f"#{max(0, min(255, ar)):02X}{max(0, min(255, ag)):02X}{max(0, min(255, ab)):02X}"


class WallpaperManager:
    """Memory-bounded wallpaper loader, compositor, and Tk PhotoImage cache."""

    def __init__(self) -> None:
        self._source_cache_key: Optional[Tuple[Any, ...]] = None
        self._source_cache_img: Any = None
        self._accent_cache: Dict[Tuple[Any, ...], str] = {}
        self._render_cache_key: Optional[Tuple[Any, ...]] = None
        self._render_photo: Any = None
        self._last_error: str = ""

    @property
    def last_error(self) -> str:
        return self._last_error

    def clear_render_cache(self) -> None:
        self._render_cache_key = None
        self._render_photo = None

    def clear(self) -> None:
        self._source_cache_key = None
        self._source_cache_img = None
        self._render_cache_key = None
        self._render_photo = None
        self._accent_cache.clear()
        self._last_error = ""

    def _load_source_image(
        self,
        source: str,
        preset: str,
        file_path: str,
        width: int,
        height: int,
        light_theme: bool,
    ) -> Any:
        self._last_error = ""
        if not PIL_AVAILABLE:
            self._last_error = "当前环境未安装 Pillow"
            return None
        if source == "none":
            return None

        if source == "preset":
            p_key = preset if preset in VALID_WALLPAPER_PRESETS else "summer_sky"
            cache_key = ("preset", p_key, int(width), int(height), bool(light_theme))
            if self._source_cache_key == cache_key and self._source_cache_img is not None:
                return self._source_cache_img
            img = _generate_procedural_preset(p_key, width, height, light_theme)
            self._source_cache_key = cache_key
            self._source_cache_img = img
            return img

        if source == "file":
            ok, err = is_safe_wallpaper_path(file_path)
            if not ok:
                self._last_error = err
                return None
            p = Path(file_path.strip())
            try:
                st = p.stat()
                stamp = (str(p), int(st.st_mtime_ns), int(st.st_size))
            except OSError:
                self._last_error = "无法读取图片状态"
                return None
            cache_key = ("file", stamp)
            if self._source_cache_key == cache_key and self._source_cache_img is not None:
                return self._source_cache_img
            try:
                with Image.open(p) as raw_im:
                    iw, ih = raw_im.size
                    if iw <= 0 or ih <= 0 or iw > _MAX_IMAGE_EDGE_PX or ih > _MAX_IMAGE_EDGE_PX or (iw * ih) > _MAX_IMAGE_PIXELS:
                        self._last_error = "图片分辨率过高（超过 4000 万像素上限），已回退默认背景"
                        return None
                    try:
                        if str(getattr(raw_im, "format", "") or "").upper() == "JPEG":
                            raw_im.draft("RGB", (_MAX_RENDER_DIM * 2, _MAX_RENDER_DIM * 2))
                    except Exception:
                        pass
                    transposed = ImageOps.exif_transpose(raw_im)
                    try:
                        # Thumbnail BEFORE converting to RGB so 40MP PNG/WEBP never allocates 160MB full RGB buffers
                        transposed.thumbnail((_MAX_RENDER_DIM, _MAX_RENDER_DIM))
                        img = transposed.convert("RGB")
                    finally:
                        if transposed is not raw_im:
                            try:
                                transposed.close()
                            except Exception:
                                pass
            except Exception:
                self._last_error = "图片解析失败，已回退默认背景"
                return None
            self._source_cache_key = cache_key
            self._source_cache_img = img
            return img

        return None

    def extract_accent(
        self,
        source: str,
        preset: str,
        file_path: str,
        *,
        light_theme: bool = False,
    ) -> str:
        """Extract a harmonious dominant accent color from the active wallpaper."""
        if not PIL_AVAILABLE or source == "none":
            return ""
        if source == "preset":
            p_key = preset if preset in VALID_WALLPAPER_PRESETS else "summer_sky"
            for key, _lbl, default_hex in WALLPAPER_PRESETS:
                if key == p_key:
                    return default_hex
            return ""
        if source == "file":
            ok, _err = is_safe_wallpaper_path(file_path)
            if not ok:
                return ""
            p = Path(file_path.strip())
            try:
                st = p.stat()
                ck = ("file_acc", str(p), int(st.st_mtime_ns), int(st.st_size))
            except OSError:
                return ""
            if ck in self._accent_cache:
                return self._accent_cache[ck]
            img = self._load_source_image(source, preset, file_path, 480, 270, light_theme)
            if img is None:
                return ""
            acc = _extract_dominant_accent_from_image(img)
            if len(self._accent_cache) > 12:
                self._accent_cache.clear()
            self._accent_cache[ck] = acc
            return acc
        return ""

    def render_pil_image(
        self,
        *,
        source: str,
        preset: str,
        file_path: str,
        mode: str,
        width: int,
        height: int,
        blur_radius: int,
        dim_pct: int,
        anchor: str,
        theme: Dict[str, str],
        showcase_window_h: int = 96,
    ) -> Any:
        """Compose a Pillow RGB image ready for banner, backdrop, or showcase Canvas display."""
        w = max(64, min(_MAX_RENDER_DIM, int(width)))
        h = max(48, min(_MAX_RENDER_DIM, int(height)))
        light = is_light_theme(theme)
        src_img = self._load_source_image(source, preset, file_path, w, h, light)
        if src_img is None:
            return None

        anchor_clean = anchor if anchor in VALID_WALLPAPER_ANCHORS else "top"
        blur = max(0, min(16, int(blur_radius)))
        dim = max(0, min(90, int(dim_pct)))
        panel_rgb = _hex_to_rgb(theme.get("panel_bg", "#151E30"))

        base = _cover_crop(src_img, w, h, anchor=anchor_clean).convert("RGBA")

        if mode == "banner":
            # Keep artwork crisp (capped subtle blur), softly fade bottom edge into panel_bg,
            # and apply gentle readability vignette on bottom-left/top-right text regions.
            if blur > 0:
                base = base.filter(ImageFilter.GaussianBlur(radius=min(6, blur) * 0.55))
            overlay = Image.new("RGBA", (w, h), (0, 0, 0, 0))
            od = ImageDraw.Draw(overlay, "RGBA")
            base_veil_alpha = int(round(255 * (dim / 100.0) * 0.42))
            fade_start = int(h * 0.52)
            for y in range(h):
                if y < fade_start:
                    a = base_veil_alpha
                else:
                    frac = (y - fade_start) / max(1, h - fade_start - 1)
                    # Smooth ease-in curve blending seamlessly into panel_bg
                    ease = frac * frac
                    a = int(round(base_veil_alpha + (255 - base_veil_alpha) * ease))
                od.line([(0, y), (w, y)], fill=(*panel_rgb, max(0, min(255, a))))
            composed = Image.alpha_composite(base, overlay)
            return composed.convert("RGB")

        if mode == "showcase":
            # Crisp top showcase window seamlessly transitioning into soft-blurred dimmed backdrop below
            win_h = max(64, min(h - 24, int(showcase_window_h)))
            blurred = base.filter(ImageFilter.GaussianBlur(radius=max(2, blur))) if max(2, blur) > 0 else base.copy()
            # Build alpha mask: 0 in clear top window, smooth ramp over 32px, 255 below
            mask = Image.new("L", (w, h), 0)
            md = ImageDraw.Draw(mask)
            ramp = 32
            for y in range(h):
                if y <= max(0, win_h - ramp):
                    val = 0
                elif y < win_h:
                    val = int(round(255 * ((y - (win_h - ramp)) / float(ramp))))
                else:
                    val = 255
                md.line([(0, y), (w, y)], fill=val)
            merged = Image.composite(blurred, base, mask)
            # Apply lighter scrim on top window and configured scrim below
            overlay = Image.new("RGBA", (w, h), (0, 0, 0, 0))
            od = ImageDraw.Draw(overlay, "RGBA")
            top_a = int(round(255 * (dim / 100.0) * 0.32))
            bot_a = int(round(255 * (dim / 100.0)))
            for y in range(h):
                if y <= max(0, win_h - ramp):
                    a = top_a
                elif y < win_h:
                    frac = (y - (win_h - ramp)) / float(ramp)
                    a = int(round(top_a + (bot_a - top_a) * frac))
                else:
                    a = bot_a
                od.line([(0, y), (w, y)], fill=(*panel_rgb, max(0, min(255, a))))
            composed = Image.alpha_composite(merged, overlay)
            return composed.convert("RGB")

        # mode == "backdrop": full-panel blurred wallpaper with harmonious dark/light scrim
        if blur > 0:
            base = base.filter(ImageFilter.GaussianBlur(radius=blur))
        veil_alpha = int(round(255 * (dim / 100.0)))
        veil = Image.new("RGBA", (w, h), (*panel_rgb, max(0, min(255, veil_alpha))))
        composed = Image.alpha_composite(base, veil)
        return composed.convert("RGB")

    def render_tk_photo(
        self,
        master: tk.Misc,
        *,
        source: str,
        preset: str,
        file_path: str,
        mode: str,
        width: int,
        height: int,
        blur_radius: int,
        dim_pct: int,
        anchor: str,
        theme: Dict[str, str],
        showcase_window_h: int = 96,
    ) -> Any:
        """Render and cache a single active ImageTk.PhotoImage bounded to the requested Canvas size."""
        if not PIL_AVAILABLE or source == "none":
            self._render_cache_key = None
            self._render_photo = None
            return None

        file_stamp: Any = ""
        if source == "file" and isinstance(file_path, str) and file_path.strip():
            try:
                st = Path(file_path.strip()).stat()
                file_stamp = (file_path.strip(), int(st.st_mtime_ns), int(st.st_size))
            except OSError:
                file_stamp = file_path.strip()

        rkey = (
            source,
            preset,
            file_stamp,
            mode,
            int(width),
            int(height),
            int(blur_radius),
            int(dim_pct),
            anchor,
            theme.get("panel_bg", ""),
            theme.get("tone", ""),
            int(showcase_window_h),
            id(master),
        )
        if self._render_cache_key == rkey and self._render_photo is not None:
            return self._render_photo

        pil_img = self.render_pil_image(
            source=source,
            preset=preset,
            file_path=file_path,
            mode=mode,
            width=width,
            height=height,
            blur_radius=blur_radius,
            dim_pct=dim_pct,
            anchor=anchor,
            theme=theme,
            showcase_window_h=showcase_window_h,
        )
        if pil_img is None:
            self._render_cache_key = None
            self._render_photo = None
            return None
        try:
            photo = ImageTk.PhotoImage(pil_img, master=master)
        except Exception:
            self._last_error = "Tk 图片渲染失败"
            return None
        self._render_cache_key = rkey
        self._render_photo = photo
        return photo

    def render_showcase_photos(
        self,
        backdrop_master: tk.Misc,
        banner_master: tk.Misc,
        *,
        source: str,
        preset: str,
        file_path: str,
        det_w: int,
        det_h: int,
        crop_x: int,
        crop_y: int,
        banner_w: int,
        banner_h: int,
        blur_radius: int,
        dim_pct: int,
        anchor: str,
        theme: Dict[str, str],
    ) -> Tuple[Any, Any]:
        """Render aligned showcase full backdrop + exact top window slice while keeping PhotoImage cache bounded."""
        self.clear_render_cache()
        if not PIL_AVAILABLE or source == "none":
            return None, None
        pil_full = self.render_pil_image(
            source=source,
            preset=preset,
            file_path=file_path,
            mode="showcase",
            width=det_w,
            height=det_h,
            blur_radius=blur_radius,
            dim_pct=dim_pct,
            anchor=anchor,
            theme=theme,
            showcase_window_h=max(48, crop_y + banner_h + 10),
        )
        if pil_full is None:
            return None, None
        try:
            full_w, full_h = pil_full.size
            x0 = max(0, min(full_w - 1, int(crop_x)))
            y0 = max(0, min(full_h - 1, int(crop_y)))
            x1 = max(x0 + 1, min(full_w, x0 + max(1, int(banner_w))))
            y1 = max(y0 + 1, min(full_h, y0 + max(1, int(banner_h))))
            full_photo = ImageTk.PhotoImage(pil_full, master=backdrop_master)
            top_photo = ImageTk.PhotoImage(pil_full.crop((x0, y0, x1, y1)), master=banner_master)
            return full_photo, top_photo
        except Exception:
            self._last_error = "Tk 图片渲染失败"
            return None, None
