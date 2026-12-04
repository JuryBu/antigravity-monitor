"""Curated multi-theme palette library and dynamic accent/wallpaper color harmonizer."""

from __future__ import annotations

import re
from typing import Any, Dict, List, Optional, Tuple

_HEX_COLOR_RE = re.compile(r"^#[0-9A-Fa-f]{6}$")

# Ordered theme catalog shown in UI selectors & theme cycler
THEME_ORDER: Tuple[str, ...] = (
    "midnight_blue",
    "obsidian_dark",
    "sakura_dusk",
    "emerald_mist",
    "amber_espresso",
    "cyber_slate",
    "nordic_frost",
    "peach_blossom",
)

THEME_SHORT_LABELS: Dict[str, str] = {
    "midnight_blue": "星蓝",
    "obsidian_dark": "深炭",
    "sakura_dusk": "樱暮",
    "emerald_mist": "森屿",
    "amber_espresso": "琥珀",
    "cyber_slate": "星港",
    "nordic_frost": "霜白",
    "peach_blossom": "晴空",
}

ACCENT_PRESETS: Tuple[Tuple[str, str], ...] = (
    ("", "跟随主题"),
    ("#60D5FA", "星海蓝"),
    ("#F48FB1", "樱花粉"),
    ("#34D399", "薄荷翠"),
    ("#FBBF24", "琥珀金"),
    ("#A78BFA", "暮光紫"),
    ("#FB923C", "暖橘红"),
    ("#38BDF8", "晴空青"),
)

