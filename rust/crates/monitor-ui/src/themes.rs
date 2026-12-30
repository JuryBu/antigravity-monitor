//! 8-theme palette library, WCAG contrast guard, wallpaper surface tinting & 3 border styles.
//! 1:1 port of `ui/themes.py`.

use monitor_core::config::normalize_hex_color;

pub const THEME_ORDER: &[&str] = &[
    "midnight_blue",
    "obsidian_dark",
    "sakura_dusk",
    "emerald_mist",
    "amber_espresso",
    "cyber_slate",
    "nordic_frost",
    "peach_blossom",
];

pub const ACCENT_PRESETS: &[(&str, &str)] = &[
    ("", "跟随主题"),
    ("#60D5FA", "星海蓝"),
    ("#F48FB1", "樱花粉"),
    ("#34D399", "薄荷翠"),
    ("#FBBF24", "琥珀金"),
    ("#A78BFA", "暮光紫"),
    ("#FB923C", "暖橘红"),
    ("#38BDF8", "晴空青"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn from_hex(hex: &str) -> Self {
        let h = hex.trim().trim_start_matches('#');
        if h.len() != 6 {
            return Self::new(0x15, 0x1E, 0x30);
        }
        let r = u8::from_str_radix(&h[0..2], 16).unwrap_or(0x15);
        let g = u8::from_str_radix(&h[2..4], 16).unwrap_or(0x1E);
        let b = u8::from_str_radix(&h[4..6], 16).unwrap_or(0x30);
        Self { r, g, b }
    }

    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    /// Win32 GDI `COLORREF` (`0x00BBGGRR`).
    pub const fn to_colorref(self) -> u32 {
        (self.r as u32) | ((self.g as u32) << 8) | ((self.b as u32) << 16)
    }

    /// 32-bit DIBSection pixel (`0xFFRRGGBB` in little-endian memory `[B, G, R, A]`).
    pub const fn to_bgra_u32(self) -> u32 {
        0xFF00_0000 | ((self.r as u32) << 16) | ((self.g as u32) << 8) | (self.b as u32)
    }

    pub fn blend(self, other: Rgb, ratio: f64) -> Rgb {
        let t = ratio.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| -> u8 {
            ((a as f64) + ((b as f64) - (a as f64)) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Rgb::new(mix(self.r, other.r), mix(self.g, other.g), mix(self.b, other.b))
    }

    pub fn luminance(self) -> f64 {
        let chan = |c: u8| -> f64 {
            let s = (c as f64) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * chan(self.r) + 0.7152 * chan(self.g) + 0.0722 * chan(self.b)
    }

    pub fn contrast_ratio(self, other: Rgb) -> f64 {
        let l1 = self.luminance();
        let l2 = other.luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePalette {
    pub key: String,
    pub display_name: String,
    pub short_name: String,
    pub is_light: bool,
    pub window_bg: Rgb,
    pub panel_bg: Rgb,
    pub card_bg: Rgb,
    pub card_alt_bg: Rgb,
    pub border: Rgb,
    pub border_soft: Rgb,
    pub text_primary: Rgb,
    pub text_secondary: Rgb,
    pub text_muted: Rgb,
    pub divider: Rgb,
    pub btn_bg: Rgb,
    pub btn_hover: Rgb,
    pub btn_active: Rgb,
    pub btn_text: Rgb,
    pub green: Rgb,
    pub green_bg: Rgb,
    pub orange: Rgb,
    pub orange_bg: Rgb,
    pub red: Rgb,
    pub red_bg: Rgb,
    pub purple: Rgb,
    pub purple_bg: Rgb,
    pub cyan: Rgb,
    pub pink_accent: Rgb,
    pub bar_track: Rgb,
    pub bar_dim: Rgb,
    pub alert_banner_bg: Rgb,
    pub alert_banner_border: Rgb,
    pub alert_banner_text: Rgb,
}

macro_rules! mk_theme {
    (
        $key:expr, $disp:expr, $short:expr, $light:expr,
        $wbg:expr, $pbg:expr, $cbg:expr, $cabg:expr,
        $brd:expr, $brds:expr, $tp:expr, $ts:expr, $tm:expr, $div:expr,
        $bb:expr, $bh:expr, $ba:expr, $bt:expr,
        $gr:expr, $grb:expr, $or:expr, $orb:expr, $rd:expr, $rdb:expr,
        $pu:expr, $pubg:expr, $cy:expr, $pk:expr,
        $btr:expr, $bdm:expr, $abb:expr, $abbr:expr, $abt:expr
    ) => {
        ThemePalette {
            key: $key.to_string(),
            display_name: $disp.to_string(),
            short_name: $short.to_string(),
            is_light: $light,
            window_bg: Rgb::from_hex($wbg),
            panel_bg: Rgb::from_hex($pbg),
            card_bg: Rgb::from_hex($cbg),
            card_alt_bg: Rgb::from_hex($cabg),
            border: Rgb::from_hex($brd),
            border_soft: Rgb::from_hex($brds),
            text_primary: Rgb::from_hex($tp),
            text_secondary: Rgb::from_hex($ts),
            text_muted: Rgb::from_hex($tm),
            divider: Rgb::from_hex($div),
            btn_bg: Rgb::from_hex($bb),
            btn_hover: Rgb::from_hex($bh),
            btn_active: Rgb::from_hex($ba),
            btn_text: Rgb::from_hex($bt),
            green: Rgb::from_hex($gr),
            green_bg: Rgb::from_hex($grb),
            orange: Rgb::from_hex($or),
            orange_bg: Rgb::from_hex($orb),
            red: Rgb::from_hex($rd),
            red_bg: Rgb::from_hex($rdb),
            purple: Rgb::from_hex($pu),
            purple_bg: Rgb::from_hex($pubg),
            cyan: Rgb::from_hex($cy),
            pink_accent: Rgb::from_hex($pk),
            bar_track: Rgb::from_hex($btr),
            bar_dim: Rgb::from_hex($bdm),
            alert_banner_bg: Rgb::from_hex($abb),
            alert_banner_border: Rgb::from_hex($abbr),
            alert_banner_text: Rgb::from_hex($abt),
        }
    };
}

pub fn get_base_theme(name: &str) -> ThemePalette {
    match name {
        "obsidian_dark" => mk_theme!(
            "obsidian_dark", "深炭极简（方案 A）", "深炭", false,
            "#121418", "#16191F", "#1D2129", "#232832",
            "#2F3542", "#252A34", "#ECEFF4", "#A2ACB9", "#8A95A5", "#2A303B",
            "#222731", "#2D3442", "#384152", "#D8DEE9",
            "#34D399", "#133127", "#F59E0B", "#372711", "#F87171", "#3B1C20",
            "#C084FC", "#2E1F47", "#38BDF8", "#F472B6",
            "#282E3A", "#363D4B", "#332514", "#A16207", "#FDE68A"
        ),
        "sakura_dusk" => mk_theme!(
            "sakura_dusk", "樱羽暮色", "樱暮", false,
            "#17131C", "#1D1824", "#251F2E", "#2D2638",
            "#483B57", "#352C42", "#FAF2F6", "#CCBCD0", "#A997B1", "#3F344D",
            "#2D2537", "#3B3148", "#4A3D5A", "#F3E5EE",
            "#4ADEAC", "#17332C", "#F7BF6B", "#3D2C1A", "#FB7193", "#441D2A",
            "#D2A8FF", "#35244F", "#F49EC4", "#F9A8D4",
            "#322A3E", "#433852", "#3C291E", "#C08048", "#FDE0B5"
        ),
        "emerald_mist" => mk_theme!(
            "emerald_mist", "森屿青岚", "森屿", false,
            "#0F1817", "#131F1E", "#192927", "#203331",
            "#2D4A46", "#223A37", "#ECF7F4", "#A3C2BC", "#84ABA3", "#28413E",
            "#1E312E", "#28423E", "#32524D", "#D9F0EB",
            "#3FE0A8", "#12362B", "#F5C065", "#3A2D16", "#F87985", "#3F1E25",
            "#B8A1F8", "#2A2444", "#5EEAD4", "#F29CB8",
            "#223734", "#304B47", "#372A17", "#B88435", "#FBE0A8"
        ),
        "amber_espresso" => mk_theme!(
            "amber_espresso", "琥珀暖咖", "琥珀", false,
            "#171310", "#1E1814", "#261F1A", "#2F2620",
            "#4B3D32", "#392E25", "#F8F1E8", "#CAB9A8", "#AA9785", "#40342A",
            "#2F261F", "#3E3229", "#4E3F34", "#EFE2D3",
            "#4DD498", "#183326", "#F6BE5E", "#3F2D13", "#F67878", "#421F1F",
            "#C8A2F4", "#332544", "#F4B86A", "#F19AA8",
            "#342A23", "#473A30", "#3E2B14", "#C58632", "#FDE0A6"
        ),
        "cyber_slate" => mk_theme!(
            "cyber_slate", "星港石板", "星港", false,
            "#10151C", "#141B24", "#1B2430", "#222D3C",
            "#33465E", "#263548", "#EEF5FC", "#A2B7D0", "#869CB6", "#2C3D52",
            "#202C3B", "#2B3B4F", "#364A63", "#DCE8F5",
            "#2DD4BF", "#113331", "#FBBF24", "#3B2D14", "#FB7185", "#3F1B26",
            "#93A8FF", "#242A4C", "#67E8F9", "#F472B6",
            "#243244", "#33455C", "#392A16", "#BA802C", "#FCE09F"
        ),
        "nordic_frost" => mk_theme!(
            "nordic_frost", "极光霜白（浅色）", "霜白", true,
            "#E9EEF5", "#F1F5FA", "#FFFFFF", "#F4F7FC",
            "#B8C7DC", "#D5DFED", "#162030", "#43556E", "#53657E", "#CBD6E6",
            "#E7EEF8", "#D8E4F4", "#C7D8EE", "#1E2D42",
            "#047857", "#E4F6EF", "#B45309", "#FEF2DC", "#DC2626", "#FDE8EA",
            "#6D28D9", "#EFE9FD", "#0369A1", "#DB2777",
            "#DCE5F2", "#C7D3E4", "#FFF6E5", "#D98A2B", "#8C4A08"
        ),
        "peach_blossom" => mk_theme!(
            "peach_blossom", "晴空淡彩（浅色）", "晴空", true,
            "#F2ECEB", "#F8F3F2", "#FFFFFF", "#FAF5F6",
            "#D9C3C9", "#E9DADF", "#2A1F26", "#5B4953", "#6B5863", "#E2D1D7",
            "#F3E8EC", "#EBD9DF", "#E4CFD7", "#35252E",
            "#0E7C5A", "#E5F6F0", "#B85B0A", "#FEF3DE", "#D12F4E", "#FDE9ED",
            "#7C3AED", "#F3ECFE", "#156396", "#C95284",
            "#EADCE1", "#DAC7CE", "#FFF6E8", "#D48834", "#8A4C0E"
        ),
        _ => mk_theme!(
            "midnight_blue", "午夜星蓝（方案 B）", "星蓝", false,
            "#111827", "#151E30", "#1B263B", "#212E46",
            "#304364", "#243450", "#F1F5FB", "#A5B8D2", "#889FBD", "#2C3E5C",
            "#1F2C44", "#2A3C5C", "#32496E", "#DCE6F5",
            "#34D399", "#12342C", "#FBBF24", "#3A2C14", "#FB7185", "#3E1B26",
            "#A78BFA", "#2B214A", "#60D5FA", "#F48FB1",
            "#25334C", "#33435E", "#382817", "#B87A2A", "#FCD38D"
        ),
    }
}

pub fn get_next_theme_name(current: &str) -> &'static str {
    if let Some(idx) = THEME_ORDER.iter().position(|&k| k == current) {
        THEME_ORDER[(idx + 1) % THEME_ORDER.len()]
    } else {
        THEME_ORDER[0]
    }
}

pub fn ensure_readable_accent(accent: Rgb, bg: Rgb, is_light: bool, min_ratio: f64) -> Rgb {
    if accent.contrast_ratio(bg) >= min_ratio {
        return accent;
    }
    let target = if is_light {
        Rgb::from_hex("#111827")
    } else {
        Rgb::from_hex("#F8FAFC")
    };
    for step in 1..=12 {
        let cand = accent.blend(target, (step as f64) * 0.07);
        if cand.contrast_ratio(bg) >= min_ratio {
            return cand;
        }
    }
    accent.blend(target, 0.92)
}

pub fn resolve_effective_theme(
    theme_name: &str,
    accent_color: &str,
    wallpaper_tint: &str,
    border_style: &str,
) -> ThemePalette {
    let mut p = get_base_theme(theme_name);
    let acc_hex = normalize_hex_color(accent_color);
    let wp_hex = normalize_hex_color(wallpaper_tint);
    let bstyle = border_style.trim().to_ascii_lowercase();
    let light = p.is_light;

    if !wp_hex.is_empty() {
        let wp = Rgb::from_hex(&wp_hex);
        if light {
            p.panel_bg = p.panel_bg.blend(wp, 0.09);
            p.card_bg = p.card_bg.blend(wp, 0.04);
            p.card_alt_bg = p.card_alt_bg.blend(wp, 0.07);
            p.btn_bg = p.btn_bg.blend(wp, 0.12);
            p.btn_hover = p.btn_hover.blend(wp, 0.16);
            p.btn_active = p.btn_bg.blend(wp, 0.22);
            p.bar_track = p.panel_bg.blend(wp, 0.16);
            p.bar_dim = p.bar_track.blend(p.border, 0.35);
            p.border = p.border.blend(wp, 0.18);
            p.border_soft = p.border_soft.blend(wp, 0.14);
        } else {
            let dark_tint = wp.blend(Rgb::from_hex("#0E1117"), 0.65);
            p.window_bg = p.window_bg.blend(dark_tint, 0.12);
            p.panel_bg = p.panel_bg.blend(dark_tint, 0.28);
            p.card_bg = p.card_bg.blend(dark_tint, 0.22);
            p.card_alt_bg = p.card_alt_bg.blend(dark_tint, 0.24);
            p.btn_bg = p.btn_bg.blend(dark_tint, 0.26);
            p.btn_hover = p.btn_hover.blend(wp, 0.12);
            p.btn_active = p.btn_bg.blend(wp, 0.16);
            p.bar_track = p.bar_track.blend(dark_tint, 0.24);
            p.bar_dim = p.bar_track.blend(p.border, 0.30);
            p.border = p.border.blend(wp, 0.24);
            p.border_soft = p.border_soft.blend(wp, 0.16);
        }
    }

    if !acc_hex.is_empty() {
        let acc = Rgb::from_hex(&acc_hex);
        p.cyan = ensure_readable_accent(acc, p.card_bg, light, 4.5);
        let pink_base = Rgb::from_hex(if light { "#DB2777" } else { "#F472B6" });
        p.pink_accent = ensure_readable_accent(acc.blend(pink_base, 0.35), p.card_bg, light, 4.2);
        p.btn_active = p.btn_bg.blend(acc, if light { 0.18 } else { 0.20 });
    }

    p.cyan = ensure_readable_accent(p.cyan, p.card_bg, light, 4.5);
    p.cyan = ensure_readable_accent(p.cyan, p.btn_active, light, 4.5);

    match bstyle.as_str() {
        "accent" => {
            p.border = p.border.blend(p.cyan, if light { 0.45 } else { 0.55 });
            p.border_soft = p.border_soft.blend(p.cyan, if light { 0.22 } else { 0.28 });
        }
        "minimal" => {
            p.border = p.panel_bg.blend(p.border, 0.45);
            p.border_soft = p.card_bg.blend(p.border_soft, 0.40);
        }
        _ => {}
    }

    p
}

pub fn compute_steps_color(
    steps: usize,
    warn: usize,
    alert: usize,
    green: Rgb,
    red: Rgb,
    light_theme: bool,
) -> Rgb {
    if steps < warn {
        return green;
    }
    if steps >= alert {
        return red;
    }
    let span = alert.saturating_sub(warn).max(1) as f64;
    let frac = ((steps - warn) as f64 / span).clamp(0.0, 1.0);
    let mid = if light_theme {
        Rgb::from_hex("#B45309")
    } else {
        Rgb::from_hex("#FBBF24")
    };
    mid.blend(red, frac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v812_light_wcag_fallback_contrast_and_dark_tint_window_bg() {
        // Pure white custom accent on light theme card_bg must fall back to WCAG >= 4.5 readable contrast
        let light = resolve_effective_theme("nordic_frost", "#FFFFFF", "", "soft");
        assert!(
            light.cyan.contrast_ratio(light.card_bg) >= 4.5,
            "light theme accent contrast too low: {:.2}",
            light.cyan.contrast_ratio(light.card_bg)
        );
        // Dark wallpaper tint must also tint window_bg & bar_dim cleanly
        let base_dark = get_base_theme("obsidian_dark");
        let tinted = resolve_effective_theme("obsidian_dark", "", "#F48FB1", "soft");
        assert_ne!(tinted.window_bg, base_dark.window_bg);
        assert_ne!(tinted.bar_dim, base_dark.bar_dim);
    }
}
