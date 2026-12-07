"""Dedicated lightweight Appearance & Wallpaper Studio modal with live preview, rollback, and preset sharing."""

from __future__ import annotations

import json
import os
import stat
import tkinter as tk
from pathlib import Path
from tkinter import filedialog
from typing import Any, Callable, Dict, List, Optional, Tuple

from core.config_store import (
    APPEARANCE_PRESET_KEYS,
    DEFAULT_CONFIG,
    export_appearance_preset,
    parse_appearance_preset,
    sanitize_config,
)
from ui.drag_proxy import LightweightProxyDragger, resolve_root_hwnd
from ui.themes import (
    ACCENT_PRESETS,
    THEMES,
    THEME_ORDER,
    ensure_readable_accent,
    get_theme_short_label,
    is_light_theme,
    normalize_hex_color,
    resolve_effective_theme,
)
from ui.wallpaper import (
    PIL_AVAILABLE,
    WALLPAPER_ANCHORS,
    WALLPAPER_MODES,
    WALLPAPER_PRESETS,
    WALLPAPER_SOURCES,
    WallpaperManager,
    is_safe_wallpaper_path,
)

UI_FONT = "Microsoft YaHei UI"
MONO_FONT = "Consolas"

_BORDER_STYLE_OPTIONS: Tuple[Tuple[str, str], ...] = (
    ("soft", "柔和边框"),
    ("accent", "点缀描边"),
    ("minimal", "极简隐框"),
)

_DENSITY_OPTIONS: Tuple[Tuple[str, str], ...] = (
    ("compact", "紧凑"),
    ("normal", "标准"),
    ("relaxed", "舒展"),
)

_PREVIEW_KEYS: Tuple[str, ...] = APPEARANCE_PRESET_KEYS + ("wallpaper_path",)
_MAX_PRESET_JSON_BYTES = 256 * 1024
_FILE_ATTRIBUTE_REPARSE_POINT = 0x0400
_WIN_RESERVED_JSON_NAMES = frozenset(
    {"con", "prn", "aux", "nul", *(f"com{i}" for i in range(1, 10)), *(f"lpt{i}" for i in range(1, 10))}
)


