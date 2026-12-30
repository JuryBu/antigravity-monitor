"""UI construction, theme styling, geometry/drag handling, and lifecycle polling mixin."""

from __future__ import annotations

from ctypes import wintypes
import queue
import threading
import time
import tkinter as tk
from typing import Any, Dict, List, Optional, Tuple

from core.log_monitor import HISTORY_RANGE_SPECS, truncate_display_width
from ui.capsule._compat import facade_attr
from ui.capsule.formatters import MONO_FONT, UI_FONT, _LOG_CELL_TITLES
from ui.themes import (
    THEMES,
    THEME_ORDER,
    get_theme_short_label,
    is_light_theme,
    resolve_effective_theme,
)
from ui.wallpaper import PIL_AVAILABLE
from ui.win32_topmost import (
    _apply_win11_rounded_corners,
    _get_virtual_screen_bounds,
    _get_win32_user32,
)


class CapsuleBuilderMixin:
    """Widget tree construction, theme color fanout, drag/clamp mechanics, and worker lifecycle."""

    # ------------------------------------------------------------------ Appearance helpers
    def _active_appearance_config(self) -> Dict[str, Any]:
        cfg = dict(self.config)
        override = getattr(self, "_appearance_preview_override", None)
        if isinstance(override, dict) and override:
            cfg.update(override)
        return cfg

    def _resolve_runtime_theme(
        self,
        *,
        override_theme: Optional[str] = None,
        cfg_override: Optional[Dict[str, Any]] = None,
    ) -> Dict[str, str]:
        cfg = dict(cfg_override) if isinstance(cfg_override, dict) else self._active_appearance_config()
        tname = str(override_theme or cfg.get("theme", "midnight_blue") or "midnight_blue")
        if tname not in THEMES:
            tname = "midnight_blue"
        wp_src = str(cfg.get("wallpaper_source", "none") or "none")
        wp_tint = ""
        if wp_src != "none" and bool(cfg.get("wallpaper_tint_cards", True)):
            mgr = getattr(self, "_wallpaper_mgr", None)
            if mgr is not None:
                wp_tint = mgr.extract_accent(
                    wp_src,
                    str(cfg.get("wallpaper_preset", "summer_sky") or "summer_sky"),
                    str(cfg.get("wallpaper_path", "") or ""),
                    light_theme=is_light_theme(THEMES[tname]),
                )
        return resolve_effective_theme(
            tname,
            accent_color=str(cfg.get("accent_color", "") or ""),
            wallpaper_tint=wp_tint,
            border_style=str(cfg.get("border_style", "soft") or "soft"),
        )

    def _collapsed_bar_left_anchor(self) -> tk.Widget:
        for w in (
            self._lbl_bar_steps,
            self._lbl_bar_acc,
            self._lbl_bar_fresh,
            self._lbl_bar_tps,
            self._lbl_bar_cache_v,
        ):
            try:
                if w.winfo_manager():
                    return w
            except tk.TclError:
                continue
        return self._lbl_bar_cache_v

    def _apply_collapsed_bar_visibility(self) -> None:
        """Toggle optional collapsed-bar segments via pack/pack_forget (0 new HWNDs on self.root)."""
        cfg = self._active_appearance_config()
        show_tps = bool(cfg.get("bar_show_tps", True))
        show_fresh = bool(cfg.get("bar_show_freshness", True))
        show_acc = bool(cfg.get("bar_show_account", True))
        show_steps = bool(cfg.get("bar_show_steps", True))

        slots_vis = bool(self._lbl_bar_slots.winfo_manager())
        upd_vis = bool(self._lbl_bar_update.winfo_manager())
        for w in (
            self._sep1,
            self._lbl_bar_tps,
            self._sep2,
            self._lbl_bar_fresh,
            self._sep3,
            self._lbl_bar_acc,
            self._sep4,
            self._lbl_bar_steps,
            self._sep5,
            self._lbl_bar_slots,
            self._sep_upd,
            self._lbl_bar_update,
        ):
            try:
                if w.winfo_manager():
                    w.pack_forget()
            except tk.TclError:
                pass

        segments = [
            (show_tps, self._sep1, self._lbl_bar_tps, (0, 0)),
            (show_fresh, self._sep2, self._lbl_bar_fresh, (0, 0)),
            (show_acc, self._sep3, self._lbl_bar_acc, (0, 0)),
            (show_steps, self._sep4, self._lbl_bar_steps, (0, 6)),
        ]
        last_w: tk.Widget = self._lbl_bar_cache_v
        for enabled, sep_w, lbl_w, padx in segments:
            if not enabled:
                continue
            sep_w.pack(side="left", after=last_w)
            lbl_w.pack(side="left", padx=padx, after=sep_w)
            last_w = lbl_w
        if slots_vis:
            self._sep5.pack(side="left", after=last_w)
            self._lbl_bar_slots.pack(side="left", padx=(0, 6), after=self._sep5)
            last_w = self._lbl_bar_slots
        if upd_vis:
            self._sep_upd.pack(side="left", after=last_w)
            self._lbl_bar_update.pack(side="left", padx=(0, 6), after=self._sep_upd)

    def _apply_density_layout(self) -> None:
        if not self._expanded_built:
            return
        cfg = self._active_appearance_config()
        density = str(cfg.get("ui_density", "normal") or "normal")
        wp_active = str(cfg.get("wallpaper_source", "none") or "none") != "none"
        wp_mode = str(cfg.get("wallpaper_mode", "banner") or "banner")
        if density == "compact":
            card_px, card_py, gap, outer_px = 8, 5, 5, 8
        elif density == "relaxed":
            card_px, card_py, gap, outer_px = 13, 10, 10, 13
        else:
            card_px, card_py, gap, outer_px = 10, 8, 8, 10
        if wp_active and wp_mode in ("backdrop", "showcase"):
            outer_px = max(outer_px, 14)
            gap = max(gap, 8)
        try:
            self._details.configure(padx=outer_px)
            for card in (self._card_head, self._card_speed, self._card_fresh, self._card_convs, self._card_logs):
                card.configure(padx=card_px, pady=card_py)
            self._card_head.pack_configure(pady=(0, gap))
            self._mid_row.pack_configure(pady=(0, gap))
            self._card_convs.pack_configure(pady=(0, gap))
            self._card_logs.pack_configure(pady=(0, gap))
        except tk.TclError:
            pass

    def _schedule_wallpaper_redraw(self, *, immediate: bool = False) -> None:
        if self._closing or not self._expanded_built or getattr(self, "_suppress_wp_configure", False):
            return
        if self._wp_redraw_after_id is not None:
            try:
                self.root.after_cancel(self._wp_redraw_after_id)
            except tk.TclError:
                pass
            self._wp_redraw_after_id = None
        if immediate:
            self._redraw_expanded_wallpaper()
        else:
            try:
                self._wp_redraw_after_id = self.root.after(65, self._redraw_expanded_wallpaper)
            except tk.TclError:
                pass

    def _hide_wallpaper_layers(self, subtitle: str) -> None:
        self._wallpaper_photo = None
        self._banner_photo = None
        mgr = getattr(self, "_wallpaper_mgr", None)
        if mgr is not None and hasattr(mgr, "clear_render_cache"):
            mgr.clear_render_cache()
        self._suppress_wp_configure = True
        try:
            try:
                self._wp_bg_label.place_forget()
                self._wp_bg_label.configure(image="")
            except tk.TclError:
                pass
            try:
                if self._wp_banner_canvas.winfo_manager():
                    self._wp_banner_canvas.pack_forget()
                self._wp_banner_canvas.delete("all")
            except tk.TclError:
                pass
        finally:
            self._suppress_wp_configure = False
        self._sync_custom_subtitle_label(subtitle, show_in_header=bool(subtitle))

    def _redraw_expanded_wallpaper(self) -> None:
        self._wp_redraw_after_id = None
        if self._closing or not self._expanded_built:
            return
        cfg = self._active_appearance_config()
        wp_src = str(cfg.get("wallpaper_source", "none") or "none")
        wp_preset = str(cfg.get("wallpaper_preset", "summer_sky") or "summer_sky")
        wp_path = str(cfg.get("wallpaper_path", "") or "")
        wp_mode = str(cfg.get("wallpaper_mode", "banner") or "banner")
        wp_blur = int(cfg.get("wallpaper_blur", 4))
        wp_dim = int(cfg.get("wallpaper_dim", 52))
        wp_anchor = str(cfg.get("wallpaper_anchor", "top") or "top")
        subtitle = str(cfg.get("custom_subtitle", "") or "").strip()
        density = str(cfg.get("ui_density", "normal") or "normal")
        t = self.theme

        banner_h = 98 if density == "compact" else (124 if density == "relaxed" else 110)
        showcase_h = 88 if density == "compact" else (108 if density == "relaxed" else 96)

        if not PIL_AVAILABLE or wp_src == "none":
            self._hide_wallpaper_layers(subtitle)
            self._last_wp_render_sig = ("none", subtitle, t.get("panel_bg"))
            return

        mgr = getattr(self, "_wallpaper_mgr", None)
        if mgr is None:
            return

        # Pre-validate file source BEFORE packing/unpacking banner canvas so missing/corrupt files never flicker or loop!
        if wp_src == "file":
            from ui.wallpaper import is_safe_wallpaper_path

            ok_path, _err = is_safe_wallpaper_path(wp_path)
            if not ok_path:
                self._hide_wallpaper_layers(subtitle)
                self._last_wp_render_sig = ("invalid_file", wp_path, wp_mode, subtitle, t.get("panel_bg"))
                return

        try:
            self._details.update_idletasks()
            raw_w = int(self._details.winfo_width() or 0)
            raw_h = int(self._details.winfo_height() or 0)
            req_w = int(self._details.winfo_reqwidth() or 580)
            req_h = int(self._details.winfo_reqheight() or 540)
            det_w = max(240, raw_w if raw_w > 1 else req_w)
            det_h = max(200, raw_h if raw_h > 1 else req_h)
            outer_pad = int(self._details.cget("padx") or 10)
        except tk.TclError:
            return

        cur_h = banner_h if wp_mode == "banner" else showcase_h
        banner_w = max(220, det_w - outer_pad * 2)

        sig = (
            wp_src,
            wp_preset,
            wp_path,
            wp_mode,
            wp_blur,
            wp_dim,
            wp_anchor,
            subtitle,
            det_w,
            banner_w,
            det_h if wp_mode in ("backdrop", "showcase") else cur_h,
            t.get("panel_bg"),
            t.get("card_bg"),
            t.get("cyan"),
            t.get("border_soft"),
            t.get("tone"),
        )
        if self._last_wp_render_sig == sig:
            return

        if wp_mode == "banner":
            photo = mgr.render_tk_photo(
                self._wp_banner_canvas,
                source=wp_src,
                preset=wp_preset,
                file_path=wp_path,
                mode="banner",
                width=banner_w,
                height=cur_h,
                blur_radius=wp_blur,
                dim_pct=wp_dim,
                anchor=wp_anchor,
                theme=t,
            )
            if photo is None:
                self._hide_wallpaper_layers(subtitle)
                self._last_wp_render_sig = (sig, "failed")
                return
            self._wallpaper_photo = None
            self._banner_photo = photo
            self._suppress_wp_configure = True
            try:
                try:
                    self._wp_bg_label.place_forget()
                    self._wp_bg_label.configure(image="")
                except tk.TclError:
                    pass
                try:
                    self._wp_banner_canvas.configure(height=cur_h, bg=t["panel_bg"])
                    if not self._wp_banner_canvas.winfo_manager():
                        self._wp_banner_canvas.pack(fill="x", pady=(0, 8), before=self._card_head)
                except tk.TclError:
                    pass
            finally:
                self._suppress_wp_configure = False
            self._sync_custom_subtitle_label(subtitle, show_in_header=False)
            self._paint_banner_canvas(photo, banner_w, cur_h, subtitle, t)
        elif wp_mode == "showcase":
            # Measure exact banner canvas origin inside _details (falls back to outer_pad, 9 before first map)
            crop_x = int(self._wp_banner_canvas.winfo_x() or outer_pad) if self._wp_banner_canvas.winfo_manager() else outer_pad
            crop_y = int(self._wp_banner_canvas.winfo_y() or 9) if self._wp_banner_canvas.winfo_manager() else 9
            if crop_y <= 1:
                crop_y = 9
            full_photo, top_photo = mgr.render_showcase_photos(
                self._details,
                self._wp_banner_canvas,
                source=wp_src,
                preset=wp_preset,
                file_path=wp_path,
                det_w=det_w,
                det_h=det_h,
                crop_x=crop_x,
                crop_y=crop_y,
                banner_w=min(det_w, banner_w),
                banner_h=cur_h,
                blur_radius=wp_blur,
                dim_pct=wp_dim,
                anchor=wp_anchor,
                theme=t,
            )
            if full_photo is None or top_photo is None:
                self._hide_wallpaper_layers(subtitle)
                self._last_wp_render_sig = (sig, "failed")
                return
            self._wallpaper_photo = full_photo
            self._banner_photo = top_photo
            self._suppress_wp_configure = True
            try:
                try:
                    self._wp_banner_canvas.configure(height=cur_h, bg=t["panel_bg"])
                    if not self._wp_banner_canvas.winfo_manager():
                        self._wp_banner_canvas.pack(fill="x", pady=(0, 8), before=self._card_head)
                except tk.TclError:
                    pass
                try:
                    self._wp_bg_label.configure(image=full_photo, bg=t["panel_bg"])
                    self._wp_bg_label.place(x=0, y=0, relwidth=1.0, relheight=1.0)
                    self._wp_bg_label.lower()
                except tk.TclError:
                    pass
            finally:
                self._suppress_wp_configure = False
            self._sync_custom_subtitle_label(subtitle, show_in_header=False)
            self._paint_banner_canvas(top_photo, min(det_w, banner_w), cur_h, subtitle, t)
        else:
            # backdrop mode: full-panel soft blurred wallpaper behind all cards
            photo = mgr.render_tk_photo(
                self._details,
                source=wp_src,
                preset=wp_preset,
                file_path=wp_path,
                mode="backdrop",
                width=det_w,
                height=det_h,
                blur_radius=wp_blur,
                dim_pct=wp_dim,
                anchor=wp_anchor,
                theme=t,
            )
            if photo is None:
                self._hide_wallpaper_layers(subtitle)
                self._last_wp_render_sig = (sig, "failed")
                return
            self._banner_photo = None
            self._wallpaper_photo = photo
            self._suppress_wp_configure = True
            try:
                try:
                    if self._wp_banner_canvas.winfo_manager():
                        self._wp_banner_canvas.pack_forget()
                    self._wp_banner_canvas.delete("all")
                except tk.TclError:
                    pass
                try:
                    self._wp_bg_label.configure(image=photo, bg=t["panel_bg"])
                    self._wp_bg_label.place(x=0, y=0, relwidth=1.0, relheight=1.0)
                    self._wp_bg_label.lower()
                except tk.TclError:
                    pass
            finally:
                self._suppress_wp_configure = False
            self._sync_custom_subtitle_label(subtitle, show_in_header=bool(subtitle))
        self._last_wp_render_sig = sig

    def _paint_banner_canvas(self, photo: Any, width: int, height: int, subtitle: str, t: Dict[str, str]) -> None:
        cv = self._wp_banner_canvas
        try:
            cv.delete("all")
            if photo is None:
                return
            cv.create_image(0, 0, image=photo, anchor="nw")
            pill_bg = t["card_bg"]
            # Crisp subtle bottom-left badge (custom subtitle, truncated to never collide with right chip)
            if subtitle:
                max_sub_w = max(60, width - 134)
                disp_sub = subtitle
                txt_id = cv.create_text(20, height - 19, text=disp_sub, anchor="w", fill=t["cyan"], font=(UI_FONT, 8, "bold"))
                bbox = cv.bbox(txt_id)
                if bbox and (bbox[2] - bbox[0]) > max_sub_w:
                    lo_cols = max(6, int(len(disp_sub) * (max_sub_w / max(1, bbox[2] - bbox[0]))))
                    disp_sub = truncate_display_width(subtitle, max(6, lo_cols * 2))
                    cv.itemconfigure(txt_id, text=disp_sub)
                    bbox = cv.bbox(txt_id)
                    while bbox and (bbox[2] - bbox[0]) > max_sub_w and len(disp_sub) > 4:
                        disp_sub = disp_sub[:-2].rstrip("…") + "…"
                        cv.itemconfigure(txt_id, text=disp_sub)
                        bbox = cv.bbox(txt_id)
                if bbox:
                    bx0, by0, bx1, by1 = bbox
                    rect_id = cv.create_rectangle(
                        bx0 - 8,
                        by0 - 3,
                        min(width - 108, bx1 + 8),
                        by1 + 3,
                        fill=pill_bg,
                        outline=t["border_soft"],
                    )
                    cv.tag_lower(rect_id, txt_id)
            # Top-right subtle studio shortcut chip
            chip_txt_id = cv.create_text(
                width - 18,
                19,
                text="🎨 换装壁纸",
                anchor="e",
                fill=t["text_primary"],
                font=(UI_FONT, 8, "bold"),
            )
            cbbox = cv.bbox(chip_txt_id)
            if cbbox:
                cx0, cy0, cx1, cy1 = cbbox
                crect_id = cv.create_rectangle(cx0 - 8, cy0 - 3, cx1 + 8, cy1 + 3, fill=pill_bg, outline=t["border_soft"])
                cv.tag_lower(crect_id, chip_txt_id)
        except tk.TclError:
            pass

    def _sync_custom_subtitle_label(self, subtitle: str, *, show_in_header: bool) -> None:
        lbl = getattr(self, "_lbl_custom_subtitle", None)
        if lbl is None:
            return
        try:
            if show_in_header and subtitle:
                compact_sub = truncate_display_width(subtitle, 18)
                lbl.configure(text=f"· {compact_sub}")
                if not lbl.winfo_manager():
                    lbl.pack(side="right", padx=(0, 8))
            else:
                if lbl.winfo_manager():
                    lbl.pack_forget()
        except tk.TclError:
            pass

    # ------------------------------------------------------------------ UI construction
    def _build_collapsed_bar(self) -> None:
        self._bar = tk.Frame(self._surface, bg=self.theme["panel_bg"], padx=10, pady=6)
        self._bar.pack(fill="x")

        self._dot_canvas = tk.Canvas(self._bar, width=12, height=12, highlightthickness=0, bd=0, bg=self.theme["panel_bg"])
        self._dot_canvas.pack(side="left", padx=(0, 6))
        self._dot_oval = self._dot_canvas.create_oval(2, 2, 10, 10, fill=self.theme["green"], outline="")

        self._lbl_bar_status = tk.Label(self._bar, text="T0 健康", font=(UI_FONT, 9, "bold"), bg=self.theme["panel_bg"], fg=self.theme["green"])
        self._lbl_bar_status.pack(side="left")
        self._lbl_bar_status.bind("<Enter>", self._show_status_tooltip)
        self._lbl_bar_status.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._lbl_bar_cache_k = tk.Label(self._bar, text=" 缓存 ", font=(UI_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["text_secondary"])
        self._lbl_bar_cache_k.pack(side="left")
        self._lbl_bar_cache_k.bind("<Enter>", self._show_cache_tooltip)
        self._lbl_bar_cache_k.bind("<Leave>", lambda _e: self._hide_conv_tooltip())
        self._lbl_bar_cache_v = tk.Label(self._bar, text="—", font=(MONO_FONT, 10, "bold"), bg=self.theme["panel_bg"], fg=self.theme["green"])
        self._lbl_bar_cache_v.pack(side="left")
        self._lbl_bar_cache_v.bind("<Enter>", self._show_cache_tooltip)
        self._lbl_bar_cache_v.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._sep1 = tk.Label(self._bar, text=" │ ", font=(UI_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["divider"])
        self._sep1.pack(side="left")
        self._lbl_bar_tps = tk.Label(self._bar, text="— t/s", font=(MONO_FONT, 9, "bold"), bg=self.theme["panel_bg"], fg=self.theme["cyan"])
        self._lbl_bar_tps.pack(side="left")
        self._lbl_bar_tps.bind("<Enter>", self._show_speed_tooltip)
        self._lbl_bar_tps.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._sep2 = tk.Label(self._bar, text=" │ ", font=(UI_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["divider"])
        self._sep2.pack(side="left")
        self._lbl_bar_fresh = tk.Label(self._bar, text="保鲜 闲置", font=(UI_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["text_primary"])
        self._lbl_bar_fresh.pack(side="left")
        self._lbl_bar_fresh.bind("<Enter>", self._show_freshness_tooltip)
        self._lbl_bar_fresh.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._sep3 = tk.Label(self._bar, text=" │ ", font=(UI_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["divider"])
        self._sep3.pack(side="left")
        self._lbl_bar_acc = tk.Label(self._bar, text="离线", font=(MONO_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["text_secondary"])
        self._lbl_bar_acc.pack(side="left")
        self._lbl_bar_acc.bind("<Enter>", self._show_acc_tooltip)
        self._lbl_bar_acc.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._sep4 = tk.Label(self._bar, text=" │ ", font=(UI_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["divider"])
        self._sep4.pack(side="left")
        self._lbl_bar_steps = tk.Label(self._bar, text="0/1200", font=(MONO_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["text_secondary"])
        self._lbl_bar_steps.pack(side="left", padx=(0, 6))
        self._lbl_bar_steps.bind("<Enter>", self._show_steps_tooltip)
        self._lbl_bar_steps.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._sep5 = tk.Label(self._bar, text=" │ ", font=(UI_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["divider"])
        self._lbl_bar_slots = tk.Label(self._bar, text="", font=(MONO_FONT, 9, "bold"), bg=self.theme["panel_bg"], fg=self.theme["orange"], cursor="hand2")
        self._lbl_bar_slots.bind("<Button-1>", lambda _e: self.open_slots_window())
        self._lbl_bar_slots.bind("<Button-3>", self._show_context_menu)
        self._lbl_bar_slots.bind("<Enter>", self._show_slots_tooltip)
        self._lbl_bar_slots.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._sep_upd = tk.Label(self._bar, text=" │ ", font=(UI_FONT, 9), bg=self.theme["panel_bg"], fg=self.theme["divider"])
        self._lbl_bar_update = tk.Label(self._bar, text="", font=(MONO_FONT, 9, "bold"), bg=self.theme["panel_bg"], fg=self.theme["cyan"], cursor="hand2")
        self._lbl_bar_update.bind("<Button-1>", lambda _e: self._on_bar_update_click())
        self._lbl_bar_update.bind("<Button-3>", self._show_context_menu)

        self._btn_hide = tk.Label(self._bar, text="—", font=(UI_FONT, 9, "bold"), padx=5, pady=1, cursor="hand2")
        self._btn_hide.pack(side="right", padx=(2, 0))
        self._btn_hide.bind("<Button-1>", lambda _e: self.hide_window())

        self._btn_expand = tk.Label(self._bar, text="▾", font=(UI_FONT, 10, "bold"), padx=5, pady=0, cursor="hand2")
        self._btn_expand.pack(side="right", padx=(2, 2))
        self._btn_expand.bind("<Button-1>", lambda _e: self.toggle_expand())

        drag_targets = (
            self._bar,
            self._dot_canvas,
            self._lbl_bar_status,
            self._lbl_bar_cache_k,
            self._lbl_bar_cache_v,
            self._sep1,
            self._lbl_bar_tps,
            self._sep2,
            self._lbl_bar_fresh,
            self._sep3,
            self._lbl_bar_acc,
            self._sep4,
            self._lbl_bar_steps,
        )
        for widget in drag_targets:
            widget.bind("<ButtonPress-1>", self._on_drag_start)
            widget.bind("<B1-Motion>", self._on_drag_move)
            widget.bind("<ButtonRelease-1>", self._on_drag_end)
            widget.bind("<Button-3>", self._show_context_menu)

    def _details_window_alpha(self) -> float:
        return min(1.0, float(self.config.get("window_alpha", 0.95)) + 0.03)

    def _build_expanded_panel(self) -> None:
        # Host the 200+ expanded widgets inside a detached borderless Toplevel so self.root
        # ALWAYS stays a lightweight ~18-HWND bar (prevents Win32 WS_EX_LAYERED + 200-HWND drag lag!).
        dwin = tk.Toplevel(self.root)
        dwin.withdraw()
        dwin.overrideredirect(True)
        dwin.attributes("-topmost", bool(self._effective_topmost))
        det_alpha = self._details_window_alpha()
        if det_alpha < 0.995:
            dwin.attributes("-alpha", det_alpha)
        dwin.configure(bg=self.theme["border"])
        dwin.protocol("WM_DELETE_WINDOW", lambda: self.set_expanded(False))
        self._details_win = dwin
        self._details_outer = tk.Frame(dwin, bg=self.theme["border"], padx=1, pady=1)
        self._details_outer.pack(fill="both", expand=True)
        self._details = tk.Frame(self._details_outer, bg=self.theme["panel_bg"], padx=10, pady=0)
        self._details.pack(fill="both", expand=True)
        self._details.bind("<Configure>", lambda _e: self._schedule_wallpaper_redraw(immediate=False))

        # Detached wallpaper backdrop layer (stays hidden at 0 cost when wallpaper_source == "none")
        self._wp_bg_label = tk.Label(self._details, bd=0, highlightthickness=0, bg=self.theme["panel_bg"])
        self._wp_banner_canvas = tk.Canvas(
            self._details,
            height=110,
            highlightthickness=0,
            bd=0,
            bg=self.theme["panel_bg"],
            cursor="hand2",
        )
        self._wp_banner_canvas.bind("<Button-1>", lambda _e: self.open_appearance_window())
        self._wp_banner_canvas.bind("<Configure>", lambda _e: self._schedule_wallpaper_redraw(immediate=False))

        self._top_sep = tk.Frame(self._details, height=1, bg=self.theme["border_soft"])
        self._top_sep.pack(fill="x", pady=(0, 8))

        # --- Module 1: Health Header + Account Quota + Daily Steps ---
        self._card_head = tk.Frame(self._details, padx=10, pady=8, highlightthickness=1)
        self._card_head.pack(fill="x", pady=(0, 8))

        head_row1 = tk.Frame(self._card_head)
        head_row1.pack(fill="x")
        self._lbl_headline = tk.Label(head_row1, text="T0 健康 · 等待数据", font=(UI_FONT, 10, "bold"), anchor="w")
        self._lbl_headline.pack(side="left", fill="x", expand=True)
        self._lbl_clock = tk.Label(head_row1, text="--:--:--", font=(MONO_FONT, 9), anchor="e")
        self._lbl_clock.pack(side="right")
        self._lbl_custom_subtitle = tk.Label(head_row1, text="", font=(UI_FONT, 8), anchor="e")

        head_row2 = tk.Frame(self._card_head)
        head_row2.pack(fill="x", pady=(5, 4))
        self._lbl_acc_pill = tk.Label(head_row2, text="离线 ▾", font=(MONO_FONT, 9, "bold"), padx=6, pady=1, cursor="hand2")
        self._lbl_acc_pill.pack(side="left", padx=(0, 6))
        self._lbl_acc_pill.bind("<Button-1>", self._show_account_selector_menu)
        self._lbl_tier_badge = tk.Label(head_row2, text="", font=(UI_FONT, 7, "bold"), padx=5, pady=1)
        self._lbl_back_live = tk.Label(head_row2, text="↩ 当前", font=(UI_FONT, 7, "bold"), padx=5, pady=1, cursor="hand2")
        self._lbl_back_live.bind("<Button-1>", lambda _e: self.reset_live_view())
        self._lbl_acc_5h = tk.Label(head_row2, text="5h —", font=(MONO_FONT, 9))
        self._lbl_acc_5h.pack(side="left", padx=(0, 10))
        self._lbl_acc_wk = tk.Label(head_row2, text="周 —", font=(MONO_FONT, 9))
        self._lbl_acc_wk.pack(side="left")
        for acc_w in (self._lbl_acc_pill, self._lbl_tier_badge, self._lbl_acc_5h, self._lbl_acc_wk):
            acc_w.bind("<Enter>", self._show_acc_tooltip)
            acc_w.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._lbl_settings_btn = tk.Label(head_row2, text="⚙ 设置", font=(UI_FONT, 8), padx=6, pady=1, cursor="hand2")
        self._lbl_settings_btn.pack(side="right")
        self._lbl_settings_btn.bind("<Button-1>", lambda _e: self.open_settings_window())
        self._lbl_settings_btn.bind("<Enter>", lambda _e: self._lbl_settings_btn.configure(bg=self.theme["btn_hover"]))
        self._lbl_settings_btn.bind("<Leave>", lambda _e: self._lbl_settings_btn.configure(bg=self.theme["btn_bg"]))

        self._lbl_theme_tag = tk.Label(head_row2, text="🎨 星蓝", font=(UI_FONT, 8), padx=6, pady=1, cursor="hand2")
        self._lbl_theme_tag.pack(side="right", padx=(0, 4))
        self._lbl_theme_tag.bind("<Button-1>", lambda _e: self.open_appearance_window())
        self._lbl_theme_tag.bind("<Button-3>", lambda _e: self.cycle_theme())
        self._lbl_theme_tag.bind("<Enter>", lambda _e: self._lbl_theme_tag.configure(bg=self.theme["btn_hover"]))
        self._lbl_theme_tag.bind("<Leave>", lambda _e: self._lbl_theme_tag.configure(bg=self.theme["btn_bg"]))

        self._head_row_pools = tk.Frame(self._card_head)
        self._lbl_pool_secondary = tk.Label(self._head_row_pools, text="", font=(MONO_FONT, 8), anchor="w")
        self._lbl_pool_secondary.pack(side="left", fill="x", expand=True)
        for pw in (self._head_row_pools, self._lbl_pool_secondary):
            pw.bind("<Enter>", self._show_acc_tooltip)
            pw.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._head_row_scope = tk.Frame(self._card_head)
        self._head_row_scope.pack(fill="x", pady=(0, 4))
        self._lbl_range_prefix = tk.Label(self._head_row_scope, text="范围", font=(UI_FONT, 7))
        self._lbl_range_prefix.pack(side="left", padx=(0, 4))
        self._range_bar = tk.Frame(self._head_row_scope)
        self._range_bar.pack(side="left")
        self._range_buttons: Dict[str, tk.Label] = {}
        for rk in ("30m", "6h", "today", "7d"):
            r_short, _r_full = HISTORY_RANGE_SPECS[rk]
            rb = tk.Label(self._range_bar, text=r_short, font=(UI_FONT, 7), padx=5, pady=1, cursor="hand2")
            rb.pack(side="left", padx=(0, 3))
            rb.bind("<Button-1>", lambda _e, k=rk: self.set_history_range(k))
            self._range_buttons[rk] = rb
        self._lbl_scope_hint = tk.Label(self._head_row_scope, text="自动跟随当前", font=(UI_FONT, 7), anchor="e")
        self._lbl_scope_hint.pack(side="right")

        head_row3 = tk.Frame(self._card_head)
        head_row3.pack(fill="x", pady=(2, 3))
        self._lbl_steps_title = tk.Label(head_row3, text="近24h请求步数保护线", font=(UI_FONT, 8))
        self._lbl_steps_title.pack(side="left")
        self._lbl_steps_val = tk.Label(head_row3, text="0 / 1200 (0%)", font=(MONO_FONT, 8, "bold"))
        self._lbl_steps_val.pack(side="right")

        self._steps_canvas = tk.Canvas(self._card_head, height=7, highlightthickness=0, bd=0)
        self._steps_canvas.pack(fill="x")
        self._steps_canvas.bind("<Configure>", lambda _e: self._draw_steps_progress(self._last_steps_pct, self._last_steps_color))
        for stw in (self._lbl_steps_title, self._lbl_steps_val, self._steps_canvas):
            stw.bind("<Enter>", self._show_steps_tooltip)
            stw.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        head_row_slots = tk.Frame(self._card_head)
        head_row_slots.pack(fill="x", pady=(6, 3))
        self._head_row_slots = head_row_slots
        self._lbl_slots_title = tk.Label(
            head_row_slots,
            text="本地会话 (详情 ▾)",
            font=(UI_FONT, 8),
            cursor="hand2",
        )
        self._lbl_slots_title.pack(side="left")
        self._lbl_slots_title.bind("<Button-1>", lambda _e: self.open_slots_window())

        self._btn_slots_auto = tk.Label(
            head_row_slots,
            text="自动:关",
            font=(UI_FONT, 7, "bold"),
            padx=5,
            pady=1,
            cursor="hand2",
        )
        self._btn_slots_auto.pack(side="right", padx=(4, 0))
        self._btn_slots_auto.bind("<Button-1>", lambda _e: self.toggle_auto_clean_slots())

        self._btn_slots_clean = tk.Label(
            head_row_slots,
            text="清理",
            font=(UI_FONT, 7, "bold"),
            padx=5,
            pady=1,
            cursor="hand2",
        )
        self._btn_slots_clean.pack(side="right", padx=(5, 0))
        self._btn_slots_clean.bind("<Button-1>", lambda _e: self.trigger_manual_subagent_cleanup())

        self._lbl_slots_val = tk.Label(
            head_row_slots,
            text="—",
            font=(MONO_FONT, 8, "bold"),
            cursor="hand2",
        )
        self._lbl_slots_val.pack(side="right")
        self._lbl_slots_val.bind("<Button-1>", lambda _e: self.open_slots_window())

        self._slots_canvas = tk.Canvas(self._card_head, height=7, highlightthickness=0, bd=0, cursor="hand2")
        if int(self.config.get("slot_cap", 0) or 0) > 0:
            self._slots_canvas.pack(fill="x")
        self._slots_canvas.bind("<Configure>", lambda _e: self._draw_slots_progress(self._last_slots_pct, self._last_slots_color))
        self._slots_canvas.bind("<Button-1>", lambda _e: self.open_slots_window())

        for slw in (self._lbl_slots_title, self._lbl_slots_val, self._slots_canvas):
            slw.bind("<Enter>", self._show_slots_tooltip)
            slw.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._slot_risk_frame = tk.Frame(self._card_head, padx=7, pady=4, highlightthickness=1, cursor="hand2")
        self._lbl_slot_risk = tk.Label(
            self._slot_risk_frame,
            text="",
            font=(UI_FONT, 8, "bold"),
            anchor="w",
            justify="left",
            wraplength=640,
            cursor="hand2",
        )
        self._lbl_slot_risk.pack(fill="x")
        self._slot_risk_frame.bind("<Button-1>", lambda _e: self.open_slots_window())
        self._lbl_slot_risk.bind("<Button-1>", lambda _e: self.open_slots_window())

        # Dynamic auto-update prompt banner (hidden at 0px until a newer version is detected)
        # Pack right-side action buttons FIRST so high-DPI / narrow windows never clip buttons.
        self._update_banner_frame = tk.Frame(self._card_head, padx=8, pady=5, highlightthickness=1)
        self._update_banner_top = tk.Frame(self._update_banner_frame)
        self._update_banner_top.pack(fill="x")
        self._update_banner_btns = tk.Frame(self._update_banner_top)
        self._update_banner_btns.pack(side="right", padx=(6, 0))

        self._lbl_update_banner = tk.Label(
            self._update_banner_top,
            text="",
            font=(UI_FONT, 8, "bold"),
            anchor="w",
            justify="left",
            wraplength=360,
        )
        self._lbl_update_banner.pack(side="left", fill="x", expand=True)

        def _sync_update_wrap(_event: tk.Event) -> None:
            try:
                total_w = int(self._update_banner_top.winfo_width())
                btns_w = int(self._update_banner_btns.winfo_reqwidth())
                if total_w > 120:
                    self._lbl_update_banner.configure(wraplength=max(160, total_w - btns_w - 18))
            except tk.TclError:
                pass

        self._update_banner_top.bind("<Configure>", _sync_update_wrap)

        self._btn_update_now = tk.Label(
            self._update_banner_btns,
            text="立即更新重启",
            font=(UI_FONT, 8, "bold"),
            padx=7,
            pady=1,
            cursor="hand2",
        )
        self._btn_update_now.pack(side="left", padx=(0, 4))
        self._btn_update_now.bind("<Button-1>", lambda _e: self._on_btn_update_now_click())

        self._btn_update_auto = tk.Label(
            self._update_banner_btns,
            text="后台下载",
            font=(UI_FONT, 8),
            padx=6,
            pady=1,
            cursor="hand2",
        )
        self._btn_update_auto.pack(side="left", padx=(0, 4))
        self._btn_update_auto.bind("<Button-1>", lambda _e: self.cycle_update_mode())

        self._btn_update_dismiss = tk.Label(
            self._update_banner_btns,
            text="忽略",
            font=(UI_FONT, 8),
            padx=5,
            pady=1,
            cursor="hand2",
        )
        self._btn_update_dismiss.pack(side="left")
        self._btn_update_dismiss.bind("<Button-1>", lambda _e: self.dismiss_current_update())

        # --- Module 2: 2-Column Diagnostics (Real-time Speed + Large Context Freshness) ---
        self._mid_row = tk.Frame(self._details)
        self._mid_row.pack(fill="x", pady=(0, 8))
        self._mid_row.grid_columnconfigure(0, weight=1, uniform="mid")
        self._mid_row.grid_columnconfigure(1, weight=1, uniform="mid")

        self._card_speed = tk.Frame(self._mid_row, padx=10, pady=8, highlightthickness=1)
        self._card_speed.grid(row=0, column=0, sticky="nsew", padx=(0, 4))
        sp_top = tk.Frame(self._card_speed)
        sp_top.pack(fill="x")
        self._lbl_speed_title = tk.Label(sp_top, text="平均速度与首字", font=(UI_FONT, 8))
        self._lbl_speed_title.pack(side="left")
        self._lbl_pin_badge = tk.Label(sp_top, text="", font=(MONO_FONT, 7, "bold"), padx=4, pady=0, cursor="hand2")
        self._lbl_pin_badge.bind("<Button-1>", lambda _e: self.set_pinned_conversation(None))
        self._lbl_models_badge = tk.Label(sp_top, text="", font=(UI_FONT, 7, "bold"), padx=4, pady=0)
        self._lbl_ttft = tk.Label(sp_top, text="TTFT —", font=(MONO_FONT, 8))
        self._lbl_ttft.pack(side="right")
        sp_bot = tk.Frame(self._card_speed)
        sp_bot.pack(fill="x", pady=(4, 0))
        self._lbl_tps_big = tk.Label(sp_bot, text="— t/s", font=(MONO_FONT, 12, "bold"))
        self._lbl_tps_big.pack(side="left")
        self._lbl_speed_badge = tk.Label(sp_bot, text="待采样", font=(UI_FONT, 8, "bold"), padx=6, pady=1)
        self._lbl_speed_badge.pack(side="right")
        self._lbl_ttft_stats = tk.Label(self._card_speed, text="近10步 TTFT 待采样", font=(MONO_FONT, 8), anchor="w")
        self._lbl_ttft_stats.pack(fill="x", pady=(3, 0))
        for sw in (self._card_speed, sp_top, sp_bot, self._lbl_speed_title, self._lbl_models_badge, self._lbl_ttft, self._lbl_tps_big, self._lbl_speed_badge, self._lbl_ttft_stats):
            sw.bind("<Enter>", self._show_speed_tooltip)
            sw.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        self._card_fresh = tk.Frame(self._mid_row, padx=10, pady=8, highlightthickness=1)
        self._card_fresh.grid(row=0, column=1, sticky="nsew", padx=(4, 0))
        fr_top = tk.Frame(self._card_fresh)
        fr_top.pack(fill="x")
        self._lbl_fresh_title = tk.Label(fr_top, text="大上下文缓存保鲜 (≥100K)", font=(UI_FONT, 8))
        self._lbl_fresh_title.pack(side="left")
        self._lbl_fresh_count = tk.Label(fr_top, text="", font=(UI_FONT, 7, "bold"), padx=5, pady=0)
        self._lbl_fresh_sub = tk.Label(self._card_fresh, text="当前无活跃大对话", font=(MONO_FONT, 8), anchor="w")
        self._lbl_fresh_sub.pack(fill="x", pady=(4, 0))
        self._lbl_fresh_big = tk.Label(self._card_fresh, text="闲置", font=(MONO_FONT, 11, "bold"), anchor="w")
        self._lbl_fresh_big.pack(fill="x", pady=(2, 0))
        for fw in (self._card_fresh, fr_top, self._lbl_fresh_title, self._lbl_fresh_count, self._lbl_fresh_sub, self._lbl_fresh_big):
            fw.bind("<Enter>", self._show_freshness_tooltip)
            fw.bind("<Leave>", lambda _e: self._hide_conv_tooltip())

        # --- Module 3: Active Conversations (Categorized + Scrollable + Resizable) ---
        self._card_convs = tk.Frame(self._details, padx=10, pady=8, highlightthickness=1)
        self._card_convs.pack(fill="x", pady=(0, 8))
        conv_hdr = tk.Frame(self._card_convs)
        conv_hdr.pack(fill="x", pady=(0, 2))
        self._lbl_convs_title = tk.Label(conv_hdr, text="活跃对话 · TTFT 与缓存", font=(UI_FONT, 9, "bold"))
        self._lbl_convs_title.pack(side="left")

        self._filter_bar = tk.Frame(conv_hdr)
        self._filter_bar.pack(side="right")
        self._filter_buttons: Dict[str, tk.Label] = {}
        for f_key, f_lbl in (("main", "主对话"), ("subagent", "子代理"), ("all", "全部")):
            fb = tk.Label(
                self._filter_bar,
                text=f_lbl,
                font=(UI_FONT, 8),
                padx=6,
                pady=1,
                cursor="hand2",
            )
            fb.pack(side="left", padx=(4, 0))
            fb.bind("<Button-1>", lambda _e, k=f_key: self.set_conv_filter(k))
            self._filter_buttons[f_key] = fb

        self._lbl_convs_hint = tk.Label(
            self._card_convs,
            text="点行看长线曲线 · 右两列为近10步平均命中/平均速度 │ 绿命中 紫压缩 橙冷启 红异常",
            font=(UI_FONT, 7),
            anchor="w",
        )
        self._lbl_convs_hint.pack(fill="x", pady=(0, 4))

        self._convs_viewport_wrap = tk.Frame(self._card_convs)
        self._convs_viewport_wrap.pack(fill="x")
        self._conv_viewport = tk.Canvas(
            self._convs_viewport_wrap,
            height=self._conv_list_rows * self._conv_row_px,
            highlightthickness=0,
            bd=0,
        )
        self._conv_viewport.pack(side="left", fill="both", expand=True)

        self._conv_scrollbar = tk.Canvas(
            self._convs_viewport_wrap,
            width=7,
            height=self._conv_list_rows * self._conv_row_px,
            highlightthickness=0,
            bd=0,
            cursor="hand2",
        )
        self._conv_scrollbar.pack(side="right", fill="y", padx=(4, 0))
        self._conv_scrollbar.bind("<ButtonPress-1>", self._on_scrollbar_press)
        self._conv_scrollbar.bind("<B1-Motion>", self._on_scrollbar_drag)
        self._conv_scrollbar.bind("<Configure>", lambda _e: self._sync_custom_scrollbar())

        self._convs_table = tk.Frame(self._conv_viewport)
        self._convs_table.grid_columnconfigure(1, weight=1)
        self._conv_win_id = self._conv_viewport.create_window((0, 0), window=self._convs_table, anchor="nw")
        self._conv_viewport.bind(
            "<Configure>",
            lambda e: (self._conv_viewport.itemconfigure(self._conv_win_id, width=e.width), self._sync_custom_scrollbar()),
        )
        self._convs_table.bind("<Configure>", lambda _e: self._update_conv_scrollregion())

        for sc_w in (self._card_convs, self._convs_viewport_wrap, self._conv_viewport, self._convs_table, self._conv_scrollbar):
            sc_w.bind("<MouseWheel>", self._on_conv_mousewheel)

        self._conv_rows: List[Dict[str, Any]] = []
        self._lbl_convs_empty = tk.Label(self._convs_table, text="当前分类暂无活跃对话记录", font=(UI_FONT, 8), anchor="w")
        self._lbl_convs_empty.bind("<MouseWheel>", self._on_conv_mousewheel)
        self._lbl_convs_trunc = tk.Label(self._convs_table, text="", font=(UI_FONT, 7), anchor="w")
        self._lbl_convs_trunc.bind("<MouseWheel>", self._on_conv_mousewheel)
        for r_idx in range(24):
            lbl_id = tk.Label(self._convs_table, text="", font=(MONO_FONT, 9, "bold"), anchor="w", cursor="hand2")
            lbl_title = tk.Label(self._convs_table, text="", font=(UI_FONT, 8), anchor="w", cursor="hand2")
            lbl_mod = tk.Label(self._convs_table, text="", font=(UI_FONT, 8), anchor="w", cursor="hand2")
            lbl_ctx = tk.Label(self._convs_table, text="", font=(MONO_FONT, 8), anchor="e", width=6, cursor="hand2")
            ttft_cv = tk.Canvas(self._convs_table, width=68, height=16, highlightthickness=0, bd=0, cursor="hand2")
            lbl_ttft = tk.Label(self._convs_table, text="", font=(MONO_FONT, 8), anchor="e", width=5, cursor="hand2")
            bar_cv = tk.Canvas(self._convs_table, width=98, height=16, highlightthickness=0, bd=0, cursor="hand2")
            lbl_hit = tk.Label(self._convs_table, text="", font=(MONO_FONT, 8, "bold"), anchor="e", width=6, cursor="hand2")
            lbl_spd = tk.Label(self._convs_table, text="", font=(MONO_FONT, 8), anchor="e", width=7, cursor="hand2")
            for hover_w in (lbl_id, lbl_title, lbl_mod, lbl_ctx, ttft_cv, lbl_ttft, bar_cv, lbl_hit, lbl_spd):
                hover_w.bind("<Enter>", lambda e, idx=r_idx: self._on_conv_row_enter(idx, e))
                hover_w.bind("<Leave>", lambda _e, idx=r_idx: self._on_conv_row_leave(idx))
                hover_w.bind("<Button-1>", lambda _e, idx=r_idx: self._on_conv_row_click(idx))
                hover_w.bind("<Button-3>", lambda e, idx=r_idx: self._on_conv_row_right_click(idx, e))
                hover_w.bind("<MouseWheel>", self._on_conv_mousewheel)
            self._conv_rows.append(
                {
                    "row": r_idx,
                    "id": lbl_id,
                    "title": lbl_title,
                    "model": lbl_mod,
                    "ctx": lbl_ctx,
                    "ttft_canvas": ttft_cv,
                    "ttft_val": lbl_ttft,
                    "canvas": bar_cv,
                    "hit": lbl_hit,
                    "speed": lbl_spd,
                }
            )

        # --- Module 4: Sliding-Window Language Server Log Monitor ---
        self._card_logs = tk.Frame(self._details, padx=10, pady=8, highlightthickness=1)
        self._card_logs.pack(fill="x", pady=(0, 8))
        log_hdr = tk.Frame(self._card_logs)
        log_hdr.pack(fill="x", pady=(0, 6))
        self._lbl_logs_title = tk.Label(log_hdr, text="底层日志滑动窗监控（近 30 分钟 / 今日）", font=(UI_FONT, 9, "bold"))
        self._lbl_logs_title.pack(side="left")

        self._log_grid = tk.Frame(self._card_logs)
        self._log_grid.pack(fill="x")
        self._log_cells: Dict[str, Dict[str, Any]] = {}
        cell_specs = [
            ("503", _LOG_CELL_TITLES["503"]),
            ("timeout", _LOG_CELL_TITLES["timeout"]),
            ("403", _LOG_CELL_TITLES["403"]),
            ("retry", _LOG_CELL_TITLES["retry"]),
        ]
        for idx, (key, title) in enumerate(cell_specs):
            self._log_grid.grid_columnconfigure(idx, weight=1, uniform="lg")
            box = tk.Frame(self._log_grid, padx=6, pady=5, highlightthickness=1, cursor="hand2")
            box.grid(row=0, column=idx, sticky="nsew", padx=(0 if idx == 0 else 3, 0 if idx == 3 else 3))
            lbl_t = tk.Label(box, text=title, font=(UI_FONT, 8), cursor="hand2")
            lbl_t.pack()
            lbl_v = tk.Label(box, text="0 / 0", font=(MONO_FONT, 10, "bold"), cursor="hand2")
            lbl_v.pack(pady=(2, 0))
            for cw in (box, lbl_t, lbl_v):
                cw.bind("<Enter>", lambda e, k=key: self._show_log_cell_tooltip(k, e))
                cw.bind("<Leave>", lambda _e: self._hide_conv_tooltip())
                cw.bind("<Button-1>", lambda _e, k=key: self._copy_log_cell_timeline(k))
            self._log_cells[key] = {"box": box, "title": lbl_t, "val": lbl_v}

        self._banner_frame = tk.Frame(self._card_logs, padx=8, pady=5, highlightthickness=1)
        self._banner_frame.pack(fill="x", pady=(6, 0))
        self._lbl_banner = tk.Label(self._banner_frame, text="纯本地只读监控运行中", font=(UI_FONT, 8), anchor="w", justify="left", wraplength=700)
        self._lbl_banner.pack(fill="x")

        def _sync_banner_wrap(e: tk.Event) -> None:
            try:
                w = max(320, int(e.width) - 20)
                if int(self._lbl_banner.cget("wraplength") or 0) != w:
                    self._lbl_banner.configure(wraplength=w)
            except (tk.TclError, ValueError):
                pass

        self._banner_frame.bind("<Configure>", _sync_banner_wrap)

        # --- Module 5: Quick Action Bar + Bottom Height Resize Grip ---
        self._actions_row = tk.Frame(self._details, pady=2)
        self._actions_row.pack(fill="x", pady=(0, 4))
        for i in range(5):
            self._actions_row.grid_columnconfigure(i, weight=1, uniform="act")

        self._action_buttons: Dict[str, tk.Label] = {}
        btn_specs = [
            ("topmost", "置顶:开", self.toggle_topmost),
            ("notify", "通知:开", self.toggle_notifications),
            ("copy", "复制摘要", self.copy_summary_to_clipboard),
            ("logs", "日志目录", self.open_logs_folder),
            ("quit", "退出", self.shutdown),
        ]
        for i, (key, text, cmd) in enumerate(btn_specs):
            btn = tk.Label(
                self._actions_row,
                text=text,
                font=(UI_FONT, 8),
                padx=6,
                pady=5,
                cursor="hand2",
                highlightthickness=1,
            )
            btn.grid(row=0, column=i, sticky="ew", padx=(0 if i == 0 else 3, 0 if i == 4 else 3))
            btn.bind("<Button-1>", lambda _e, fn=cmd: fn())
            btn.bind("<Enter>", lambda _e, b=btn: b.configure(bg=self.theme["btn_hover"]))
            btn.bind("<Leave>", lambda _e, b=btn: b.configure(bg=self.theme["btn_bg"]))
            self._action_buttons[key] = btn

        self._resize_grip = tk.Canvas(
            self._details,
            height=9,
            highlightthickness=0,
            bd=0,
            cursor="sb_v_double_arrow",
        )
        self._resize_grip.pack(fill="x", pady=(0, 3))
        self._resize_grip.bind("<ButtonPress-1>", self._on_resize_start)
        self._resize_grip.bind("<B1-Motion>", self._on_resize_drag)
        self._resize_grip.bind("<ButtonRelease-1>", self._on_resize_end)
        self._resize_grip.bind("<Configure>", lambda _e: self._draw_resize_grip())

    def _bind_recursive_context_menu(self, root_widget: tk.Widget) -> None:
        if not self._expanded_built:
            return
        excluded = set(self._action_buttons.values())
        excluded.add(self._lbl_theme_tag)
        for row_ui in self._conv_rows:
            for k in ("id", "title", "model", "ctx", "ttft_canvas", "ttft_val", "canvas", "hit", "speed"):
                excluded.add(row_ui[k])
        stack = [root_widget]
        while stack:
            w = stack.pop()
            if w in excluded:
                continue
            w.bind("<Button-3>", self._show_context_menu)
            stack.extend(w.winfo_children())

    def _build_context_menu(self) -> None:
        self._ctx_menu = tk.Menu(self.root, tearoff=False)
        self._ctx_menu.add_command(label="展开 / 收起体检详情", command=self.toggle_expand)
        self._ctx_menu.add_command(label="外观与壁纸工作室…", command=self.open_appearance_window)
        self._ctx_menu.add_command(label="参数设置", command=self.open_settings_window)
        self._ctx_theme_menu = tk.Menu(self._ctx_menu, tearoff=False)
        self._var_ctx_theme = tk.StringVar(master=self.root, value=str(self.config.get("theme", "midnight_blue")))
        for tkey in THEME_ORDER:
            self._ctx_theme_menu.add_radiobutton(
                label=THEMES[tkey]["display_name"],
                variable=self._var_ctx_theme,
                value=tkey,
                command=lambda k=tkey: self.set_theme(k),
            )
        self._ctx_menu.add_cascade(label="快速切换主题", menu=self._ctx_theme_menu)
        self._ctx_menu.add_separator()
        self._ctx_menu.add_checkbutton(label="窗口置顶", variable=self._var_topmost, command=self.toggle_topmost)
        self._ctx_menu.add_checkbutton(label="开机自启动", variable=self._var_startup, command=self.toggle_startup)
        self._ctx_menu.add_checkbutton(label="启动时缩进托盘", variable=self._var_start_min, command=self.toggle_start_minimized)
        self._ctx_menu.add_checkbutton(label="启用异常通知", variable=self._var_notifications, command=self.toggle_notifications)
        self._ctx_menu.add_checkbutton(label="自动清理老旧子代理", variable=self._var_auto_clean, command=self.toggle_auto_clean_slots)
        self._ctx_menu.add_checkbutton(label="后台检查更新提示", variable=self._var_update_check, command=self.toggle_update_check_enabled)
        self._ctx_update_mode_menu = tk.Menu(self._ctx_menu, tearoff=False)
        self._ctx_update_mode_menu.add_radiobutton(
            label="后台下载（下次启动自动生效）",
            variable=self._var_update_mode,
            value="download",
            command=lambda: self.set_update_mode("download"),
        )
        self._ctx_update_mode_menu.add_radiobutton(
            label="自动下载并立即重启",
            variable=self._var_update_mode,
            value="auto_restart",
            command=lambda: self.set_update_mode("auto_restart"),
        )
        self._ctx_update_mode_menu.add_radiobutton(
            label="仅提示（手动点击更新）",
            variable=self._var_update_mode,
            value="notify",
            command=lambda: self.set_update_mode("notify"),
        )
        self._ctx_menu.add_cascade(label="更新方式", menu=self._ctx_update_mode_menu)
        self._ctx_menu.add_separator()
        self._ctx_menu.add_command(label="查看本地会话与清理详情", command=self.open_slots_window)
        self._ctx_menu.add_command(label=self._format_clean_menu_label(), command=self.trigger_manual_subagent_cleanup)
        self._ctx_clean_menu_idx = self._ctx_menu.index("end")
        self._ctx_menu.add_command(
            label=self._format_update_menu_label(),
            command=lambda: self.root.after_idle(self.check_or_apply_update),
        )
        self._ctx_update_menu_idx = self._ctx_menu.index("end")
        self._ctx_menu.add_separator()
        self._ctx_menu.add_command(label="立即刷新采样", command=self.request_immediate_poll)
        self._ctx_menu.add_command(label="复制文字体检摘要", command=self.copy_summary_to_clipboard)
        self._ctx_menu.add_command(label="打开日志目录", command=self.open_logs_folder)
        self._ctx_menu.add_separator()
        self._ctx_menu.add_command(label="隐藏到系统托盘", command=self.hide_window)
        self._ctx_menu.add_command(label="重启监控", command=lambda: self.root.after_idle(self.restart_app))
        self._ctx_menu.add_command(label="退出", command=lambda: self.root.after_idle(self.shutdown))

    def _ensure_expanded_panel(self) -> None:
        if self._expanded_built:
            return
        self._build_expanded_panel()
        self._expanded_built = True
        self._bind_recursive_context_menu(self._details)
        self._apply_expanded_theme_colors()
        if self._pending_update_banner is not None:
            text, is_error, badge_ver = self._pending_update_banner
            self._update_banner_visible = False
            self._show_update_banner(text, is_error=is_error, badge_ver=badge_ver)
        if time.monotonic() < self._temp_banner_until and self._temp_banner_text:
            self._lbl_banner.configure(text=self._temp_banner_text)

    def _apply_collapsed_theme_colors(self) -> None:
        t = self.theme
        self.root.configure(bg=t["border"])
        self._outer.configure(bg=t["border"])
        self._surface.configure(bg=t["panel_bg"])
        self._bar.configure(bg=t["panel_bg"])
        self._dot_canvas.configure(bg=t["panel_bg"])
        self._lbl_bar_status.configure(bg=t["panel_bg"])
        self._lbl_bar_cache_k.configure(bg=t["panel_bg"], fg=t["text_secondary"])
        self._lbl_bar_cache_v.configure(bg=t["panel_bg"])
        for sep in (self._sep1, self._sep2, self._sep3, self._sep4, self._sep5, self._sep_upd):
            sep.configure(bg=t["panel_bg"], fg=t["divider"])
        self._lbl_bar_tps.configure(bg=t["panel_bg"])
        self._lbl_bar_fresh.configure(bg=t["panel_bg"])
        self._lbl_bar_acc.configure(bg=t["panel_bg"], fg=t["text_secondary"])
        self._lbl_bar_steps.configure(bg=t["panel_bg"], fg=t["text_secondary"])
        self._lbl_bar_slots.configure(bg=t["panel_bg"])
        self._lbl_bar_update.configure(bg=t["panel_bg"], fg=t["cyan"])
        for b in (self._btn_expand, self._btn_hide):
            b.configure(bg=t["panel_bg"], fg=t["text_secondary"])

    def _apply_expanded_theme_colors(self) -> None:
        if not self._expanded_built:
            return
        t = self.theme
        if self._details_win is not None:
            try:
                self._details_win.configure(bg=t["border"])
            except tk.TclError:
                pass
        if self._details_outer is not None:
            try:
                self._details_outer.configure(bg=t["border"])
            except tk.TclError:
                pass
        self._details.configure(bg=t["panel_bg"])
        self._top_sep.configure(bg=t["border_soft"])
        self._mid_row.configure(bg=t["panel_bg"])
        self._actions_row.configure(bg=t["panel_bg"])

        for card in (self._card_head, self._card_speed, self._card_fresh, self._card_convs, self._card_logs):
            card.configure(bg=t["card_bg"], highlightbackground=t["border_soft"], highlightcolor=t["border_soft"])
            for child in card.winfo_children():
                if isinstance(child, tk.Frame) and child not in (
                    self._banner_frame,
                    self._slot_risk_frame,
                    self._update_banner_frame,
                ):
                    child.configure(bg=t["card_bg"])

        self._lbl_headline.configure(bg=t["card_bg"])
        self._lbl_clock.configure(bg=t["card_bg"], fg=t["text_secondary"])
        if hasattr(self, "_lbl_custom_subtitle"):
            self._lbl_custom_subtitle.configure(bg=t["card_bg"], fg=t["cyan"])
        self._lbl_acc_pill.configure(bg=t["card_alt_bg"], fg=t["text_primary"])
        self._lbl_tier_badge.configure(bg=t["purple_bg"], fg=t["purple"])
        self._lbl_back_live.configure(bg=t["btn_hover"], fg=t["cyan"])
        self._lbl_acc_5h.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_acc_wk.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_settings_btn.configure(bg=t["btn_bg"], fg=t["btn_text"])
        eff_cfg = self._active_appearance_config()
        shown_theme_key = getattr(self, "_preview_theme_name", None) or str(eff_cfg.get("theme", "midnight_blue"))
        short_th = get_theme_short_label(str(shown_theme_key))
        self._lbl_theme_tag.configure(
            bg=t["btn_bg"],
            fg=t["cyan"],
            text=f"🎨 {short_th}",
        )
        self._head_row_pools.configure(bg=t["card_bg"])
        self._lbl_pool_secondary.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_range_prefix.configure(bg=t["card_bg"], fg=t["text_muted"])
        self._range_bar.configure(bg=t["card_bg"])
        self._lbl_scope_hint.configure(bg=t["card_bg"], fg=t["text_muted"])
        self._refresh_range_buttons()
        self._lbl_steps_title.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_steps_val.configure(bg=t["card_bg"], fg=t["text_primary"])
        self._steps_canvas.configure(bg=t["card_bg"])
        self._lbl_slots_title.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_slots_val.configure(bg=t["card_bg"], fg=t["text_primary"])
        self._btn_slots_clean.configure(bg=t["btn_bg"], fg=t["btn_text"])
        self._slots_canvas.configure(bg=t["card_bg"])
        self._slot_risk_frame.configure(bg=t["red_bg"], highlightbackground=t["red"], highlightcolor=t["red"])
        self._lbl_slot_risk.configure(bg=t["red_bg"], fg=t["red"])
        self._sync_slots_auto_button()
        self._apply_update_banner_theme()

        self._lbl_speed_title.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_pin_badge.configure(bg=t["btn_hover"], fg=t["cyan"])
        self._lbl_models_badge.configure(bg=t["card_alt_bg"], fg=t["cyan"])
        self._lbl_ttft.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_tps_big.configure(bg=t["card_bg"], fg=t["text_primary"])
        self._lbl_speed_badge.configure(bg=t["green_bg"], fg=t["green"])
        self._lbl_ttft_stats.configure(bg=t["card_bg"], fg=t["text_muted"])

        self._lbl_fresh_title.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_fresh_count.configure(bg=t["card_alt_bg"], fg=t["cyan"])
        self._lbl_fresh_sub.configure(bg=t["card_bg"], fg=t["text_secondary"])
        self._lbl_fresh_big.configure(bg=t["card_bg"], fg=t["text_primary"])

        self._lbl_convs_title.configure(bg=t["card_bg"], fg=t["text_primary"])
        self._lbl_convs_hint.configure(bg=t["card_bg"], fg=t["text_muted"])
        self._filter_bar.configure(bg=t["card_bg"])
        self._refresh_filter_buttons()
        self._convs_viewport_wrap.configure(bg=t["card_bg"])
        self._conv_viewport.configure(bg=t["card_bg"])
        self._conv_scrollbar.configure(bg=t["card_bg"])
        self._convs_table.configure(bg=t["card_bg"])
        self._lbl_convs_empty.configure(bg=t["card_bg"], fg=t["text_muted"])
        self._lbl_convs_trunc.configure(bg=t["card_bg"], fg=t["text_muted"])
        for row_ui in self._conv_rows:
            row_ui["id"].configure(bg=t["card_bg"], fg=t["text_primary"])
            row_ui["title"].configure(bg=t["card_bg"], fg=t["text_primary"])
            row_ui["model"].configure(bg=t["card_bg"], fg=t["text_secondary"])
            row_ui["ctx"].configure(bg=t["card_bg"], fg=t["text_secondary"])
            row_ui["ttft_canvas"].configure(bg=t["card_bg"])
            row_ui["ttft_val"].configure(bg=t["card_bg"], fg=t["text_secondary"])
            row_ui["canvas"].configure(bg=t["card_bg"])
            row_ui["hit"].configure(bg=t["card_bg"])
            row_ui["speed"].configure(bg=t["card_bg"])
        self._resize_grip.configure(bg=t["panel_bg"])
        self._draw_resize_grip()
        self._sync_custom_scrollbar()

        self._lbl_logs_title.configure(bg=t["card_bg"], fg=t["text_primary"])
        self._log_grid.configure(bg=t["card_bg"])
        for cell in self._log_cells.values():
            cell["box"].configure(bg=t["card_alt_bg"], highlightbackground=t["border_soft"], highlightcolor=t["border_soft"])
            cell["title"].configure(bg=t["card_alt_bg"], fg=t["text_secondary"])
            cell["val"].configure(bg=t["card_alt_bg"])

        self._banner_frame.configure(bg=t["card_alt_bg"], highlightbackground=t["border_soft"], highlightcolor=t["border_soft"])
        self._lbl_banner.configure(bg=t["card_alt_bg"], fg=t["text_secondary"])

        for btn in self._action_buttons.values():
            btn.configure(bg=t["btn_bg"], fg=t["btn_text"], highlightbackground=t["border_soft"], highlightcolor=t["border_soft"])

        self._sync_action_button_labels()
        self._apply_density_layout()
        self._last_wp_render_sig = None
        self._schedule_wallpaper_redraw(immediate=True)

    def _apply_theme_colors(self) -> None:
        self._hide_conv_tooltip()
        self._apply_collapsed_theme_colors()
        if self._expanded_built:
            self._apply_expanded_theme_colors()

    # ------------------------------------------------------------------ Window geometry & drag
    def _apply_dwm_rounding(self) -> None:
        def _round_win(win: tk.Misc) -> None:
            try:
                win.update_idletasks()
                hwnd = 0
                u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
                if u32 is not None:
                    hwnd = int(u32.GetParent(wintypes.HWND(win.winfo_id())) or 0)
                if not hwnd:
                    hwnd = int(win.winfo_id())
                facade_attr("_apply_win11_rounded_corners", _apply_win11_rounded_corners)(hwnd)
            except Exception:
                pass

        _round_win(self.root)
        if self._expanded and self._details_win is not None:
            _round_win(self._details_win)

    def _place_initial_window(self) -> None:
        vx, vy, vr, vb = facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds)(self.root)
        sw = self.root.winfo_screenwidth()
        w = self.root.winfo_reqwidth()
        h = self.root.winfo_reqheight()
        x = self.config.get("window_x")
        y = self.config.get("window_y")
        if x is None or y is None:
            x = max(12, sw - w - 24)
            y = 22
        x = max(vx + 4, min(vr - w - 4, int(x)))
        y = max(vy + 4, min(vb - h - 44, int(y)))
        self.root.geometry(f"+{x}+{y}")

    def _format_clean_menu_label(self) -> str:
        age = max(30, int(self.config.get("slot_protect_age_min", 120)))
        age_s = f"{age // 60}h" if age % 60 == 0 else f"{age}m"
        return f"立即清理 {age_s} 外子代理"

    def _clamp_window_to_screen(self, force: bool = False) -> None:
        if self._closing:
            return
        if self._is_any_window_dragging() and not force:
            self._pending_clamp = True
            return
        try:
            if not self.root.winfo_exists():
                return
            vx, vy, vr, vb = facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds)(self.root)
            cur_x = int(self.root.winfo_x())
            cur_y = int(self.root.winfo_y())
        except tk.TclError:
            return

        dwin = self._details_win if (self._expanded and self._expanded_built) else None
        if dwin is not None and self._visible:
            try:
                if not dwin.winfo_exists():
                    return
                self.root.update_idletasks()
                dwin.update_idletasks()
                bar_req_w = max(1, int(self.root.winfo_reqwidth()))
                bar_req_h = max(1, int(self.root.winfo_reqheight()))
                det_req_w = max(1, int(dwin.winfo_reqwidth()))
                det_req_h = max(1, int(dwin.winfo_reqheight()))
                avail_total_h = max(240, (vb - 48) - (vy + 4))
                avail_det_h = max(180, avail_total_h - bar_req_h)
                if det_req_h > avail_det_h:
                    cur_vp_h = int(self._conv_viewport.winfo_reqheight())
                    overflow = det_req_h - avail_det_h
                    new_vp_h = max(48, cur_vp_h - overflow)
                    if new_vp_h < cur_vp_h:
                        self._conv_viewport.configure(height=new_vp_h)
                        self._conv_scrollbar.configure(height=new_vp_h)
                        self._sync_custom_scrollbar()
                        dwin.update_idletasks()
                        det_req_w = max(1, int(dwin.winfo_reqwidth()))
                        det_req_h = max(1, int(dwin.winfo_reqheight()))
                target_w = min(max(bar_req_w, det_req_w), max(320, vr - vx - 8))
                new_x = max(vx + 4, min(vr - target_w - 4, cur_x))
                det_x = new_x
                max_bar_y = max(vy + 4, (vb - 44) - (bar_req_h + det_req_h - 1))
                new_y = max(vy + 4, min(max_bar_y, cur_y))
                det_y = new_y + bar_req_h - 1
                self.root.wm_minsize(target_w, 1)
                dwin.wm_minsize(target_w, 1)
                self._root_min_w = target_w
                self.root.geometry(f"{target_w}x{bar_req_h}+{new_x}+{new_y}")
                dwin.geometry(f"{target_w}x{det_req_h}+{det_x}+{det_y}")
                dwin_just_shown = dwin.state() == "withdrawn"
                if dwin_just_shown:
                    dwin.deiconify()
                    dwin.attributes("-topmost", bool(self._effective_topmost))
                    dwin.lift()
                    self.root.lift()
                self.root.update_idletasks()
                dwin.update_idletasks()
                if dwin_just_shown:
                    if self._effective_topmost:
                        self._ensure_topmost_zorder(force=True)
                    else:
                        self._lift_open_aux_windows()
                self._last_expanded_geom_sig = (
                    bar_req_w,
                    bar_req_h,
                    det_req_w,
                    det_req_h,
                    target_w,
                    int(self.root.winfo_x()),
                    int(self.root.winfo_y()),
                    int(self.root.winfo_width()),
                    int(dwin.winfo_width()),
                    int(dwin.winfo_x()),
                    int(dwin.winfo_y()),
                )
                return
            except tk.TclError:
                return

        try:
            if self._root_min_w > 1:
                self.root.wm_minsize(1, 1)
                self._root_min_w = 1
                self.root.geometry("")
            self.root.update_idletasks()
            bar_req_w = max(1, int(self.root.winfo_reqwidth()))
            bar_req_h = max(1, int(self.root.winfo_reqheight()))
            new_x = max(vx + 4, min(vr - bar_req_w - 4, cur_x))
            new_y = max(vy + 4, min(vb - bar_req_h - 44, cur_y))
            self.root.geometry(f"+{new_x}+{new_y}")
            self.root.update_idletasks()
            self._last_expanded_geom_sig = None
        except tk.TclError:
            return

    def _clamp_main_bar_restore_pos(self, nx: int, ny: int, w: int, h: int) -> Tuple[int, int]:
        """Match _clamp_window_to_screen margins & expanded height so drag restore lands in 1 frame."""
        vx, vy, vr, vb = facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds)(self.root)
        target_w = max(1, int(w))
        total_h = max(1, int(h))
        if self._expanded and self._expanded_built and self._details_win is not None:
            try:
                if self._details_win.winfo_exists():
                    det_w = max(1, int(self._details_win.winfo_reqwidth()))
                    det_h = max(1, int(self._details_win.winfo_reqheight()))
                    avail_total_h = max(240, (vb - 48) - (vy + 4))
                    det_h = min(det_h, max(180, avail_total_h - total_h))
                    target_w = min(max(target_w, det_w), max(320, vr - vx - 8))
                    total_h = total_h + det_h - 1
            except tk.TclError:
                pass
        max_x = max(vx + 4, vr - target_w - 4)
        max_y = max(vy + 4, (vb - 44) - total_h)
        cx = max(vx + 4, min(max_x, int(nx)))
        cy = max(vy + 4, min(max_y, int(ny)))
        return (cx, cy)

    def _get_collapsed_bar_size(self) -> Tuple[int, int]:
        try:
            w = int(self.root.winfo_width())
            h = int(self.root.winfo_height())
            if w > 80 and h >= 20:
                return (w, h)
            return (max(240, int(self.root.winfo_reqwidth())), max(28, int(self.root.winfo_reqheight())))
        except tk.TclError:
            return (540, 30)

    def _get_collapsed_bar_height(self) -> int:
        return self._get_collapsed_bar_size()[1]

    def _get_drag_proxy_title(self) -> str:
        parts: List[str] = []
        lbl_st = getattr(self, "_lbl_bar_status", None)
        if lbl_st is not None:
            try:
                st_txt = str(lbl_st.cget("text") or "").strip()
                if st_txt:
                    parts.append(st_txt)
            except tk.TclError:
                pass
        cache_k = ""
        cache_v = ""
        for attr, target in (("_lbl_bar_cache_k", "k"), ("_lbl_bar_cache_v", "v")):
            lbl = getattr(self, attr, None)
            if lbl is not None:
                try:
                    val = str(lbl.cget("text") or "").strip()
                    if target == "k":
                        cache_k = val
                    else:
                        cache_v = val
                except tk.TclError:
                    pass
        if cache_k or cache_v:
            parts.append(" ".join(x for x in (cache_k, cache_v) if x))
        lbl_tps = getattr(self, "_lbl_bar_tps", None)
        if lbl_tps is not None:
            try:
                tps_txt = str(lbl_tps.cget("text") or "").strip()
                if tps_txt:
                    parts.append(tps_txt)
            except tk.TclError:
                pass
        summary = "  ".join(parts)
        return f"● {summary}" if summary else "● 反重力监控"

    def _widget_rel_box_to_root(self, widget: tk.Misc) -> Tuple[int, int, int, int]:
        """Return (x, y, width, height) of a collapsed-bar widget relative to self.root."""
        x = 0
        y = 0
        cur: Optional[tk.Misc] = widget
        steps = 0
        while cur is not None and cur is not self.root and steps < 12:
            x += int(cur.winfo_x())
            y += int(cur.winfo_y())
            cur = getattr(cur, "master", None)
            steps += 1
        return (x, y, int(widget.winfo_width()), int(widget.winfo_height()))

    def _draw_main_bar_drag_proxy(self, cv: tk.Canvas, width: int, height: int) -> bool:
        """Render an exact 1:1 visual mirror of the live capsule bar onto the 2-HWND opaque drag proxy."""
        t = self.theme
        panel_bg = t.get("panel_bg", "#0d1321")
        border_col = t.get("border", "#24314a")
        w = max(1, int(width))
        h = max(1, int(height))

        cv.configure(bg=panel_bg)
        cv.create_rectangle(0, 0, w - 1, h - 1, fill=panel_bg, outline=border_col, width=1)

        bar = getattr(self, "_bar", None)
        if bar is None:
            return False
        try:
            if int(bar.winfo_width()) <= 1:
                self.root.update_idletasks()
        except tk.TclError:
            return False

        drawn = 0
        dot_cv = getattr(self, "_dot_canvas", None)
        dot_oval = getattr(self, "_dot_oval", None)
        if dot_cv is not None and dot_oval is not None:
            try:
                if dot_cv.winfo_manager():
                    dx, dy, dw, dh = self._widget_rel_box_to_root(dot_cv)
                    if dw > 1 and dh > 1 and dx < w - 2:
                        dot_fill = str(dot_cv.itemcget(dot_oval, "fill") or t.get("green", "#22c55e"))
                        coords = dot_cv.coords(dot_oval)
                        if len(coords) >= 4:
                            x0, y0, x1, y1 = coords[0], coords[1], coords[2], coords[3]
                        else:
                            x0, y0, x1, y1 = 2.0, 2.0, min(10.0, float(dw - 2)), min(10.0, float(dh - 2))
                        cv.create_oval(dx + x0, dy + y0, dx + x1, dy + y1, fill=dot_fill, outline="")
                        drawn += 1
            except tk.TclError:
                pass

        try:
            children = list(bar.winfo_children())
        except tk.TclError:
            children = []
        for child in children:
            if not isinstance(child, tk.Label):
                continue
            try:
                if not child.winfo_manager():
                    continue
                rx, ry, cw, ch = self._widget_rel_box_to_root(child)
                if cw <= 1 or ch <= 1:
                    continue
                if rx >= w - 1 or (rx + cw) <= 1:
                    continue
                txt = str(child.cget("text") or "")
                if not txt:
                    continue
                fg = str(child.cget("fg") or t.get("text_primary", "#e2e8f0"))
                lbg = str(child.cget("bg") or panel_bg)
                font_spec = child.cget("font")
                if lbg and lbg.lower() != panel_bg.lower():
                    cv.create_rectangle(
                        max(1, rx),
                        max(1, ry),
                        min(w - 2, rx + cw - 1),
                        min(h - 2, ry + ch - 1),
                        fill=lbg,
                        outline="",
                    )
                cx = rx + (cw // 2)
                cy = ry + (ch // 2)
                try:
                    cv.create_text(cx, cy, text=txt, anchor="center", fill=fg, font=font_spec)
                except tk.TclError:
                    cv.create_text(cx, cy, text=txt, anchor="center", fill=fg, font=(UI_FONT, 9))
                drawn += 1
            except tk.TclError:
                continue

        if drawn == 0:
            cy = h / 2.0
            dot_col = t.get("green", "#22c55e")
            try:
                if dot_cv is not None and dot_oval is not None:
                    dot_col = str(dot_cv.itemcget(dot_oval, "fill") or dot_col)
            except tk.TclError:
                pass
            cv.create_oval(13, cy - 4, 21, cy + 4, fill=dot_col, outline="")
            st_txt = "反重力监控"
            st_fg = dot_col
            lbl_st = getattr(self, "_lbl_bar_status", None)
            if lbl_st is not None:
                try:
                    st_txt = str(lbl_st.cget("text") or st_txt)
                    st_fg = str(lbl_st.cget("fg") or st_fg)
                except tk.TclError:
                    pass
            cv.create_text(28, cy, text=st_txt, anchor="w", fill=st_fg, font=(UI_FONT, 9, "bold"))
        return True

    def _warm_up_main_drag_proxy(self) -> None:
        if self._closing or not self._visible:
            return
        drg = getattr(self, "_dragger", None)
        if drg is not None and hasattr(drg, "warm_up") and not getattr(drg, "_proxy_warmed", False):
            try:
                drg.warm_up()
            except Exception:
                pass

    def _on_root_focus_out(self, event: tk.Event) -> None:
        if getattr(event, "widget", None) is not self.root:
            return
        drg = getattr(self, "_dragger", None)
        if drg is None or getattr(drg, "proxy_swapping", False) or getattr(drg, "proxy_active", False):
            return
        drg.finish_or_cancel(commit=drg.moved)

    def _on_drag_start(self, event: tk.Event) -> None:
        self._hide_conv_tooltip()
        self._dragger.on_start(event)

    def _on_drag_move(self, event: tk.Event) -> None:
        self._dragger.on_move(event)

    def _on_drag_end(self, event: tk.Event) -> None:
        self._dragger.on_end(event)

    def _is_any_window_dragging(self) -> bool:
        if self._dragging:
            return True
        md = getattr(self, "_dragger", None)
        if md is not None and md.active:
            return True
        dw = getattr(self, "_detail_win", None)
        if dw is not None and not getattr(dw, "_closed", False):
            if getattr(dw, "_dragging", False):
                return True
            dd = getattr(dw, "_dragger", None)
            if dd is not None and dd.active:
                return True
        sw = getattr(self, "_slots_win", None)
        if sw is not None and not getattr(sw, "_closed", False):
            if getattr(sw, "_dragging", False):
                return True
            sd = getattr(sw, "_dragger", None)
            if sd is not None and sd.active:
                return True
        setw = getattr(self, "_settings_win", None)
        if setw is not None and not getattr(setw, "_closed", False):
            if getattr(setw, "_dragging", False):
                return True
            setd = getattr(setw, "_dragger", None)
            if setd is not None and setd.active:
                return True
        appw = getattr(self, "_appearance_win", None)
        if appw is not None and not getattr(appw, "_closed", False):
            if getattr(appw, "_dragging", False):
                return True
            appd = getattr(appw, "_dragger", None)
            if appd is not None and appd.active:
                return True
        return False

    def _on_dragger_started(self) -> None:
        self._hide_conv_tooltip()
        self._dragging = True
        self._drag_idle_event.clear()

    def _on_dragger_move_started(self) -> None:
        # Once pointer truly crosses drag threshold, withdraw detached expanded panel during drag
        # so Windows only moves the ultra-light 18-HWND capsule bar (re-attached immediately on release).
        if self._expanded and self._details_win is not None:
            try:
                self._details_win.withdraw()
            except tk.TclError:
                pass
            self._pending_clamp = True

    def _finish_drag_deferred_updates(self) -> None:
        self._dragging = False
        if not self._is_any_window_dragging():
            self._drag_idle_event.set()
        if self._closing:
            self._pending_clamp = False
            self._pending_drag_snapshot = None
            return
        if self._pending_clamp:
            self._pending_clamp = False
            self._clamp_window_to_screen(force=True)
        pending_snap = self._pending_drag_snapshot
        self._pending_drag_snapshot = None
        if pending_snap is not None:
            self.render_snapshot(pending_snap)

    def _on_dragger_ended(self, moved: bool) -> None:
        self._dragging = False
        if not self._is_any_window_dragging():
            self._drag_idle_event.set()
        if self._closing:
            self._pending_clamp = False
            self._pending_drag_snapshot = None
            return
        if moved:
            self._pending_clamp = False
            pending_snap = self._pending_drag_snapshot
            self._pending_drag_snapshot = None
            if pending_snap is not None:
                # Render updated snapshot silently while dwin is still withdrawn so we clamp & persist final geometry once
                self._suppress_render_clamp = True
                try:
                    self.render_snapshot(pending_snap)
                finally:
                    self._suppress_render_clamp = False
            prev_enforce_ts = self._last_topmost_enforce_ts
            self._clamp_window_to_screen(force=True)
            self._apply_dwm_rounding()
            if self._effective_topmost and self._last_topmost_enforce_ts == prev_enforce_ts:
                self._ensure_topmost_zorder(force=True)
            try:
                if not self.root.winfo_exists():
                    return
                self.root.update_idletasks()
                self._save_config_patch(
                    {
                        "window_x": self.root.winfo_x(),
                        "window_y": self.root.winfo_y(),
                    }
                )
            except tk.TclError:
                return
        else:
            self._finish_drag_deferred_updates()
            self.toggle_expand()

    def _on_dragger_cancelled(self) -> None:
        self._finish_drag_deferred_updates()
        self._apply_dwm_rounding()
        if self._effective_topmost and not self._closing:
            self._ensure_topmost_zorder(force=False)

    # ------------------------------------------------------------------ Polling & lifecycle
    def _worker_loop(self) -> None:
        first = True
        while not self._stop_event.is_set():
            while not self._drag_idle_event.is_set() and not self._stop_event.is_set():
                # Pause background polling for the entire drag duration so CPU/GIL stays 100% free for UI
                self._drag_idle_event.wait(timeout=0.5)
            if self._stop_event.is_set():
                break
            try:
                # Clear wakeup flag BEFORE reading view state & polling so concurrent UI switches are never dropped
                self._force_poll_event.clear()
                with self._view_lock:
                    va = self._view_account
                    hr = self._history_range
                    gen = self._view_gen
                snap = self.engine.poll(
                    force_account=first,
                    view_account=va,
                    history_range=hr,
                )
                first = False
                if not self.engine.read_only:
                    self._spawn_auto_clean_thread(snap)
                try:
                    while not self._snapshot_queue.empty():
                        self._snapshot_queue.get_nowait()
                except queue.Empty:
                    pass
                self._snapshot_queue.put_nowait((gen, snap))
            except Exception as exc:
                self._last_worker_error = f"{type(exc).__name__}: {exc}"
                now_err = time.monotonic()
                if (now_err - getattr(self, "_last_worker_err_log_ts", 0.0)) >= 30.0:
                    self._last_worker_err_log_ts = now_err
                    try:
                        import sys as _sys
                        _sys.stderr.write(f"[monitor-worker] poll error: {self._last_worker_error}\n")
                    except Exception:
                        pass
            interval = max(1.0, float(self.config.get("poll_interval_ms", 2500)) / 1000.0)
            self._force_poll_event.wait(timeout=interval)

    def _ui_drain_tick(self) -> None:
        if self._closing:
            return
        self._dragger.check_release_watchdog()
        if self._detail_win is not None and not self._detail_win._closed:
            self._detail_win.check_drag_watchdog()
        if self._slots_win is not None and not self._slots_win._closed:
            self._slots_win.check_drag_watchdog()
        if self._settings_win is not None and not getattr(self._settings_win, "_closed", False):
            self._settings_win.check_drag_watchdog()
        if self._appearance_win is not None and not getattr(self._appearance_win, "_closed", False):
            self._appearance_win.check_drag_watchdog()
        try:
            while True:
                gen, snap = self._snapshot_queue.get_nowait()
                with self._view_lock:
                    cur_gen = self._view_gen
                if gen != cur_gen:
                    continue
                self.render_snapshot(snap)
        except queue.Empty:
            pass
        now_m = time.monotonic()
        if (now_m - self._last_topmost_check_ts) >= 1.5:
            self._last_topmost_check_ts = now_m
            try:
                self._ensure_topmost_zorder(force=False)
            except Exception:
                pass
        aid = self.root.after(250, self._ui_drain_tick)
        self._after_ids.append(aid)
        if len(self._after_ids) > 16:
            self._after_ids = self._after_ids[-8:]

    def _start_tray_if_enabled(self) -> None:
        if not self._enable_tray or self.tray is not None:
            return
        from ui.tray_manager import TrayManager

        tray_callbacks: Dict[str, Any] = {
            "toggle_visible": self.toggle_visible,
            "toggle_expand": self.toggle_expand,
            "open_appearance": self.open_appearance_window,
            "open_settings": self.open_settings_window,
            "theme_midnight": lambda: self.set_theme("midnight_blue"),
            "theme_obsidian": lambda: self.set_theme("obsidian_dark"),
            "toggle_topmost": self.toggle_topmost,
            "toggle_startup": self.toggle_startup,
            "toggle_start_minimized": self.toggle_start_minimized,
            "toggle_mute": self.toggle_notifications,
            "toggle_auto_clean": self.toggle_auto_clean_slots,
            "toggle_update_check": self.toggle_update_check_enabled,
            "toggle_auto_update": self.toggle_auto_update_restart,
            "update_mode_download": lambda: self.set_update_mode("download"),
            "update_mode_auto_restart": lambda: self.set_update_mode("auto_restart"),
            "update_mode_notify": lambda: self.set_update_mode("notify"),
            "open_slots": self.open_slots_window,
            "clean_subagents": self.trigger_manual_subagent_cleanup,
            "check_or_apply_update": self.check_or_apply_update,
            "refresh_now": self.request_immediate_poll,
            "copy_summary": self.copy_summary_to_clipboard,
            "open_logs": self.open_logs_folder,
            "restart": self.restart_app,
            "quit": self.shutdown,
        }
        for tkey in THEME_ORDER:
            tray_callbacks[f"theme_{tkey}"] = (lambda k=tkey: self.set_theme(k))

        self.tray = TrayManager(
            base_icon_png=self.app_root / "assets" / "app-icon.png",
            dispatch_to_ui=self.dispatch_to_ui,
            callbacks=tray_callbacks,
            state_getters={
                "theme": lambda: self.config["theme"],
                "topmost": lambda: self.config["topmost"],
                "startup": lambda: self._startup_cached,
                "start_minimized": lambda: self.config["start_minimized"],
                "notifications": lambda: self.config["notifications_enabled"],
                "auto_clean": lambda: self.config.get("slot_auto_clean_enabled", False),
                "update_check": lambda: self.config.get("update_check_enabled", True),
                "update_mode": self._current_update_mode,
                "auto_update": lambda: self.config.get("auto_update_restart", False),
                "clean_label": self._format_clean_menu_label,
                "update_label": self._format_update_menu_label,
            },
        )
        self.tray.start()

    def start_polling(self) -> None:
        if self._worker_thread is not None and self._worker_thread.is_alive():
            return
        self._stop_event.clear()
        self._worker_thread = threading.Thread(target=self._worker_loop, name="MonitorPollThread", daemon=True)
        self._worker_thread.start()
        self._ui_drain_tick()
        if self._updater is not None:
            self._updater.start_background_loop(
                is_enabled_fn=lambda: bool(self.config.get("update_check_enabled", True)),
                interval_min_fn=lambda: int(self.config.get("update_check_interval_min", 30)),
                on_result=lambda res: self.dispatch_to_ui(lambda r=res: self._on_update_check_result(r)),
                initial_delay_sec=8.0,
            )

    def run(self) -> None:
        try:
            self._start_tray_if_enabled()
            self.start_polling()
            self.root.mainloop()
        finally:
            self.shutdown()

    def shutdown(self) -> None:
        if self._closing:
            return
        self._closing = True
        if hasattr(self.engine, "set_should_yield_fn"):
            try:
                self.engine.set_should_yield_fn(None)
            except Exception:
                pass
        if hasattr(self._dragger, "destroy_proxy"):
            try:
                self._dragger.destroy_proxy()
            except Exception:
                pass
        else:
            self._dragger.finish_or_cancel()
            self._dragger.cancel()
        self._dragging = False
        self._drag_idle_event.set()
        self._pending_drag_snapshot = None
        self._latest_snapshot = None
        self._conv_hover_texts.clear()
        self._pending_clamp = False
        self._destroy_tooltip_pool()
        if self._detail_win is not None:
            self._detail_win.close()
            self._detail_win = None
        if self._slots_win is not None:
            self._slots_win.close()
            self._slots_win = None
        if self._settings_win is not None:
            try:
                self._settings_win.close()
            except Exception:
                pass
            self._settings_win = None
        if self._appearance_win is not None:
            try:
                self._appearance_win.close()
            except Exception:
                pass
            self._appearance_win = None
        if self._wp_redraw_after_id is not None:
            try:
                self.root.after_cancel(self._wp_redraw_after_id)
            except tk.TclError:
                pass
            self._wp_redraw_after_id = None
        self._wallpaper_photo = None
        self._banner_photo = None
        if getattr(self, "_wallpaper_mgr", None) is not None:
            self._wallpaper_mgr.clear()
        if self._details_win is not None:
            try:
                self._details_win.destroy()
            except tk.TclError:
                pass
            self._details_win = None
            self._details_outer = None
        self._stop_event.set()
        self._force_poll_event.set()

        for aid in list(self._after_ids):
            try:
                self.root.after_cancel(aid)
            except tk.TclError:
                pass
        self._after_ids.clear()

        if self.tray is not None:
            self.tray.stop()
            self.tray = None

        if self._worker_thread is not None and self._worker_thread.is_alive():
            self._worker_thread.join(timeout=1.5)
            self._worker_thread = None

        if self._auto_clean_thread is not None and self._auto_clean_thread.is_alive():
            self._auto_clean_thread.join(timeout=3.0)
            self._auto_clean_thread = None

        if self._updater is not None:
            self._updater.stop()

        try:
            self.root.quit()
        except tk.TclError:
            pass
        try:
            self.root.destroy()
        except tk.TclError:
            pass