THEMES: Dict[str, Dict[str, str]] = {
    "midnight_blue": {
        "display_name": "午夜星蓝（方案 B）",
        "short_name": "星蓝",
        "tone": "dark",
        "window_bg": "#111827",
        "panel_bg": "#151E30",
        "card_bg": "#1B263B",
        "card_alt_bg": "#212E46",
        "border": "#304364",
        "border_soft": "#243450",
        "text_primary": "#F1F5FB",
        "text_secondary": "#A5B8D2",
        "text_muted": "#889FBD",
        "divider": "#2C3E5C",
        "btn_bg": "#1F2C44",
        "btn_hover": "#2A3C5C",
        "btn_active": "#32496E",
        "btn_text": "#DCE6F5",
        "green": "#34D399",
        "green_bg": "#12342C",
        "orange": "#FBBF24",
        "orange_bg": "#3A2C14",
        "red": "#FB7185",
        "red_bg": "#3E1B26",
        "purple": "#A78BFA",
        "purple_bg": "#2B214A",
        "cyan": "#60D5FA",
        "pink_accent": "#F48FB1",
        "bar_track": "#25334C",
        "bar_dim": "#33435E",
        "alert_banner_bg": "#382817",
        "alert_banner_border": "#B87A2A",
        "alert_banner_text": "#FCD38D",
    },
    "obsidian_dark": {
        "display_name": "深炭极简（方案 A）",
        "short_name": "深炭",
        "tone": "dark",
        "window_bg": "#121418",
        "panel_bg": "#16191F",
        "card_bg": "#1D2129",
        "card_alt_bg": "#232832",
        "border": "#2F3542",
        "border_soft": "#252A34",
        "text_primary": "#ECEFF4",
        "text_secondary": "#A2ACB9",
        "text_muted": "#8A95A5",
        "divider": "#2A303B",
        "btn_bg": "#222731",
        "btn_hover": "#2D3442",
        "btn_active": "#384152",
        "btn_text": "#D8DEE9",
        "green": "#34D399",
        "green_bg": "#133127",
        "orange": "#F59E0B",
        "orange_bg": "#372711",
        "red": "#F87171",
        "red_bg": "#3B1C20",
        "purple": "#C084FC",
        "purple_bg": "#2E1F47",
        "cyan": "#38BDF8",
        "pink_accent": "#F472B6",
        "bar_track": "#282E3A",
        "bar_dim": "#363D4B",
        "alert_banner_bg": "#332514",
        "alert_banner_border": "#A16207",
        "alert_banner_text": "#FDE68A",
    },
    "sakura_dusk": {
        "display_name": "樱羽暮色",
        "short_name": "樱暮",
        "tone": "dark",
        "window_bg": "#17131C",
        "panel_bg": "#1D1824",
        "card_bg": "#251F2E",
        "card_alt_bg": "#2D2638",
        "border": "#483B57",
        "border_soft": "#352C42",
        "text_primary": "#FAF2F6",
        "text_secondary": "#CCBCD0",
        "text_muted": "#A997B1",
        "divider": "#3F344D",
        "btn_bg": "#2D2537",
        "btn_hover": "#3B3148",
        "btn_active": "#4A3D5A",
        "btn_text": "#F3E5EE",
        "green": "#4ADEAC",
        "green_bg": "#17332C",
        "orange": "#F7BF6B",
        "orange_bg": "#3D2C1A",
        "red": "#FB7193",
        "red_bg": "#441D2A",
        "purple": "#D2A8FF",
        "purple_bg": "#35244F",
        "cyan": "#F49EC4",
        "pink_accent": "#F9A8D4",
        "bar_track": "#322A3E",
        "bar_dim": "#433852",
        "alert_banner_bg": "#3C291E",
        "alert_banner_border": "#C08048",
        "alert_banner_text": "#FDE0B5",
    },
    "emerald_mist": {
        "display_name": "森屿青岚",
        "short_name": "森屿",
        "tone": "dark",
        "window_bg": "#0F1817",
        "panel_bg": "#131F1E",
        "card_bg": "#192927",
        "card_alt_bg": "#203331",
        "border": "#2D4A46",
        "border_soft": "#223A37",
        "text_primary": "#ECF7F4",
        "text_secondary": "#A3C2BC",
        "text_muted": "#84ABA3",
        "divider": "#28413E",
        "btn_bg": "#1E312E",
        "btn_hover": "#28423E",
        "btn_active": "#32524D",
        "btn_text": "#D9F0EB",
        "green": "#3FE0A8",
        "green_bg": "#12362B",
        "orange": "#F5C065",
        "orange_bg": "#3A2D16",
        "red": "#F87985",
        "red_bg": "#3F1E25",
        "purple": "#B8A1F8",
        "purple_bg": "#2A2444",
        "cyan": "#5EEAD4",
        "pink_accent": "#F29CB8",
        "bar_track": "#223734",
        "bar_dim": "#304B47",
        "alert_banner_bg": "#372A17",
        "alert_banner_border": "#B88435",
        "alert_banner_text": "#FBE0A8",
    },
    "amber_espresso": {
        "display_name": "琥珀暖咖",
        "short_name": "琥珀",
        "tone": "dark",
        "window_bg": "#171310",
        "panel_bg": "#1E1814",
        "card_bg": "#261F1A",
        "card_alt_bg": "#2F2620",
        "border": "#4B3D32",
        "border_soft": "#392E25",
        "text_primary": "#F8F1E8",
        "text_secondary": "#CAB9A8",
        "text_muted": "#AA9785",
        "divider": "#40342A",
        "btn_bg": "#2F261F",
        "btn_hover": "#3E3229",
        "btn_active": "#4E3F34",
        "btn_text": "#EFE2D3",
        "green": "#4DD498",
        "green_bg": "#183326",
        "orange": "#F6BE5E",
        "orange_bg": "#3F2D13",
        "red": "#F67878",
        "red_bg": "#421F1F",
        "purple": "#C8A2F4",
        "purple_bg": "#332544",
        "cyan": "#F4B86A",
        "pink_accent": "#F19AA8",
        "bar_track": "#342A23",
        "bar_dim": "#473A30",
        "alert_banner_bg": "#3E2B14",
        "alert_banner_border": "#C58632",
        "alert_banner_text": "#FDE0A6",
    },
    "cyber_slate": {
        "display_name": "星港石板",
        "short_name": "星港",
        "tone": "dark",
        "window_bg": "#10151C",
        "panel_bg": "#141B24",
        "card_bg": "#1B2430",
        "card_alt_bg": "#222D3C",
        "border": "#33465E",
        "border_soft": "#263548",
        "text_primary": "#EEF5FC",
        "text_secondary": "#A2B7D0",
        "text_muted": "#869CB6",
        "divider": "#2C3D52",
        "btn_bg": "#202C3B",
        "btn_hover": "#2B3B4F",
        "btn_active": "#364A63",
        "btn_text": "#DCE8F5",
        "green": "#2DD4BF",
        "green_bg": "#113331",
        "orange": "#FBBF24",
        "orange_bg": "#3B2D14",
        "red": "#FB7185",
        "red_bg": "#3F1B26",
        "purple": "#93A8FF",
        "purple_bg": "#242A4C",
        "cyan": "#67E8F9",
        "pink_accent": "#F472B6",
        "bar_track": "#243244",
        "bar_dim": "#33455C",
        "alert_banner_bg": "#392A16",
        "alert_banner_border": "#BA802C",
        "alert_banner_text": "#FCE09F",
    },
    "nordic_frost": {
        "display_name": "极光霜白（浅色）",
        "short_name": "霜白",
        "tone": "light",
        "window_bg": "#E9EEF5",
        "panel_bg": "#F1F5FA",
        "card_bg": "#FFFFFF",
        "card_alt_bg": "#F4F7FC",
        "border": "#B8C7DC",
        "border_soft": "#D5DFED",
        "text_primary": "#162030",
        "text_secondary": "#43556E",
        "text_muted": "#53657E",
        "divider": "#CBD6E6",
        "btn_bg": "#E7EEF8",
        "btn_hover": "#D8E4F4",
        "btn_active": "#C7D8EE",
        "btn_text": "#1E2D42",
        "green": "#047857",
        "green_bg": "#E4F6EF",
        "orange": "#B45309",
        "orange_bg": "#FEF2DC",
        "red": "#DC2626",
        "red_bg": "#FDE8EA",
        "purple": "#6D28D9",
        "purple_bg": "#EFE9FD",
        "cyan": "#0369A1",
        "pink_accent": "#DB2777",
        "bar_track": "#DCE5F2",
        "bar_dim": "#C7D3E4",
        "alert_banner_bg": "#FFF6E5",
        "alert_banner_border": "#D98A2B",
        "alert_banner_text": "#8C4A08",
    },
    "peach_blossom": {
        "display_name": "晴空淡彩（浅色）",
        "short_name": "晴空",
        "tone": "light",
        "window_bg": "#F2ECEB",
        "panel_bg": "#F8F3F2",
        "card_bg": "#FFFFFF",
        "card_alt_bg": "#FAF5F6",
        "border": "#D9C3C9",
        "border_soft": "#E9DADF",
        "text_primary": "#2A1F26",
        "text_secondary": "#5B4953",
        "text_muted": "#6B5863",
        "divider": "#E2D1D7",
        "btn_bg": "#F3E8EC",
        "btn_hover": "#EBD9DF",
        "btn_active": "#E4CFD7",
        "btn_text": "#35252E",
        "green": "#0E7C5A",
        "green_bg": "#E5F6F0",
        "orange": "#B85B0A",
        "orange_bg": "#FEF3DE",
        "red": "#D12F4E",
        "red_bg": "#FDE9ED",
        "purple": "#7C3AED",
        "purple_bg": "#F3ECFE",
        "cyan": "#156396",
        "pink_accent": "#C95284",
        "bar_track": "#EADCE1",
        "bar_dim": "#DAC7CE",
        "alert_banner_bg": "#FFF6E8",
        "alert_banner_border": "#D48834",
        "alert_banner_text": "#8A4C0E",
    },
}