class AppearanceStudioWindow:
    """Borderless opaque customization studio for themes, wallpapers, accents, and capsule layout.

    Zero reverse dependency on ``ui.capsule_app``: communicates strictly through callbacks.
    """

    def __init__(
        self,
        parent: tk.Tk,
        theme: Dict[str, str],
        get_config: Callable[[], Dict[str, Any]],
        on_save_patch: Callable[[Dict[str, Any]], Dict[str, Any]],
        on_preview_appearance: Optional[Callable[[Dict[str, Any]], None]] = None,
        on_drag_state_changed: Optional[Callable[[bool], None]] = None,
        on_closed: Optional[Callable[[], None]] = None,
        apply_rounding_fn: Optional[Callable[[int], None]] = None,
        screen_bounds_fn: Optional[Callable[[tk.Tk], Tuple[int, int, int, int]]] = None,
    ) -> None:
        self._parent = parent
        self.theme: Dict[str, str] = dict(theme)
        self._get_config = get_config
        self._on_save_patch = on_save_patch
        self._on_preview_appearance = on_preview_appearance
        self._on_drag_state_changed = on_drag_state_changed
        self._on_closed = on_closed
        self._apply_rounding_fn = apply_rounding_fn
        self._screen_bounds_fn = screen_bounds_fn

        self._initial_appearance: Dict[str, Any] = {}
        self._preview_dirty: bool = False
        self._committed: bool = False
        self._loading_form: bool = False
        self._dialog_open: bool = False
        self._dragging: bool = False
        self._closed: bool = False
        self._after_ids: List[str] = []
        self._preview_after_id: Optional[str] = None
        self._mini_wp_mgr = WallpaperManager()
        self._mini_photo: Any = None
        self._last_mini_sig: Optional[Tuple[Any, ...]] = None
        self._own_topmost: bool = bool((self._get_config() or {}).get("topmost", True)) if self._get_config is not None else True

        self.win = tk.Toplevel(parent)
        self.win.withdraw()
        self.win.title("外观与壁纸工作室")
        self.win.overrideredirect(True)
        self.win.resizable(False, False)
        self.win.attributes("-topmost", self._own_topmost)
        self.win.bind("<Escape>", lambda _e: self.close())
        self.win.bind("<FocusOut>", self._on_focus_out)
        self.win.protocol("WM_DELETE_WINDOW", self.close)

        self._dragger: Optional[LightweightProxyDragger] = LightweightProxyDragger(
            self.win,
            move_threshold=3,
            on_drag_start=self._on_dragger_started,
            on_drag_end=self._on_dragger_ended,
            on_drag_cancel=self._on_dragger_cancelled,
            size_provider=self._get_window_size,
            theme_provider=lambda: self.theme,
            title_provider=lambda: "🎨 外观与壁纸工作室",
            header_height_provider=self._get_header_height,
            screen_bounds_fn=self._screen_bounds_fn,
        )

        # Form state variables
        self._var_theme = tk.StringVar(master=self.win, value="midnight_blue")
        self._var_accent = tk.StringVar(master=self.win, value="")
        self._var_alpha_pct = tk.IntVar(master=self.win, value=95)
        self._var_border_style = tk.StringVar(master=self.win, value="soft")
        self._var_density = tk.StringVar(master=self.win, value="normal")
        self._var_subtitle = tk.StringVar(master=self.win, value="")

        self._var_wp_source = tk.StringVar(master=self.win, value="none")
        self._var_wp_preset = tk.StringVar(master=self.win, value="summer_sky")
        self._var_wp_path = tk.StringVar(master=self.win, value="")
        self._var_wp_mode = tk.StringVar(master=self.win, value="banner")
        self._var_wp_anchor = tk.StringVar(master=self.win, value="top")
        self._var_wp_blur = tk.IntVar(master=self.win, value=4)
        self._var_wp_dim = tk.IntVar(master=self.win, value=52)
        self._var_wp_tint = tk.BooleanVar(master=self.win, value=True)

        self._var_bar_tps = tk.BooleanVar(master=self.win, value=True)
        self._var_bar_fresh = tk.BooleanVar(master=self.win, value=True)
        self._var_bar_acc = tk.BooleanVar(master=self.win, value=True)
        self._var_bar_steps = tk.BooleanVar(master=self.win, value=True)

        # Widget registries for clean dynamic re-theming
        self._cards: List[tk.Frame] = []
        self._card_titles: List[tk.Label] = []
        self._sub_frames: List[tk.Frame] = []
        self._field_labels: List[tk.Label] = []
        self._hint_labels: List[tk.Label] = []
        self._entries: List[tk.Entry] = []
        self._checkbuttons: List[tk.Checkbutton] = []
        self._scales: List[tk.Scale] = []
        self._val_labels: List[tk.Label] = []
        self._small_btns: List[tk.Label] = []
        self._act_btns: Dict[str, tk.Label] = {}

        self._theme_cards: Dict[str, Tuple[tk.Frame, tk.Label, tk.Label]] = {}
        self._accent_btns: Dict[str, tk.Label] = {}
        self._border_btns: Dict[str, tk.Label] = {}
        self._density_btns: Dict[str, tk.Label] = {}
        self._wp_source_btns: Dict[str, tk.Label] = {}
        self._wp_preset_btns: Dict[str, tk.Label] = {}
        self._wp_mode_btns: Dict[str, tk.Label] = {}
        self._wp_anchor_btns: Dict[str, tk.Label] = {}

        self._surface = tk.Frame(self.win, padx=14, pady=11, highlightthickness=1)
        self._surface.pack(fill="both", expand=True)

        self._build_ui()
        self._load_from_config()
        self.apply_theme(self.theme)
        self._render_mini_preview()

    # ------------------------------------------------------------------ Helpers
    def _get_window_size(self) -> Tuple[int, int]:
        try:
            w = int(self.win.winfo_width())
            h = int(self.win.winfo_height())
            if w > 120 and h > 120:
                return (w, h)
        except tk.TclError:
            pass
        try:
            self.win.update_idletasks()
            return (
                max(820, int(self.win.winfo_reqwidth())),
                max(540, int(self.win.winfo_reqheight())),
            )
        except tk.TclError:
            return (840, 560)

    def _make_card(self, parent: tk.Widget, title: str) -> tk.Frame:
        card = tk.Frame(parent, padx=10, pady=8, highlightthickness=1)
        lbl_t = tk.Label(card, text=title, font=(UI_FONT, 9, "bold"), anchor="w")
        lbl_t.pack(fill="x", pady=(0, 6))
        self._cards.append(card)
        self._card_titles.append(lbl_t)
        return card

    def _make_row(self, parent: tk.Widget, pady: Tuple[int, int] = (0, 5)) -> tk.Frame:
        f = tk.Frame(parent)
        f.pack(fill="x", pady=pady)
        self._sub_frames.append(f)
        return f

    def _make_pill_group(
        self,
        parent: tk.Widget,
        options: Tuple[Tuple[str, str], ...],
        store: Dict[str, tk.Label],
        on_select: Callable[[str], None],
        *,
        padx: int = 7,
        pady: int = 2,
    ) -> tk.Frame:
        wrap = tk.Frame(parent)
        self._sub_frames.append(wrap)
        for idx, (key, txt) in enumerate(options):
            btn = tk.Label(wrap, text=txt, font=(UI_FONT, 8), padx=padx, pady=pady, cursor="hand2")
            btn.pack(side="left", padx=(4 if idx > 0 else 0, 0))
            btn.bind("<Button-1>", lambda _e, k=key: on_select(k))
            store[key] = btn
        return wrap

    def _make_checkbox(self, parent: tk.Widget, text: str, var: tk.BooleanVar) -> tk.Checkbutton:
        cb = tk.Checkbutton(
            parent,
            text=text,
            variable=var,
            command=self._on_any_control_changed,
            font=(UI_FONT, 8),
            anchor="w",
            bd=0,
            highlightthickness=0,
            cursor="hand2",
        )
        self._checkbuttons.append(cb)
        return cb

    # ------------------------------------------------------------------ UI Build
    def _build_ui(self) -> None:
        # Draggable header bar
        self._hdr = tk.Frame(self._surface)
        self._hdr.pack(fill="x", pady=(0, 8))

        self._btn_close = tk.Label(self._hdr, text="✕", font=(UI_FONT, 9, "bold"), padx=6, pady=1, cursor="hand2")
        self._btn_close.pack(side="right", padx=(6, 0))
        self._btn_close.bind("<Button-1>", lambda _e: self.close())

        self._btn_export = tk.Label(self._hdr, text="导出分享", font=(UI_FONT, 8), padx=7, pady=1, cursor="hand2", highlightthickness=1)
        self._btn_export.pack(side="right", padx=(4, 0))
        self._btn_export.bind("<Button-1>", lambda _e: self._export_preset())
        self._small_btns.append(self._btn_export)

        self._btn_import = tk.Label(self._hdr, text="导入预设", font=(UI_FONT, 8), padx=7, pady=1, cursor="hand2", highlightthickness=1)
        self._btn_import.pack(side="right")
        self._btn_import.bind("<Button-1>", lambda _e: self._import_preset())
        self._small_btns.append(self._btn_import)

        self._lbl_badge = tk.Label(self._hdr, text="🎨 个性化工作室", font=(UI_FONT, 8, "bold"), padx=6, pady=1)
        self._lbl_badge.pack(side="left", padx=(0, 6))
        self._lbl_title = tk.Label(self._hdr, text="主题 · 壁纸 · 外观定制", font=(UI_FONT, 10, "bold"), anchor="w")
        self._lbl_title.pack(side="left")
        self._lbl_sub = tk.Label(self._hdr, text="实时热预览，点取消无损还原", font=(UI_FONT, 8), anchor="w")
        self._lbl_sub.pack(side="left", padx=(8, 0))

        for w in (self._hdr, self._lbl_badge, self._lbl_title, self._lbl_sub):
            w.bind("<ButtonPress-1>", self._on_drag_start)
            w.bind("<B1-Motion>", self._on_drag_move)
            w.bind("<ButtonRelease-1>", self._on_drag_end)
        self._surface.bind("<ButtonPress-1>", self._on_surface_drag_start)
        self._surface.bind("<B1-Motion>", self._on_surface_drag_move)
        self._surface.bind("<ButtonRelease-1>", self._on_surface_drag_end)

        # Two-column workspace body
        self._body = tk.Frame(self._surface)
        self._body.pack(fill="both", expand=True, pady=(0, 8))
        self._body.grid_columnconfigure(0, weight=13)
        self._body.grid_columnconfigure(1, weight=10)
        self._body.grid_rowconfigure(0, weight=1)

        self._col_left = tk.Frame(self._body)
        self._col_left.grid(row=0, column=0, sticky="nsew", padx=(0, 6))
        self._col_right = tk.Frame(self._body)
        self._col_right.grid(row=0, column=1, sticky="nsew", padx=(6, 0))

        # --- Left Card 1: Themes & Accent ---
        c_theme = self._make_card(self._col_left, "✨ 精选主题与点缀色")
        c_theme.pack(fill="x", pady=(0, 8))

        theme_grid = tk.Frame(c_theme)
        theme_grid.pack(fill="x", pady=(0, 6))
        self._sub_frames.append(theme_grid)
        for ci in range(4):
            theme_grid.grid_columnconfigure(ci, weight=1, uniform="thgrid")
        for idx, tkey in enumerate(THEME_ORDER):
            tdef = THEMES[tkey]
            r, c = divmod(idx, 4)
            tile = tk.Frame(theme_grid, padx=6, pady=4, highlightthickness=1, cursor="hand2")
            tile.grid(row=r, column=c, sticky="ew", padx=2, pady=2)
            sw = tk.Label(
                tile,
                text="●",
                font=(UI_FONT, 9),
                fg=tdef["cyan"],
                bg=tdef["card_bg"],
                cursor="hand2",
            )
            sw.pack(side="left", padx=(0, 4))
            lbl = tk.Label(
                tile,
                text=get_theme_short_label(tkey) + ("·浅" if tdef.get("tone") == "light" else ""),
                font=(UI_FONT, 8),
                fg=tdef["text_primary"],
                bg=tdef["card_bg"],
                anchor="w",
                cursor="hand2",
            )
            lbl.pack(side="left", fill="x", expand=True)
            for w in (tile, sw, lbl):
                w.bind("<Button-1>", lambda _e, k=tkey: self._select_theme(k))
            self._theme_cards[tkey] = (tile, sw, lbl)

        # Accent presets row
        acc_row = self._make_row(c_theme, pady=(2, 4))
        lbl_acc = tk.Label(acc_row, text="点缀色", font=(UI_FONT, 8), anchor="w")
        lbl_acc.pack(side="left", padx=(0, 6))
        self._field_labels.append(lbl_acc)
        for hex_val, name in ACCENT_PRESETS:
            txt = "默认" if not hex_val else "●"
            btn = tk.Label(
                acc_row,
                text=txt,
                font=(UI_FONT, 8 if not hex_val else 10, "bold"),
                padx=5 if not hex_val else 4,
                pady=1,
                cursor="hand2",
                highlightthickness=1,
            )
            btn.pack(side="left", padx=(0, 3))
            btn.bind("<Button-1>", lambda _e, h=hex_val: self._select_accent(h))
            self._accent_btns[hex_val] = btn

        self._btn_extract_accent = tk.Label(
            acc_row,
            text="壁纸取色",
            font=(UI_FONT, 8),
            padx=6,
            pady=1,
            cursor="hand2",
            highlightthickness=1,
        )
        self._btn_extract_accent.pack(side="right")
        self._btn_extract_accent.bind("<Button-1>", lambda _e: self._extract_accent_from_wallpaper())
        self._small_btns.append(self._btn_extract_accent)

        # Custom hex + opacity + border style
        hex_row = self._make_row(c_theme, pady=(0, 5))
        lbl_hex = tk.Label(hex_row, text="自定义色值", font=(UI_FONT, 8), anchor="w")
        lbl_hex.pack(side="left", padx=(0, 6))
        self._field_labels.append(lbl_hex)
        self._ent_accent = tk.Entry(hex_row, textvariable=self._var_accent, font=(MONO_FONT, 8), width=9, bd=0, highlightthickness=1)
        self._ent_accent.pack(side="left")
        self._ent_accent.bind("<Return>", lambda _e: self._apply_accent_entry())
        self._ent_accent.bind("<FocusOut>", lambda _e: self._apply_accent_entry())
        self._entries.append(self._ent_accent)

        self._btn_apply_hex = tk.Label(hex_row, text="应用", font=(UI_FONT, 8), padx=6, pady=1, cursor="hand2", highlightthickness=1)
        self._btn_apply_hex.pack(side="left", padx=(4, 10))
        self._btn_apply_hex.bind("<Button-1>", lambda _e: self._apply_accent_entry())
        self._small_btns.append(self._btn_apply_hex)

        lbl_bd = tk.Label(hex_row, text="边框", font=(UI_FONT, 8), anchor="w")
        lbl_bd.pack(side="left", padx=(0, 4))
        self._field_labels.append(lbl_bd)
        self._make_pill_group(hex_row, _BORDER_STYLE_OPTIONS, self._border_btns, self._select_border_style, padx=6).pack(side="right")

        alpha_row = self._make_row(c_theme, pady=(0, 0))
        lbl_al = tk.Label(alpha_row, text="窗口透明度", font=(UI_FONT, 8), anchor="w")
        lbl_al.pack(side="left")
        self._field_labels.append(lbl_al)
        self._lbl_alpha_val = tk.Label(alpha_row, text="95%", font=(MONO_FONT, 8, "bold"), width=4, anchor="e")
        self._lbl_alpha_val.pack(side="right")
        self._val_labels.append(self._lbl_alpha_val)
        self._scale_alpha = tk.Scale(
            alpha_row,
            from_=72,
            to=100,
            orient="horizontal",
            resolution=1,
            showvalue=False,
            variable=self._var_alpha_pct,
            command=self._on_slider_changed,
            length=220,
            sliderlength=14,
            width=10,
            bd=0,
            relief="flat",
            sliderrelief="flat",
            highlightthickness=0,
            cursor="hand2",
        )
        self._scale_alpha.pack(side="right", padx=(8, 6))
        self._scales.append(self._scale_alpha)

        # --- Left Card 2: Wallpaper Studio ---
        c_wp = self._make_card(self._col_left, "🖼 展开面板壁纸引擎")
        c_wp.pack(fill="both", expand=True)

        src_row = self._make_row(c_wp, pady=(0, 5))
        lbl_src = tk.Label(src_row, text="壁纸来源", font=(UI_FONT, 8), anchor="w")
        lbl_src.pack(side="left")
        self._field_labels.append(lbl_src)
        self._make_pill_group(src_row, WALLPAPER_SOURCES, self._wp_source_btns, self._select_wp_source).pack(side="right")

        # Built-in presets row
        pre_row = self._make_row(c_wp, pady=(0, 5))
        lbl_pre = tk.Label(pre_row, text="内置画作", font=(UI_FONT, 8), anchor="w")
        lbl_pre.pack(side="left")
        self._field_labels.append(lbl_pre)
        pre_opts = tuple((k, lbl) for k, lbl, _ in WALLPAPER_PRESETS)
        self._make_pill_group(pre_row, pre_opts, self._wp_preset_btns, self._select_wp_preset, padx=6).pack(side="right")

        # Local file picker row
        file_row = self._make_row(c_wp, pady=(0, 5))
        lbl_file = tk.Label(file_row, text="本地图片", font=(UI_FONT, 8), anchor="w")
        lbl_file.pack(side="left", padx=(0, 6))
        self._field_labels.append(lbl_file)
        self._btn_clear_wp = tk.Label(file_row, text="清除", font=(UI_FONT, 8), padx=6, pady=1, cursor="hand2", highlightthickness=1)
        self._btn_clear_wp.pack(side="right", padx=(4, 0))
        self._btn_clear_wp.bind("<Button-1>", lambda _e: self._clear_local_wallpaper())
        self._small_btns.append(self._btn_clear_wp)

        self._btn_pick_wp = tk.Label(file_row, text="选择图片…", font=(UI_FONT, 8), padx=7, pady=1, cursor="hand2", highlightthickness=1)
        self._btn_pick_wp.pack(side="right", padx=(4, 0))
        self._btn_pick_wp.bind("<Button-1>", lambda _e: self._pick_local_wallpaper())
        self._small_btns.append(self._btn_pick_wp)

        self._ent_wp_path = tk.Entry(file_row, textvariable=self._var_wp_path, font=(MONO_FONT, 8), bd=0, highlightthickness=1)
        self._ent_wp_path.pack(side="left", fill="x", expand=True)
        self._ent_wp_path.bind("<Return>", lambda _e: self._on_local_path_committed())
        self._ent_wp_path.bind("<FocusOut>", lambda _e: self._on_local_path_committed())
        self._entries.append(self._ent_wp_path)

        # Layout mode & anchor
        mode_row = self._make_row(c_wp, pady=(0, 5))
        lbl_mode = tk.Label(mode_row, text="展示方式", font=(UI_FONT, 8), anchor="w")
        lbl_mode.pack(side="left")
        self._field_labels.append(lbl_mode)
        self._make_pill_group(mode_row, WALLPAPER_MODES, self._wp_mode_btns, self._select_wp_mode, padx=6).pack(side="right")

        anc_row = self._make_row(c_wp, pady=(0, 5))
        lbl_anc = tk.Label(anc_row, text="裁切重心", font=(UI_FONT, 8), anchor="w")
        lbl_anc.pack(side="left")
        self._field_labels.append(lbl_anc)
        self._make_pill_group(anc_row, WALLPAPER_ANCHORS, self._wp_anchor_btns, self._select_wp_anchor, padx=6).pack(side="right")

        # Blur & dim sliders
        blur_row = self._make_row(c_wp, pady=(0, 4))
        lbl_bl = tk.Label(blur_row, text="壁纸柔焦模糊", font=(UI_FONT, 8), anchor="w")
        lbl_bl.pack(side="left")
        self._field_labels.append(lbl_bl)
        self._lbl_blur_val = tk.Label(blur_row, text="4px", font=(MONO_FONT, 8, "bold"), width=5, anchor="e")
        self._lbl_blur_val.pack(side="right")
        self._val_labels.append(self._lbl_blur_val)
        self._scale_blur = tk.Scale(
            blur_row,
            from_=0,
            to=16,
            orient="horizontal",
            resolution=1,
            showvalue=False,
            variable=self._var_wp_blur,
            command=self._on_slider_changed,
            length=210,
            sliderlength=14,
            width=10,
            bd=0,
            relief="flat",
            sliderrelief="flat",
            highlightthickness=0,
            cursor="hand2",
        )
        self._scale_blur.pack(side="right", padx=(8, 6))
        self._scales.append(self._scale_blur)

        dim_row = self._make_row(c_wp, pady=(0, 4))
        lbl_dm = tk.Label(dim_row, text="文字可读遮罩", font=(UI_FONT, 8), anchor="w")
        lbl_dm.pack(side="left")
        self._field_labels.append(lbl_dm)
        self._lbl_dim_val = tk.Label(dim_row, text="52%", font=(MONO_FONT, 8, "bold"), width=5, anchor="e")
        self._lbl_dim_val.pack(side="right")
        self._val_labels.append(self._lbl_dim_val)
        self._scale_dim = tk.Scale(
            dim_row,
            from_=15,
            to=88,
            orient="horizontal",
            resolution=1,
            showvalue=False,
            variable=self._var_wp_dim,
            command=self._on_slider_changed,
            length=210,
            sliderlength=14,
            width=10,
            bd=0,
            relief="flat",
            sliderrelief="flat",
            highlightthickness=0,
            cursor="hand2",
        )
        self._scale_dim.pack(side="right", padx=(8, 6))
        self._scales.append(self._scale_dim)

        self._make_checkbox(c_wp, "卡片与边框自动融合壁纸主色调（保持文字高对比）", self._var_wp_tint).pack(fill="x", pady=(2, 0))

        # --- Right Card 1: Live Mini Visual Preview ---
        c_prev = self._make_card(self._col_right, "👁 效果实时预览")
        c_prev.pack(fill="x", pady=(0, 8))

        self._preview_canvas = tk.Canvas(c_prev, width=330, height=204, highlightthickness=1, bd=0)
        self._preview_canvas.pack(fill="x")
        self._preview_canvas.bind("<Configure>", lambda _e: self._render_mini_preview())

        lbl_prev_hint = tk.Label(
            c_prev,
            text="展开主面板即可看到完整高清实景，顶栏始终保持轻量独立流畅拖拽",
            font=(UI_FONT, 7),
            anchor="w",
        )
        lbl_prev_hint.pack(fill="x", pady=(5, 0))
        self._hint_labels.append(lbl_prev_hint)

        # --- Right Card 2: Capsule Modules, Density & Personal Signature ---
        c_cap = self._make_card(self._col_right, "🧩 顶栏胶囊与版式细节")
        c_cap.pack(fill="both", expand=True)

        den_row = self._make_row(c_cap, pady=(0, 6))
        lbl_den = tk.Label(den_row, text="界面视觉密度", font=(UI_FONT, 8), anchor="w")
        lbl_den.pack(side="left")
        self._field_labels.append(lbl_den)
        self._make_pill_group(den_row, _DENSITY_OPTIONS, self._density_btns, self._select_density).pack(side="right")

        lbl_seg = tk.Label(c_cap, text="顶栏胶囊显示模块（按需精简顶栏长度）", font=(UI_FONT, 8), anchor="w")
        lbl_seg.pack(fill="x", pady=(0, 4))
        self._field_labels.append(lbl_seg)

        seg_grid = tk.Frame(c_cap)
        seg_grid.pack(fill="x", pady=(0, 6))
        self._sub_frames.append(seg_grid)
        seg_grid.grid_columnconfigure(0, weight=1)
        seg_grid.grid_columnconfigure(1, weight=1)
        self._make_checkbox(seg_grid, "实时速度 (t/s)", self._var_bar_tps).grid(row=0, column=0, sticky="w", pady=1)
        self._make_checkbox(seg_grid, "大上下文保鲜", self._var_bar_fresh).grid(row=0, column=1, sticky="w", pady=1)
        self._make_checkbox(seg_grid, "账号与额度", self._var_bar_acc).grid(row=1, column=0, sticky="w", pady=1)
        self._make_checkbox(seg_grid, "近24h步数", self._var_bar_steps).grid(row=1, column=1, sticky="w", pady=1)

        lbl_sig = tk.Label(c_cap, text="专属面板签名（选填，最多 28 字）", font=(UI_FONT, 8), anchor="w")
        lbl_sig.pack(fill="x", pady=(2, 3))
        self._field_labels.append(lbl_sig)
        self._ent_subtitle = tk.Entry(c_cap, textvariable=self._var_subtitle, font=(UI_FONT, 8), bd=0, highlightthickness=1)
        self._ent_subtitle.pack(fill="x", pady=(0, 4))
        self._ent_subtitle.bind("<KeyRelease>", lambda _e: self._schedule_preview())
        self._entries.append(self._ent_subtitle)

        lbl_sig_hint = tk.Label(
            c_cap,
            text="展示在展开面板顶部或壁纸横幅左下角，支持点击右上角「导出分享」传给好友",
            font=(UI_FONT, 7),
            anchor="w",
            wraplength=340,
            justify="left",
        )
        lbl_sig_hint.pack(fill="x")
        self._hint_labels.append(lbl_sig_hint)

        # Feedback strip & Bottom actions
        self._lbl_feedback = tk.Label(
            self._surface,
            text="准备就绪 · 可自由搭配主题、壁纸与点缀色，随时一键导出分享给朋友",
            font=(UI_FONT, 8),
            anchor="w",
            padx=8,
            pady=5,
            highlightthickness=1,
        )
        self._lbl_feedback.pack(fill="x", pady=(0, 8))

        self._act_row = tk.Frame(self._surface)
        self._act_row.pack(fill="x")
        actions = [
            ("reset", "恢复默认外观", self._handle_reset_defaults),
            ("cancel", "取消", self.close),
            ("save", "保存并应用", self._handle_save),
        ]
        for idx, (k, txt, cmd) in enumerate(actions):
            self._act_row.grid_columnconfigure(idx, weight=2 if k == "save" else 1, uniform="appact")
            btn = tk.Label(
                self._act_row,
                text=txt,
                font=(UI_FONT, 8, "bold" if k == "save" else "normal"),
                padx=8,
                pady=5,
                cursor="hand2",
                highlightthickness=1,
            )
            btn.grid(row=0, column=idx, sticky="ew", padx=(0 if idx == 0 else 5, 0 if idx == 2 else 5))
            btn.bind("<Button-1>", lambda _e, fn=cmd: fn())
            btn.bind("<Enter>", lambda _e, b=btn: b.configure(bg=self.theme["btn_hover"]))
            btn.bind("<Leave>", lambda _e, b=btn: b.configure(bg=self.theme["btn_bg"]))
            self._act_btns[k] = btn

    # ------------------------------------------------------------------ Form State
    def _extract_appearance_dict(self, cfg: Dict[str, Any]) -> Dict[str, Any]:
        clean = sanitize_config(cfg)
        return {k: clean[k] for k in _PREVIEW_KEYS}

    def _load_from_config(self) -> None:
        raw_cfg = dict(self._get_config() or {}) if self._get_config is not None else {}
        app_cfg = self._extract_appearance_dict(raw_cfg)
        self._initial_appearance = dict(app_cfg)
        self._apply_dict_to_vars(app_cfg)
        self._preview_dirty = False
        self._committed = False

    def _apply_dict_to_vars(self, data: Dict[str, Any]) -> None:
        self._loading_form = True
        try:
            self._var_theme.set(str(data.get("theme", "midnight_blue")))
            self._var_accent.set(str(data.get("accent_color", "")))
            alpha_pct = int(round(max(0.72, min(1.0, float(data.get("window_alpha", 0.95)))) * 100))
            self._var_alpha_pct.set(alpha_pct)
            self._lbl_alpha_val.configure(text=f"{alpha_pct}%")
            self._var_border_style.set(str(data.get("border_style", "soft")))
            self._var_density.set(str(data.get("ui_density", "normal")))
            self._var_subtitle.set(str(data.get("custom_subtitle", "")))

            self._var_wp_source.set(str(data.get("wallpaper_source", "none")))
            self._var_wp_preset.set(str(data.get("wallpaper_preset", "summer_sky")))
            self._var_wp_path.set(str(data.get("wallpaper_path", "")))
            self._var_wp_mode.set(str(data.get("wallpaper_mode", "banner")))
            self._var_wp_anchor.set(str(data.get("wallpaper_anchor", "top")))
            blur = int(data.get("wallpaper_blur", 4))
            dim = int(data.get("wallpaper_dim", 52))
            self._var_wp_blur.set(blur)
            self._var_wp_dim.set(dim)
            self._lbl_blur_val.configure(text=f"{blur}px")
            self._lbl_dim_val.configure(text=f"{dim}%")
            self._var_wp_tint.set(bool(data.get("wallpaper_tint_cards", True)))

            self._var_bar_tps.set(bool(data.get("bar_show_tps", True)))
            self._var_bar_fresh.set(bool(data.get("bar_show_freshness", True)))
            self._var_bar_acc.set(bool(data.get("bar_show_account", True)))
            self._var_bar_steps.set(bool(data.get("bar_show_steps", True)))
        finally:
            self._loading_form = False
        self._refresh_option_pills()

    def _build_patch_from_form(self) -> Dict[str, Any]:
        raw_acc = self._var_accent.get().strip()
        acc_clean = normalize_hex_color(raw_acc)
        if raw_acc and not acc_clean:
            raise ValueError("自定义点缀色格式应为 #RRGGBB（例如 #60D5FA）")
        wp_src = self._var_wp_source.get()
        wp_path = self._var_wp_path.get().strip()
        if wp_src == "file":
            if not wp_path:
                raise ValueError("已选择「本地图片壁纸」，请先点击「选择图片…」挑一张本地图片")
            ok, err = is_safe_wallpaper_path(wp_path)
            if not ok:
                raise ValueError(f"本地壁纸无效：{err}")
        raw = {
            "theme": self._var_theme.get(),
            "accent_color": acc_clean,
            "window_alpha": round(max(72, min(100, int(self._var_alpha_pct.get()))) / 100.0, 2),
            "border_style": self._var_border_style.get(),
            "ui_density": self._var_density.get(),
            "custom_subtitle": self._var_subtitle.get(),
            "wallpaper_source": wp_src,
            "wallpaper_preset": self._var_wp_preset.get(),
            "wallpaper_path": wp_path,
            "wallpaper_mode": self._var_wp_mode.get(),
            "wallpaper_anchor": self._var_wp_anchor.get(),
            "wallpaper_blur": int(self._var_wp_blur.get()),
            "wallpaper_dim": int(self._var_wp_dim.get()),
            "wallpaper_tint_cards": bool(self._var_wp_tint.get()),
            "bar_show_tps": bool(self._var_bar_tps.get()),
            "bar_show_freshness": bool(self._var_bar_fresh.get()),
            "bar_show_account": bool(self._var_bar_acc.get()),
            "bar_show_steps": bool(self._var_bar_steps.get()),
        }
        return self._extract_appearance_dict(raw)

    def _safe_preview_patch(self) -> Dict[str, Any]:
        raw_acc = normalize_hex_color(self._var_accent.get().strip())
        wp_src = self._var_wp_source.get()
        wp_path = self._var_wp_path.get().strip()
        if wp_src == "file":
            ok, _err = is_safe_wallpaper_path(wp_path)
            if not ok:
                wp_src = "none"
        raw = {
            "theme": self._var_theme.get(),
            "accent_color": raw_acc,
            "window_alpha": round(max(72, min(100, int(self._var_alpha_pct.get()))) / 100.0, 2),
            "border_style": self._var_border_style.get(),
            "ui_density": self._var_density.get(),
            "custom_subtitle": self._var_subtitle.get(),
            "wallpaper_source": wp_src,
            "wallpaper_preset": self._var_wp_preset.get(),
            "wallpaper_path": wp_path,
            "wallpaper_mode": self._var_wp_mode.get(),
            "wallpaper_anchor": self._var_wp_anchor.get(),
            "wallpaper_blur": int(self._var_wp_blur.get()),
            "wallpaper_dim": int(self._var_wp_dim.get()),
            "wallpaper_tint_cards": bool(self._var_wp_tint.get()),
            "bar_show_tps": bool(self._var_bar_tps.get()),
            "bar_show_freshness": bool(self._var_bar_fresh.get()),
            "bar_show_account": bool(self._var_bar_acc.get()),
            "bar_show_steps": bool(self._var_bar_steps.get()),
        }
        return self._extract_appearance_dict(raw)

    # ------------------------------------------------------------------ Interactive Handlers
    def _set_feedback(self, text: str, tone: str = "muted") -> None:
        if self._closed:
            return
        color = self.theme["text_secondary"]
        if tone == "ok":
            color = self.theme["green"]
        elif tone == "warn":
            color = self.theme["orange"]
        elif tone == "error":
            color = self.theme["red"]
        try:
            self._lbl_feedback.configure(text=text, fg=color)
        except tk.TclError:
            pass

    def _schedule_preview(self, *, immediate: bool = False) -> None:
        if self._loading_form or self._closed:
            return
        self._preview_dirty = True
        if self._preview_after_id is not None:
            try:
                self.win.after_cancel(self._preview_after_id)
            except tk.TclError:
                pass
            self._preview_after_id = None
        if immediate:
            self._emit_live_preview()
        else:
            try:
                self._preview_after_id = self.win.after(40, self._emit_live_preview)
            except tk.TclError:
                pass

    def _emit_live_preview(self) -> None:
        self._preview_after_id = None
        if self._closed:
            return
        patch = self._safe_preview_patch()
        wp_tint = ""
        if patch["wallpaper_tint_cards"] and patch["wallpaper_source"] != "none":
            wp_tint = self._mini_wp_mgr.extract_accent(
                patch["wallpaper_source"],
                patch["wallpaper_preset"],
                patch["wallpaper_path"],
                light_theme=is_light_theme(THEMES.get(patch["theme"], THEMES["midnight_blue"])),
            )
        eff_theme = resolve_effective_theme(
            patch["theme"],
            accent_color=patch["accent_color"],
            wallpaper_tint=wp_tint,
            border_style=patch["border_style"],
        )
        self.apply_theme(eff_theme)
        self._render_mini_preview(patch, eff_theme)
        if self._on_preview_appearance is not None:
            try:
                self._on_preview_appearance(patch)
            except Exception:
                pass

    def _on_any_control_changed(self) -> None:
        if self._loading_form or self._closed:
            return
        self._refresh_option_pills()
        self._schedule_preview(immediate=True)

    def _on_slider_changed(self, _val: str) -> None:
        if self._loading_form or self._closed:
            return
        try:
            self._lbl_alpha_val.configure(text=f"{int(self._var_alpha_pct.get())}%")
            self._lbl_blur_val.configure(text=f"{int(self._var_wp_blur.get())}px")
            self._lbl_dim_val.configure(text=f"{int(self._var_wp_dim.get())}%")
        except tk.TclError:
            pass
        self._schedule_preview(immediate=False)

    def _select_theme(self, key: str) -> None:
        self._var_theme.set(key)
        self._on_any_control_changed()

    def _select_accent(self, hex_val: str) -> None:
        self._var_accent.set(hex_val)
        self._on_any_control_changed()

    def _apply_accent_entry(self) -> None:
        if self._loading_form or self._closed:
            return
        raw = self._var_accent.get().strip()
        if not raw:
            self._var_accent.set("")
            self._on_any_control_changed()
            return
        norm = normalize_hex_color(raw)
        if not norm:
            self._set_feedback("色值格式应为 #RRGGBB（例如 #60D5FA 或 #F48FB1）", "error")
            return
        self._var_accent.set(norm)
        self._set_feedback(f"已预览点缀色 {norm}（已自动校验对比度）", "ok")
        self._on_any_control_changed()

    def _extract_accent_from_wallpaper(self) -> None:
        src = self._var_wp_source.get()
        if src == "none":
            self._set_feedback("请先选择一款内置壁纸或本地图片，再一键提取配色", "warn")
            return
        acc = self._mini_wp_mgr.extract_accent(
            src,
            self._var_wp_preset.get(),
            self._var_wp_path.get().strip(),
            light_theme=is_light_theme(THEMES.get(self._var_theme.get(), THEMES["midnight_blue"])),
        )
        if not acc:
            self._set_feedback(self._mini_wp_mgr.last_error or "未能从当前壁纸提取到有效主色", "warn")
            return
        self._var_accent.set(acc)
        self._set_feedback(f"已从当前壁纸智能提取主色 {acc} ✨", "ok")
        self._on_any_control_changed()

    def _select_border_style(self, key: str) -> None:
        self._var_border_style.set(key)
        self._on_any_control_changed()

    def _select_density(self, key: str) -> None:
        self._var_density.set(key)
        self._on_any_control_changed()

    def _select_wp_source(self, key: str) -> None:
        self._var_wp_source.set(key)
        self._on_any_control_changed()

    def _select_wp_preset(self, key: str) -> None:
        self._var_wp_preset.set(key)
        if self._var_wp_source.get() != "preset":
            self._var_wp_source.set("preset")
        self._on_any_control_changed()

    def _select_wp_mode(self, key: str) -> None:
        self._var_wp_mode.set(key)
        if self._var_wp_source.get() == "none":
            self._var_wp_source.set("preset")
        self._on_any_control_changed()

    def _select_wp_anchor(self, key: str) -> None:
        self._var_wp_anchor.set(key)
        self._on_any_control_changed()

    def _on_local_path_committed(self) -> None:
        if self._loading_form or self._closed:
            return
        path = self._var_wp_path.get().strip()
        if not path:
            return
        ok, err = is_safe_wallpaper_path(path)
        if not ok:
            self._set_feedback(f"图片不可用：{err}", "error")
            return
        self._var_wp_source.set("file")
        self._set_feedback(f"已加载本地壁纸：{Path(path).name}", "ok")
        self._on_any_control_changed()

    def sync_topmost(self, topmost: bool) -> None:
        if self._closed:
            return
        self._own_topmost = bool(topmost)
        if not self._dialog_open:
            try:
                self.win.attributes("-topmost", self._own_topmost)
            except tk.TclError:
                pass

    def _run_file_dialog(self, fn: Callable[[], Any]) -> Any:
        """Temporarily yield topmost before opening a native Windows IFileDialog so it is never buried."""
        if self._closed or self._dialog_open:
            return None
        self._dialog_open = True
        try:
            try:
                self.win.attributes("-topmost", False)
            except tk.TclError:
                pass
            return fn()
        finally:
            self._dialog_open = False
            if not self._closed:
                try:
                    self.win.attributes("-topmost", self._own_topmost)
                    self.win.lift()
                except tk.TclError:
                    pass

    def _pick_local_wallpaper(self) -> None:
        if self._closed or self._dialog_open:
            return
        init_dir = ""
        cur = self._var_wp_path.get().strip()
        if cur:
            p = Path(cur).parent
            if p.is_dir():
                init_dir = str(p)
        chosen = self._run_file_dialog(
            lambda: filedialog.askopenfilename(
                parent=self.win,
                title="选择本地壁纸图片（支持 PNG / JPG / WEBP / BMP）",
                initialdir=init_dir or None,
                filetypes=[
                    ("图片文件", "*.png;*.jpg;*.jpeg;*.webp;*.bmp"),
                    ("所有文件", "*.*"),
                ],
            )
        )
        if not chosen or self._closed:
            return
        ok, err = is_safe_wallpaper_path(chosen)
        if not ok:
            self._set_feedback(f"无法使用所选图片：{err}", "error")
            return
        self._var_wp_path.set(chosen)
        self._var_wp_source.set("file")
        self._set_feedback(f"已选本地壁纸：{Path(chosen).name}（可点「壁纸取色」自动配色）", "ok")
        self._on_any_control_changed()

    def _clear_local_wallpaper(self) -> None:
        self._var_wp_path.set("")
        if self._var_wp_source.get() == "file":
            self._var_wp_source.set("none")
        self._set_feedback("已清除本地壁纸路径", "muted")
        self._on_any_control_changed()

    def _export_preset(self) -> None:
        if self._closed or self._dialog_open:
            return
        try:
            patch = self._build_patch_from_form()
        except ValueError as exc:
            self._set_feedback(str(exc), "error")
            return
        payload = export_appearance_preset(patch, include_local_wallpaper_path=False)
        dest = self._run_file_dialog(
            lambda: filedialog.asksaveasfilename(
                parent=self.win,
                title="导出外观配置预设（可发给好友一键导入）",
                defaultextension=".json",
                initialfile=f"antigravity-theme-{patch['theme']}.json",
                filetypes=[("JSON 外观预设", "*.json")],
            )
        )
        if not dest or self._closed:
            return
        try:
            Path(dest).write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        except OSError as exc:
            self._set_feedback(f"导出失败：{exc}", "error")
            return
        self._set_feedback(f"已导出外观预设：{Path(dest).name}（已自动剔除本机隐私路径）", "ok")

    @staticmethod
    def _validate_preset_json_file(path_str: str) -> None:
        text = str(path_str or "").strip()
        if not text or "\x00" in text or text.startswith("\\\\") or text.startswith("//"):
            raise ValueError("不支持网络共享或非法路径")
        p = Path(text)
        for part in p.parts:
            seg = part.rstrip("\\/").split(".", 1)[0].strip().lower()
            if seg in _WIN_RESERVED_JSON_NAMES:
                raise ValueError("不支持系统保留设备名")
        lst = os.lstat(text)
        if stat.S_ISLNK(lst.st_mode) or (os.name == "nt" and (getattr(lst, "st_file_attributes", 0) & _FILE_ATTRIBUTE_REPARSE_POINT)):
            raise ValueError("不支持导入符号链接文件")
        if not stat.S_ISREG(lst.st_mode):
            raise ValueError("目标不是普通 JSON 文件")
        if lst.st_size <= 0 or lst.st_size > _MAX_PRESET_JSON_BYTES:
            raise ValueError("预设文件体积异常（限制 256KB 以内）")

    def _import_preset(self) -> None:
        if self._closed or self._dialog_open:
            return
        src = self._run_file_dialog(
            lambda: filedialog.askopenfilename(
                parent=self.win,
                title="导入好友分享的外观配置预设 (.json)",
                filetypes=[("JSON 外观预设", "*.json"), ("所有文件", "*.*")],
            )
        )
        if not src or self._closed:
            return
        try:
            self._validate_preset_json_file(src)
            raw = json.loads(Path(src).read_text(encoding="utf-8"))
            had_file_src = isinstance(raw, dict) and raw.get("wallpaper_source") == "file"
            parsed = parse_appearance_preset(raw)
        except Exception as exc:
            self._set_feedback(f"导入失败：{exc}", "error")
            return
        merged = self._safe_preview_patch()
        merged.update(parsed)
        self._apply_dict_to_vars(merged)
        if had_file_src:
            self._set_feedback(f"已导入 {Path(src).name}（已安全忽略他机本地壁纸路径，切换为内置画作）", "ok")
        else:
            self._set_feedback(f"已导入预设：{Path(src).name}，点「保存并应用」正式生效", "ok")
        self._schedule_preview(immediate=True)

    def _handle_reset_defaults(self) -> None:
        defaults = self._extract_appearance_dict(DEFAULT_CONFIG)
        self._apply_dict_to_vars(defaults)
        self._set_feedback("已恢复默认外观（午夜星蓝 + 无壁纸），点「保存并应用」生效", "ok")
        self._schedule_preview(immediate=True)

    def _handle_save(self) -> None:
        if self._closed:
            return
        try:
            patch = self._build_patch_from_form()
        except ValueError as exc:
            self._set_feedback(str(exc), "error")
            return
        if self._on_save_patch is not None:
            try:
                saved = self._on_save_patch(patch) or patch
            except Exception as exc:
                self._set_feedback(f"保存失败：{exc}", "error")
                return
            self._initial_appearance = self._extract_appearance_dict(saved)
        else:
            self._initial_appearance = dict(patch)
        self._committed = True
        self._preview_dirty = False
        self.close()

    # ------------------------------------------------------------------ Mini Live Preview Canvas
    def _render_mini_preview(
        self,
        patch: Optional[Dict[str, Any]] = None,
        eff_theme: Optional[Dict[str, str]] = None,
    ) -> None:
        if self._closed:
            return
        cv = self._preview_canvas
        try:
            if not cv.winfo_exists():
                return
        except tk.TclError:
            return
        p = patch if patch is not None else self._safe_preview_patch()
        t = eff_theme if eff_theme is not None else self.theme
        w = max(320, int(cv.winfo_width() or 330))
        h = max(190, int(cv.winfo_height() or 204))
        mini_sig = (w, h, tuple(sorted(p.items())), t.get("panel_bg"), t.get("card_bg"), t.get("cyan"), t.get("border"))
        if self._last_mini_sig == mini_sig:
            return
        self._last_mini_sig = mini_sig
        cv.delete("all")
        cv.configure(bg=t["panel_bg"], highlightbackground=t["border"], highlightcolor=t["border"])

        # Top mini collapsed capsule bar
        bar_h = 24
        cv.create_rectangle(0, 0, w, bar_h, fill=t["panel_bg"], outline="")
        cv.create_line(0, bar_h, w, bar_h, fill=t["border_soft"])
        cv.create_oval(9, 8, 16, 15, fill=t["green"], outline="")
        bar_parts = ["T0 · 99%"]
        if p["bar_show_tps"]:
            bar_parts.append("152t/s")
        if p["bar_show_freshness"]:
            bar_parts.append("剩3:12")
        if p["bar_show_account"]:
            bar_parts.append("G:92%")
        if p["bar_show_steps"]:
            bar_parts.append("260/1600")
        cv.create_text(22, 12, text=" │ ".join(bar_parts), anchor="w", fill=t["text_primary"], font=(UI_FONT, 7))

        body_y = bar_h + 1
        body_h = h - body_y
        wp_src = p["wallpaper_source"]
        wp_mode = p["wallpaper_mode"]

        # Wallpaper rendering in preview canvas
        photo = None
        if PIL_AVAILABLE and wp_src != "none":
            render_h = 56 if wp_mode == "banner" else body_h
            photo = self._mini_wp_mgr.render_tk_photo(
                cv,
                source=wp_src,
                preset=p["wallpaper_preset"],
                file_path=p["wallpaper_path"],
                mode=wp_mode,
                width=w,
                height=render_h,
                blur_radius=p["wallpaper_blur"],
                dim_pct=p["wallpaper_dim"],
                anchor=p["wallpaper_anchor"],
                theme=t,
                showcase_window_h=50,
            )
        self._mini_photo = photo

        if photo is not None:
            cv.create_image(0, body_y, image=photo, anchor="nw")

        # Determine card layout offsets based on wallpaper mode
        top_offset = body_y + 8
        if photo is not None and wp_mode in ("banner", "showcase"):
            # Show clean artwork window with crisp subtle subtitle overlay
            sub_txt = p.get("custom_subtitle", "").strip() or f"{get_theme_short_label(p['theme'])} · 实时守护"
            pill_bg = t["card_bg"]
            txt_id = cv.create_text(16, body_y + 39, text=sub_txt, anchor="w", fill=t["cyan"], font=(UI_FONT, 7, "bold"))
            bb = cv.bbox(txt_id)
            if bb:
                rect_id = cv.create_rectangle(bb[0] - 6, bb[1] - 2, min(w - 10, bb[2] + 6), bb[3] + 2, fill=pill_bg, outline=t["border_soft"])
                cv.tag_lower(rect_id, txt_id)
            top_offset = body_y + 54

        # Simulated Header Card + 2 Mini Diagnostic Cards
        pad = 9 if p["ui_density"] == "relaxed" else (5 if p["ui_density"] == "compact" else 7)
        c1_h = 46
        cv.create_rectangle(pad, top_offset, w - pad, top_offset + c1_h, fill=t["card_bg"], outline=t["border_soft"])
        cv.create_text(pad + 8, top_offset + 13, text="T0 健康 · Neon XHigh", anchor="w", fill=t["green"], font=(UI_FONT, 8, "bold"))
        cv.create_text(w - pad - 8, top_offset + 13, text="21:10:00", anchor="e", fill=t["text_muted"], font=(MONO_FONT, 7))
        cv.create_rectangle(pad + 8, top_offset + 29, w - pad - 8, top_offset + 35, fill=t["bar_track"], outline="")
        cv.create_rectangle(pad + 8, top_offset + 29, pad + 8 + int((w - 2 * pad - 16) * 0.42), top_offset + 35, fill=t["cyan"], outline="")

        row2_y = top_offset + c1_h + 6
        rem_h = max(40, h - row2_y - pad)
        mid_x = w // 2
        cv.create_rectangle(pad, row2_y, mid_x - 3, row2_y + rem_h, fill=t["card_bg"], outline=t["border_soft"])
        cv.create_text(pad + 8, row2_y + 13, text="实时吞吐诊断", anchor="w", fill=t["text_secondary"], font=(UI_FONT, 7))
        cv.create_text(pad + 8, row2_y + 31, text="152.4 tok/s", anchor="w", fill=t["text_primary"], font=(MONO_FONT, 9, "bold"))

        cv.create_rectangle(mid_x + 3, row2_y, w - pad, row2_y + rem_h, fill=t["card_bg"], outline=t["border_soft"])
        cv.create_text(mid_x + 11, row2_y + 13, text="大上下文保鲜", anchor="w", fill=t["text_secondary"], font=(UI_FONT, 7))
        cv.create_text(mid_x + 11, row2_y + 31, text="剩 3:12", anchor="w", fill=t["green"], font=(MONO_FONT, 9, "bold"))

    # ------------------------------------------------------------------ Styling
    def _refresh_option_pills(self) -> None:
        t = self.theme
        cur_theme = self._var_theme.get()
        for k, (tile, sw, lbl) in self._theme_cards.items():
            tdef = THEMES[k]
            active = k == cur_theme
            bd = t["cyan"] if active else tdef["border_soft"]
            tile.configure(bg=tdef["card_bg"], highlightbackground=bd, highlightcolor=bd, highlightthickness=2 if active else 1)
            sw.configure(bg=tdef["card_bg"], fg=tdef["cyan"])
            lbl.configure(bg=tdef["card_bg"], fg=tdef["text_primary"], font=(UI_FONT, 8, "bold" if active else "normal"))

        cur_acc = normalize_hex_color(self._var_accent.get())
        light = is_light_theme(t)
        for hex_val, btn in self._accent_btns.items():
            active = (hex_val == "" and not cur_acc) or (bool(hex_val) and hex_val.upper() == cur_acc)
            if not hex_val:
                btn.configure(
                    bg=t["btn_active"] if active else t["btn_bg"],
                    fg=t["cyan"] if active else t["text_secondary"],
                    highlightbackground=t["cyan"] if active else t["border_soft"],
                )
            else:
                dot_bg = t["btn_active"] if active else t["card_alt_bg"]
                dot_fg = ensure_readable_accent(hex_val, dot_bg, light, min_ratio=3.6) if light else hex_val
                btn.configure(
                    bg=dot_bg,
                    fg=dot_fg,
                    highlightbackground=t["cyan"] if active else t["border_soft"],
                )

        def _paint_pills(mapping: Dict[str, tk.Label], active_key: str) -> None:
            for k, btn in mapping.items():
                if k == active_key:
                    btn.configure(bg=t["btn_active"], fg=t["cyan"], font=(UI_FONT, 8, "bold"))
                else:
                    btn.configure(bg=t["btn_bg"], fg=t["text_secondary"], font=(UI_FONT, 8))

        _paint_pills(self._border_btns, self._var_border_style.get())
        _paint_pills(self._density_btns, self._var_density.get())
        _paint_pills(self._wp_source_btns, self._var_wp_source.get())
        _paint_pills(self._wp_preset_btns, self._var_wp_preset.get())
        _paint_pills(self._wp_mode_btns, self._var_wp_mode.get())
        _paint_pills(self._wp_anchor_btns, self._var_wp_anchor.get())

    def apply_theme(self, theme: Dict[str, str]) -> None:
        new_t = dict(theme)
        if self.theme == new_t and getattr(self, "_theme_applied_once", False):
            return
        self._theme_applied_once = True
        self.theme = new_t
        t = self.theme
        self.win.configure(bg=t["border"])
        self._surface.configure(bg=t["panel_bg"], highlightbackground=t["border"], highlightcolor=t["border"])
        self._hdr.configure(bg=t["panel_bg"])
        self._lbl_badge.configure(bg=t["btn_hover"], fg=t["cyan"])
        self._lbl_title.configure(bg=t["panel_bg"], fg=t["text_primary"])
        self._lbl_sub.configure(bg=t["panel_bg"], fg=t["text_secondary"])
        self._btn_close.configure(bg=t["panel_bg"], fg=t["text_secondary"])
        self._body.configure(bg=t["panel_bg"])
        self._col_left.configure(bg=t["panel_bg"])
        self._col_right.configure(bg=t["panel_bg"])

        for card in self._cards:
            card.configure(bg=t["card_bg"], highlightbackground=t["border_soft"], highlightcolor=t["border_soft"])
        for ct in self._card_titles:
            ct.configure(bg=t["card_bg"], fg=t["text_primary"])
        for sf in self._sub_frames:
            sf.configure(bg=t["card_bg"])
        for fl in self._field_labels:
            fl.configure(bg=t["card_bg"], fg=t["text_secondary"])
        for hl in self._hint_labels:
            hl.configure(bg=t["card_bg"], fg=t["text_muted"])
        for vl in self._val_labels:
            vl.configure(bg=t["card_bg"], fg=t["cyan"])
        for sc in self._scales:
            sc.configure(bg=t["card_bg"], fg=t["text_primary"], troughcolor=t["bar_track"], activebackground=t["cyan"])
        for ent in self._entries:
            ent.configure(
                bg=t["card_alt_bg"],
                fg=t["text_primary"],
                insertbackground=t["cyan"],
                highlightbackground=t["border_soft"],
                highlightcolor=t["cyan"],
                selectbackground=t["btn_active"],
                selectforeground=t["text_primary"],
            )
        for cb in self._checkbuttons:
            cb.configure(
                bg=t["card_bg"],
                fg=t["text_primary"],
                activebackground=t["card_bg"],
                activeforeground=t["text_primary"],
                selectcolor=t["card_alt_bg"],
            )
        for sb in self._small_btns:
            sb.configure(bg=t["btn_bg"], fg=t["btn_text"], highlightbackground=t["border_soft"], highlightcolor=t["border_soft"])

        self._lbl_feedback.configure(
            bg=t["card_alt_bg"],
            fg=t["text_secondary"],
            highlightbackground=t["border_soft"],
            highlightcolor=t["border_soft"],
        )
        self._act_row.configure(bg=t["panel_bg"])
        for k, btn in self._act_btns.items():
            fg = t["cyan"] if k == "save" else t["btn_text"]
            btn.configure(bg=t["btn_bg"], fg=fg, highlightbackground=t["border_soft"], highlightcolor=t["border_soft"])
        self._refresh_option_pills()

    # ------------------------------------------------------------------ Window Lifecycle & Drag
    def show(self, place_near_parent: bool = True) -> None:
        if self._closed:
            return
        if self._dragger is not None:
            self._dragger.finish_or_cancel(commit=self._dragger.moved, force=True)
        self._restore_uncommitted_preview_if_needed()
        self._load_from_config()
        raw_cfg = dict(self._get_config() or {}) if self._get_config is not None else {}
        self.sync_topmost(bool(raw_cfg.get("topmost", True)))
        self._last_mini_sig = None
        self._render_mini_preview()
        self.win.update_idletasks()
        if place_near_parent or self.win.state() == "withdrawn":
            self._place_window()
        self.win.deiconify()
        self.win.lift()
        if self._apply_rounding_fn is not None:
            try:
                self._apply_rounding_fn(resolve_root_hwnd(self.win))
            except Exception:
                pass
        if self._dragger is not None and not getattr(self._dragger, "_proxy_warmed", False):
            try:
                aid = self.win.after(40, self._warm_up_drag_proxy)
                self._after_ids.append(aid)
            except tk.TclError:
                pass

    def _warm_up_drag_proxy(self) -> None:
        if not self._closed and self._dragger is not None:
            self._dragger.warm_up()

    def _get_header_height(self) -> int:
        try:
            return max(24, int(self._hdr.winfo_height()))
        except tk.TclError:
            return 28

    def _place_window(self) -> None:
        self.win.update_idletasks()
        w, h = self._get_window_size()
        if self._screen_bounds_fn is not None:
            vx, vy, vr, vb = self._screen_bounds_fn(self._parent)
        else:
            vx, vy, vr, vb = 0, 0, self._parent.winfo_screenwidth(), self._parent.winfo_screenheight()
        px = self._parent.winfo_x()
        py = self._parent.winfo_y()
        pw = self._parent.winfo_width()
        if px - w - 12 >= vx + 8:
            x = px - w - 12
        elif px + pw + 12 + w <= vr - 8:
            x = px + pw + 12
        else:
            x = max(vx + 12, min(vr - w - 12, (vx + vr - w) // 2))
        y = max(vy + 12, min(vb - h - 48, py))
        self.win.geometry(f"{w}x{h}+{x}+{y}")

    def _on_focus_out(self, event: tk.Event) -> None:
        if getattr(event, "widget", None) is not self.win:
            return
        if self._dragger is None or self._dragger.proxy_swapping:
            return
        try:
            if self.win.focus_displayof() is not None:
                return
        except tk.TclError:
            pass
        self._dragger.finish_or_cancel(commit=self._dragger.moved)

    def _on_surface_drag_start(self, event: tk.Event) -> None:
        if getattr(event, "widget", None) is self._surface:
            if int(getattr(event, "y", 999)) <= self._get_header_height() + 18:
                self._on_drag_start(event)

    def _on_surface_drag_move(self, event: tk.Event) -> None:
        if getattr(event, "widget", None) is self._surface and self._dragger is not None and self._dragger.active:
            self._on_drag_move(event)

    def _on_surface_drag_end(self, event: tk.Event) -> None:
        if getattr(event, "widget", None) is self._surface and self._dragger is not None and self._dragger.active:
            self._on_drag_end(event)

    def _on_drag_start(self, event: tk.Event) -> None:
        if self._dragger is not None:
            self._dragger.on_start(event)

    def _on_drag_move(self, event: tk.Event) -> None:
        if self._dragger is not None:
            self._dragger.on_move(event)

    def _on_drag_end(self, event: tk.Event) -> None:
        if self._dragger is not None:
            self._dragger.on_end(event)

    def _notify_drag_state(self, active: bool) -> None:
        if self._on_drag_state_changed is not None:
            try:
                self._on_drag_state_changed(bool(active))
            except Exception:
                pass

    def _on_dragger_started(self) -> None:
        self._dragging = True
        self._notify_drag_state(True)

    def _on_dragger_ended(self, _moved: bool) -> None:
        self._dragging = False
        self._notify_drag_state(False)

    def _on_dragger_cancelled(self) -> None:
        self._dragging = False
        self._notify_drag_state(False)

    def check_drag_watchdog(self) -> None:
        if not self._closed and self._dragger is not None:
            self._dragger.check_release_watchdog()

    def _restore_uncommitted_preview_if_needed(self) -> None:
        if self._committed or not self._preview_dirty:
            return
        self._preview_dirty = False
        # When hosted by capsule_app, _on_closed clears _appearance_preview_override in one single redraw (zero double flicker).
        if self._on_closed is not None:
            return
        if self._on_preview_appearance is not None and self._initial_appearance:
            try:
                self._on_preview_appearance(dict(self._initial_appearance))
            except Exception:
                pass

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        was_dragging = self._dragging
        self._dragging = False
        self._dialog_open = False

        if self._preview_after_id is not None:
            try:
                self.win.after_cancel(self._preview_after_id)
            except tk.TclError:
                pass
            self._preview_after_id = None

        dragger = self._dragger
        self._dragger = None
        if dragger is not None:
            dragger.destroy_proxy()

        for aid in list(self._after_ids):
            try:
                self.win.after_cancel(aid)
            except tk.TclError:
                pass
        self._after_ids.clear()

        self._restore_uncommitted_preview_if_needed()
        if was_dragging:
            self._notify_drag_state(False)

        self._mini_photo = None
        self._last_mini_sig = None
        self._mini_wp_mgr.clear()
        try:
            self._preview_canvas.unbind("<Configure>")
            self._preview_canvas.delete("all")
        except tk.TclError:
            pass
        self._cards.clear()
        self._card_titles.clear()
        self._sub_frames.clear()
        self._field_labels.clear()
        self._hint_labels.clear()
        self._entries.clear()
        self._checkbuttons.clear()
        self._scales.clear()
        self._val_labels.clear()
        self._small_btns.clear()
        self._act_btns.clear()
        self._theme_cards.clear()
        self._accent_btns.clear()
        self._border_btns.clear()
        self._density_btns.clear()
        self._wp_source_btns.clear()
        self._wp_preset_btns.clear()
        self._wp_mode_btns.clear()
        self._wp_anchor_btns.clear()

        try:
            self.win.destroy()
        except tk.TclError:
            pass

        cb = self._on_closed
        self._on_closed = None
        self._get_config = None  # type: ignore[assignment]
        self._on_save_patch = None  # type: ignore[assignment]
        self._on_preview_appearance = None
        self._on_drag_state_changed = None
        self._apply_rounding_fn = None
        self._screen_bounds_fn = None
        if cb is not None:
            try:
                cb()
            except Exception:
                pass