def is_valid_hex_color(value: Any) -> bool:
    return isinstance(value, str) and bool(_HEX_COLOR_RE.match(value.strip()))


def normalize_hex_color(value: Any) -> str:
    if not isinstance(value, str):
        return ""
    s = value.strip()
    if s and not s.startswith("#") and len(s) == 6:
        s = "#" + s
    if _HEX_COLOR_RE.match(s):
        return s.upper()
    return ""


def _hex_to_rgb(hex_color: str) -> Tuple[int, int, int]:
    h = hex_color.lstrip("#")
    return int(h[0:2], 16), int(h[2:4], 16), int(h[4:6], 16)


def _rgb_to_hex(r: int, g: int, b: int) -> str:
    return f"#{max(0, min(255, int(round(r)))):02X}{max(0, min(255, int(round(g)))):02X}{max(0, min(255, int(round(b)))):02X}"


def blend_hex(c1: str, c2: str, ratio: float) -> str:
    """Blend hex c1 toward c2 by ratio in [0.0, 1.0]."""
    t = max(0.0, min(1.0, float(ratio)))
    r1, g1, b1 = _hex_to_rgb(c1)
    r2, g2, b2 = _hex_to_rgb(c2)
    return _rgb_to_hex(r1 + (r2 - r1) * t, g1 + (g2 - g1) * t, b1 + (b2 - b1) * t)


def _relative_luminance(hex_color: str) -> float:
    r, g, b = _hex_to_rgb(hex_color)

    def _chan(c: int) -> float:
        s = c / 255.0
        return s / 12.92 if s <= 0.03928 else ((s + 0.055) / 1.055) ** 2.4

    return 0.2126 * _chan(r) + 0.7152 * _chan(g) + 0.0722 * _chan(b)


def contrast_ratio(c1: str, c2: str) -> float:
    l1 = _relative_luminance(c1)
    l2 = _relative_luminance(c2)
    hi, lo = (l1, l2) if l1 >= l2 else (l2, l1)
    return (hi + 0.05) / (lo + 0.05)


def ensure_readable_accent(accent_hex: str, bg_hex: str, is_light_theme: bool, min_ratio: float = 4.2) -> str:
    """Nudge an arbitrary accent hex lighter/darker until it meets WCAG readability against bg_hex."""
    cur = normalize_hex_color(accent_hex)
    if not cur:
        return "#0369A1" if is_light_theme else "#60D5FA"
    if contrast_ratio(cur, bg_hex) >= min_ratio:
        return cur
    target = "#111827" if is_light_theme else "#F8FAFC"
    for step in range(1, 13):
        cand = blend_hex(cur, target, step * 0.07)
        if contrast_ratio(cand, bg_hex) >= min_ratio:
            return cand
    return blend_hex(cur, target, 0.72)


def is_light_theme(theme: Dict[str, str]) -> bool:
    if theme.get("tone") == "light":
        return True
    if theme.get("tone") == "dark":
        return False
    bg = theme.get("panel_bg", "#151E30")
    return is_valid_hex_color(bg) and _relative_luminance(bg) > 0.45


def get_theme(name: str) -> Dict[str, str]:
    """Return the base theme palette dict (100% backward compatible object identity)."""
    return THEMES.get(name, THEMES["midnight_blue"])


def get_theme_short_label(name: str) -> str:
    return THEME_SHORT_LABELS.get(name, THEMES.get(name, THEMES["midnight_blue"]).get("short_name", "星蓝"))


def get_next_theme_name(current: str) -> str:
    if current in THEME_ORDER:
        idx = THEME_ORDER.index(current)
        return THEME_ORDER[(idx + 1) % len(THEME_ORDER)]
    return THEME_ORDER[0]


def resolve_effective_theme(
    theme_name: str,
    *,
    accent_color: str = "",
    wallpaper_tint: str = "",
    border_style: str = "soft",
) -> Dict[str, str]:
    """Derive a full, high-contrast runtime palette with optional custom accent, wallpaper tint, and border style."""
    base = get_theme(theme_name)
    acc_hex = normalize_hex_color(accent_color)
    wp_hex = normalize_hex_color(wallpaper_tint)
    bstyle = str(border_style or "soft").strip().lower()
    if not acc_hex and not wp_hex and bstyle == "soft":
        return base
    palette = dict(base)
    light = is_light_theme(palette)

    # 1. Subtle wallpaper harmony tint on surfaces (including btn_active & bar_track to avoid hue clashes)
    if wp_hex:
        if light:
            palette["panel_bg"] = blend_hex(palette["panel_bg"], wp_hex, 0.09)
            palette["card_bg"] = blend_hex(palette["card_bg"], wp_hex, 0.04)
            palette["card_alt_bg"] = blend_hex(palette["card_alt_bg"], wp_hex, 0.07)
            palette["btn_bg"] = blend_hex(palette["btn_bg"], wp_hex, 0.12)
            palette["btn_hover"] = blend_hex(palette["btn_hover"], wp_hex, 0.16)
            palette["btn_active"] = blend_hex(palette["btn_bg"], wp_hex, 0.22)
            palette["bar_track"] = blend_hex(palette["panel_bg"], wp_hex, 0.16)
            palette["bar_dim"] = blend_hex(palette["bar_track"], palette["border"], 0.35)
            palette["border"] = blend_hex(palette["border"], wp_hex, 0.18)
            palette["border_soft"] = blend_hex(palette["border_soft"], wp_hex, 0.14)
        else:
            dark_tint = blend_hex(wp_hex, "#0E1117", 0.65)
            palette["panel_bg"] = blend_hex(palette["panel_bg"], dark_tint, 0.28)
            palette["card_bg"] = blend_hex(palette["card_bg"], dark_tint, 0.22)
            palette["card_alt_bg"] = blend_hex(palette["card_alt_bg"], dark_tint, 0.24)
            palette["btn_bg"] = blend_hex(palette["btn_bg"], dark_tint, 0.26)
            palette["btn_hover"] = blend_hex(palette["btn_hover"], wp_hex, 0.12)
            palette["btn_active"] = blend_hex(palette["btn_bg"], wp_hex, 0.16)
            palette["bar_track"] = blend_hex(palette["bar_track"], dark_tint, 0.24)
            palette["border"] = blend_hex(palette["border"], wp_hex, 0.24)
            palette["border_soft"] = blend_hex(palette["border_soft"], wp_hex, 0.16)

    # 2. Custom accent color with automatic WCAG contrast guard
    if acc_hex:
        readable = ensure_readable_accent(acc_hex, palette["card_bg"], light, min_ratio=4.5)
        palette["cyan"] = readable
        palette["pink_accent"] = ensure_readable_accent(
            blend_hex(acc_hex, "#F472B6" if not light else "#DB2777", 0.35),
            palette["card_bg"],
            light,
            min_ratio=4.2,
        )
        palette["btn_active"] = blend_hex(palette["btn_bg"], acc_hex, 0.20 if not light else 0.18)

    # Always guarantee cyan meets >=4.5:1 against BOTH card_bg and btn_active after any tint/accent blend
    c_cur = palette["cyan"]
    c_cur = ensure_readable_accent(c_cur, palette["card_bg"], light, min_ratio=4.5)
    c_cur = ensure_readable_accent(c_cur, palette["btn_active"], light, min_ratio=4.5)
    palette["cyan"] = c_cur

    # 3. Border style treatment
    if bstyle == "accent":
        accent_base = palette["cyan"]
        palette["border"] = blend_hex(palette["border"], accent_base, 0.55 if not light else 0.45)
        palette["border_soft"] = blend_hex(palette["border_soft"], accent_base, 0.28 if not light else 0.22)
    elif bstyle == "minimal":
        palette["border"] = blend_hex(palette["panel_bg"], palette["border"], 0.45)
        palette["border_soft"] = blend_hex(palette["card_bg"], palette["border_soft"], 0.40)

    return palette
