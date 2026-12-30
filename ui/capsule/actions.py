"""Interactive actions, topmost watchdog, settings/slots/cleanup/account/updater controls."""

from __future__ import annotations

from ctypes import wintypes
import os
import threading
import time
import tkinter as tk
from tkinter import messagebox
from typing import TYPE_CHECKING, Any, Callable, Dict, List, Optional, Tuple

from core.log_monitor import HISTORY_RANGE_SPECS, format_text_summary, truncate_display_width
from core.slot_manager import SlotCleanupResult, format_bytes_human
from core.startup_manager import is_startup_enabled, set_startup_enabled
from core.version import is_newer_version
from ui.capsule._compat import facade_attr
from ui.capsule.formatters import UI_FONT
from ui.slots_window import ConversationSlotsWindow
from ui.themes import THEMES, contrast_ratio, get_next_theme_name, get_theme
from ui.win32_topmost import (
    _HWND_TOPMOST,
    _apply_win11_rounded_corners,
    _apply_win32_window_alpha,
    _check_win32_topmost_health,
    _enforce_win32_topmost_noactivate,
    _get_virtual_screen_bounds,
    _get_win32_user32,
    _is_own_foreground_popup_or_dialog,
    _is_win32_fullscreen_or_presentation,
    _is_win32_window_disabled,
    _is_win32_window_topmost,
    _resolve_tk_toplevel_hwnd,
    _sort_win32_hwnds_bottom_to_top,
)

if TYPE_CHECKING:
    from core.updater import UpdateApplyResult, UpdateCheckResult, UpdateManager


class CapsuleActionsMixin:
    """User-triggered actions, Z-order watchdog, subwindow bridges, and update orchestration."""

    def _show_context_menu(self, event: tk.Event) -> None:
        self._hide_conv_tooltip()
        self._dragger.finish_or_cancel(commit=self._dragger.moved)
        self._var_topmost.set(bool(self.config["topmost"]))
        self._var_startup.set(self._startup_cached)
        self._var_start_min.set(bool(self.config["start_minimized"]))
        self._var_notifications.set(bool(self.config["notifications_enabled"]))
        self._var_auto_clean.set(bool(self.config.get("slot_auto_clean_enabled", False)))
        self._var_update_check.set(bool(self.config.get("update_check_enabled", True)))
        self._var_update_mode.set(self._current_update_mode())
        self._var_auto_update.set(bool(self.config.get("auto_update_restart", False)))
        if hasattr(self, "_var_ctx_theme"):
            self._var_ctx_theme.set(str(self.config.get("theme", "midnight_blue")))
        if self._ctx_clean_menu_idx is not None:
            try:
                self._ctx_menu.entryconfigure(self._ctx_clean_menu_idx, label=self._format_clean_menu_label())
            except tk.TclError:
                pass
        if self._ctx_update_menu_idx is not None:
            try:
                self._ctx_menu.entryconfigure(self._ctx_update_menu_idx, label=self._format_update_menu_label())
            except tk.TclError:
                pass
        self._popup_guard_depth += 1
        try:
            self._ctx_menu.tk_popup(event.x_root, event.y_root)
        finally:
            self._popup_guard_depth = max(0, self._popup_guard_depth - 1)
            try:
                self._ctx_menu.grab_release()
            except tk.TclError:
                pass
            if self._effective_topmost and not self._closing:
                self._ensure_topmost_zorder(force=False)

    def _run_guarded_messagebox(self, fn: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        """Pause topmost watchdog while a native Tk messagebox (#32770) is open."""
        self._popup_guard_depth += 1
        try:
            return fn(*args, **kwargs)
        finally:
            self._popup_guard_depth = max(0, self._popup_guard_depth - 1)
            if self._effective_topmost and not self._closing:
                self._ensure_topmost_zorder(force=False)

    def _iter_open_aux_tk_windows(self) -> List[tk.Toplevel]:
        res: List[tk.Toplevel] = []
        for aux_attr in ("_detail_win", "_slots_win", "_settings_win", "_appearance_win"):
            aux = getattr(self, aux_attr, None)
            if aux is None or getattr(aux, "_closed", False):
                continue
            aux_tk = getattr(aux, "win", None)
            if aux_tk is None:
                continue
            try:
                if aux_tk.winfo_exists() and aux_tk.state() != "withdrawn":
                    res.append(aux_tk)
            except tk.TclError:
                continue
        return res

    def _lift_open_aux_windows(self) -> None:
        """Re-lift open aux modals above root/dwin while preserving their relative Win32 Z-order."""
        aux_wins = self._iter_open_aux_tk_windows()
        if not aux_wins:
            return
        hwnd_to_win: Dict[int, tk.Toplevel] = {}
        ordered_wins: List[tk.Toplevel] = []
        if os.name == "nt" and len(aux_wins) > 1:
            hwnds: List[int] = []
            no_hwnd_wins: List[tk.Toplevel] = []
            for w in aux_wins:
                h = facade_attr("_resolve_tk_toplevel_hwnd", _resolve_tk_toplevel_hwnd)(w)
                if h and h not in hwnd_to_win:
                    hwnd_to_win[h] = w
                    hwnds.append(h)
                else:
                    no_hwnd_wins.append(w)
            for h in facade_attr("_sort_win32_hwnds_bottom_to_top", _sort_win32_hwnds_bottom_to_top)(hwnds):
                ordered_wins.append(hwnd_to_win[h])
            ordered_wins.extend(no_hwnd_wins)
        else:
            ordered_wins = aux_wins
        for w in ordered_wins:
            try:
                w.lift()
            except tk.TclError:
                pass

    def _is_settings_topmost_preview_active(self) -> bool:
        sw = getattr(self, "_settings_win", None)
        return bool(sw is not None and not getattr(sw, "_closed", False) and getattr(sw, "_topmost_preview_dirty", False))

    def _apply_effective_topmost_state(self, topmost: bool, *, enforce_zorder: bool = True) -> None:
        """Apply topmost state consistently across root/dwin without burying open aux modals."""
        val = bool(topmost)
        self._effective_topmost = val
        if val:
            try:
                if self.root.winfo_exists():
                    self.root.attributes("-topmost", True)
            except tk.TclError:
                pass
            if self._details_win is not None:
                try:
                    if self._details_win.winfo_exists():
                        self._details_win.attributes("-topmost", True)
                except tk.TclError:
                    pass
            for aux_attr in ("_detail_win", "_slots_win"):
                aux = getattr(self, aux_attr, None)
                if aux is not None and not getattr(aux, "_closed", False) and hasattr(aux, "set_topmost"):
                    try:
                        aux.set_topmost(True)
                    except Exception:
                        pass
            tip_pool = getattr(self, "_tooltip_pool_win", None)
            if tip_pool is not None:
                try:
                    if tip_pool.winfo_exists():
                        tip_pool.attributes("-topmost", True)
                except tk.TclError:
                    pass
            if enforce_zorder:
                self._ensure_topmost_zorder(force=True)
            return

        # Turning topmost OFF: unset bottom-to-top (dwin -> root), then keep open aux modals lifted above root
        self._topmost_blocker_hwnd = 0
        self._topmost_blocker_fails = 0
        tip_pool = getattr(self, "_tooltip_pool_win", None)
        if tip_pool is not None:
            try:
                if tip_pool.winfo_exists():
                    tip_pool.attributes("-topmost", False)
            except tk.TclError:
                pass
        dwin_vis = False
        if self._details_win is not None:
            try:
                if self._details_win.winfo_exists():
                    self._details_win.attributes("-topmost", False)
                    dwin_vis = self._details_win.state() != "withdrawn"
            except tk.TclError:
                dwin_vis = False
        for aux_attr in ("_detail_win", "_slots_win"):
            aux = getattr(self, aux_attr, None)
            if aux is not None and not getattr(aux, "_closed", False) and hasattr(aux, "set_topmost"):
                try:
                    aux.set_topmost(False)
                except Exception:
                    pass
        try:
            if self.root.winfo_exists():
                self.root.attributes("-topmost", False)
                if self._visible and self.root.state() != "withdrawn":
                    if dwin_vis and self._details_win is not None:
                        try:
                            self._details_win.lift()
                        except tk.TclError:
                            pass
                    self.root.lift()
        except tk.TclError:
            pass
        if self._visible:
            self._lift_open_aux_windows()

    def _has_active_popup_or_dialog(self) -> bool:
        if self._popup_guard_depth > 0:
            return True
        for aux_attr in ("_settings_win", "_slots_win", "_appearance_win"):
            aux = getattr(self, aux_attr, None)
            if aux is not None and not getattr(aux, "_closed", False) and bool(getattr(aux, "_dialog_open", False)):
                return True
        if os.name == "nt":
            root_h = facade_attr("_resolve_tk_toplevel_hwnd", _resolve_tk_toplevel_hwnd)(self.root)
            if root_h and facade_attr("_is_win32_window_disabled", _is_win32_window_disabled)(root_h):
                return True
            for aux_tk in self._iter_open_aux_tk_windows():
                ah = facade_attr("_resolve_tk_toplevel_hwnd", _resolve_tk_toplevel_hwnd)(aux_tk)
                if ah and facade_attr("_is_win32_window_disabled", _is_win32_window_disabled)(ah):
                    return True
        return facade_attr("_is_own_foreground_popup_or_dialog", _is_own_foreground_popup_or_dialog)(os.getpid())

    def _ensure_topmost_zorder(self, *, force: bool = False) -> bool:
        """Keep the floating capsule & expanded panel reliably above maximized apps without stealing focus.

        Performs a read-only Win32 check first; yields cleanly to system/IME/fullscreen/third-party topmost
        windows, circuit-breaks unoverridable blockers, and preserves relative modal/tooltip Z-order with
        zero mid-frame flicker.
        """
        if os.name != "nt" or self._closing or not self._visible or not self._effective_topmost:
            return False
        if self._is_any_window_dragging() or self._has_active_popup_or_dialog():
            return False
        if (not force) and facade_attr("_is_win32_fullscreen_or_presentation", _is_win32_fullscreen_or_presentation)():
            return False
        now_m = time.monotonic()
        if (not force) and self._last_topmost_enforce_ts > 0.0 and (now_m - self._last_topmost_enforce_ts) < 0.8:
            return False
        try:
            if not self.root.winfo_exists() or self.root.state() == "withdrawn":
                return False
        except tk.TclError:
            return False

        root_hwnd = facade_attr("_resolve_tk_toplevel_hwnd", _resolve_tk_toplevel_hwnd)(self.root)
        if not root_hwnd:
            return False

        own_pid = os.getpid()
        dwin_hwnd = 0
        if self._expanded and self._expanded_built and self._details_win is not None:
            try:
                if self._details_win.winfo_exists() and self._details_win.state() != "withdrawn":
                    dwin_hwnd = facade_attr("_resolve_tk_toplevel_hwnd", _resolve_tk_toplevel_hwnd)(self._details_win)
            except tk.TclError:
                dwin_hwnd = 0

        aux_hwnds_raw: List[int] = []
        for aux_attr in ("_detail_win", "_slots_win", "_settings_win", "_appearance_win"):
            aux = getattr(self, aux_attr, None)
            if aux is None or getattr(aux, "_closed", False):
                continue
            aux_tk = getattr(aux, "win", None)
            if aux_tk is None:
                continue
            # Never query Tk's single-arg `attributes("-topmost")` here: Windows Tk 8.6 re-raises
            # the window via SetWindowPos on read and flips multi-modal stacking order!
            want_top = True
            if aux_attr == "_settings_win":
                tm_var = getattr(aux, "_var_topmost", None)
                if tm_var is not None:
                    try:
                        want_top = bool(tm_var.get())
                    except tk.TclError:
                        want_top = self._effective_topmost
                else:
                    want_top = self._effective_topmost
            elif aux_attr == "_appearance_win":
                want_top = bool(getattr(aux, "_own_topmost", self._effective_topmost))
            if not want_top:
                continue
            try:
                if aux_tk.winfo_exists() and aux_tk.state() != "withdrawn":
                    ah = facade_attr("_resolve_tk_toplevel_hwnd", _resolve_tk_toplevel_hwnd)(aux_tk)
                    if ah and ah not in aux_hwnds_raw:
                        aux_hwnds_raw.append(ah)
            except tk.TclError:
                continue
        aux_hwnds = facade_attr("_sort_win32_hwnds_bottom_to_top", _sort_win32_hwnds_bottom_to_top)(aux_hwnds_raw)

        tip_hwnd = 0
        tip_win = getattr(self, "_tooltip_win", None)
        if tip_win is not None:
            try:
                if tip_win.winfo_exists() and tip_win.state() != "withdrawn":
                    tip_hwnd = facade_attr("_resolve_tk_toplevel_hwnd", _resolve_tk_toplevel_hwnd)(tip_win)
            except tk.TclError:
                tip_hwnd = 0

        # Always run read-only health check (even on force=True) so fallback pulse & circuit breaker stay exact
        needs_root, reason_root, blocker_root = facade_attr("_check_win32_topmost_health", _check_win32_topmost_health)(root_hwnd, own_pid=own_pid)
        needs_det, reason_det, blocker_det = (False, "ok", 0)
        if dwin_hwnd:
            needs_det, reason_det, blocker_det = facade_attr("_check_win32_topmost_health", _check_win32_topmost_health)(dwin_hwnd, own_pid=own_pid)

        aux_unhealthy: List[Tuple[int, str, int]] = []
        blocker_aux = 0
        for ah in aux_hwnds:
            a_needs, a_reason, a_blocker = facade_attr("_check_win32_topmost_health", _check_win32_topmost_health)(ah, own_pid=own_pid)
            if a_needs:
                aux_unhealthy.append((ah, a_reason, a_blocker))
                if not blocker_aux and a_blocker:
                    blocker_aux = a_blocker

        needs_tip = False
        blocker_tip = 0
        if tip_hwnd:
            needs_tip, _, blocker_tip = facade_attr("_check_win32_topmost_health", _check_win32_topmost_health)(tip_hwnd, own_pid=own_pid)

        if not force and not needs_root and not needs_det and not aux_unhealthy and not needs_tip:
            self._topmost_blocker_hwnd = 0
            self._topmost_blocker_fails = 0
            return False

        blocker_hwnd = blocker_root or blocker_det or blocker_aux or blocker_tip
        has_exstyle_loss = (
            reason_root == "exstyle_lost"
            or reason_det == "exstyle_lost"
            or any(r == "exstyle_lost" for _, r, _ in aux_unhealthy)
        )
        if (not force) and blocker_hwnd and not has_exstyle_loss:
            if blocker_hwnd == self._topmost_blocker_hwnd and self._topmost_blocker_fails >= 2:
                u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
                if u32 is not None:
                    bh = wintypes.HWND(blocker_hwnd)
                    try:
                        if u32.IsWindow(bh) and u32.IsWindowVisible(bh) and not u32.IsIconic(bh):
                            return False
                    except Exception:
                        pass
                self._topmost_blocker_hwnd = 0
                self._topmost_blocker_fails = 0
            elif blocker_hwnd != self._topmost_blocker_hwnd:
                self._topmost_blocker_hwnd = 0
                self._topmost_blocker_fails = 0

        def _recover_hwnd(h: int, insert_after: int, allow_pulse_fallback: bool) -> bool:
            enforce_fn = facade_attr("_enforce_win32_topmost_noactivate", _enforce_win32_topmost_noactivate)
            is_tm_fn = facade_attr("_is_win32_window_topmost", _is_win32_window_topmost)
            res = enforce_fn(h, insert_after=insert_after, pulse_reset=False)
            if insert_after != _HWND_TOPMOST and not is_tm_fn(h):
                # Win32 SetWindowPos(h, specific_topmost_hwnd) is a no-op when GW_HWNDPREV(h) == insert_after
                # while h sits in the non-topmost band; promote to HWND_TOPMOST first then re-anchor below target.
                enforce_fn(h, insert_after=_HWND_TOPMOST, pulse_reset=False)
                res = enforce_fn(h, insert_after=insert_after, pulse_reset=False)
            if allow_pulse_fallback:
                still_bad, still_reason, _ = facade_attr("_check_win32_topmost_health", _check_win32_topmost_health)(h, own_pid=own_pid)
                if still_bad and still_reason == "behind_non_topmost":
                    res = enforce_fn(h, insert_after=insert_after, pulse_reset=True)
            return res

        # 1) Recover open topmost modals ONLY when at least one modal is unhealthy (preserving bottom -> top Z-order)
        if aux_unhealthy:
            aux_reason_map = {ah: r for ah, r, _ in aux_unhealthy}
            for ah in aux_hwnds:
                _recover_hwnd(ah, _HWND_TOPMOST, aux_reason_map.get(ah) == "behind_non_topmost")
            if tip_hwnd:
                facade_attr("_enforce_win32_topmost_noactivate", _enforce_win32_topmost_noactivate)(tip_hwnd, insert_after=_HWND_TOPMOST, pulse_reset=False)
        elif needs_tip and tip_hwnd:
            facade_attr("_enforce_win32_topmost_noactivate", _enforce_win32_topmost_noactivate)(tip_hwnd, insert_after=_HWND_TOPMOST, pulse_reset=False)

        # 2) Anchor root directly below the lowest visible topmost modal (or tooltip) so modals are NEVER covered
        root_insert_after = _HWND_TOPMOST
        if aux_hwnds and facade_attr("_is_win32_window_topmost", _is_win32_window_topmost)(aux_hwnds[0]):
            root_insert_after = aux_hwnds[0]
        elif tip_hwnd and facade_attr("_is_win32_window_topmost", _is_win32_window_topmost)(tip_hwnd):
            root_insert_after = tip_hwnd

        ok = True
        if force or needs_root or (needs_det and not facade_attr("_is_win32_window_topmost", _is_win32_window_topmost)(root_hwnd)):
            ok = _recover_hwnd(root_hwnd, root_insert_after, reason_root == "behind_non_topmost")
        if dwin_hwnd and (force or needs_det or needs_root):
            dwin_after = root_hwnd if facade_attr("_is_win32_window_topmost", _is_win32_window_topmost)(root_hwnd) else _HWND_TOPMOST
            d_ok = _recover_hwnd(dwin_hwnd, dwin_after, reason_det == "behind_non_topmost")
            if not (force or needs_root):
                ok = d_ok

        # 3) Update blocker circuit breaker when a behind_non_topmost attempt failed to move past the same blocker
        if blocker_hwnd:
            check_h = root_hwnd if blocker_root else (dwin_hwnd if blocker_det else (aux_unhealthy[0][0] if aux_unhealthy else root_hwnd))
            post_bad, post_reason, post_blocker = facade_attr("_check_win32_topmost_health", _check_win32_topmost_health)(check_h, own_pid=own_pid)
            if post_bad and post_reason == "behind_non_topmost" and post_blocker == blocker_hwnd:
                if self._topmost_blocker_hwnd == blocker_hwnd:
                    self._topmost_blocker_fails += 1
                else:
                    self._topmost_blocker_hwnd = blocker_hwnd
                    self._topmost_blocker_fails = 1
            else:
                self._topmost_blocker_hwnd = 0
                self._topmost_blocker_fails = 0
        else:
            self._topmost_blocker_hwnd = 0
            self._topmost_blocker_fails = 0

        self._last_topmost_enforce_ts = now_m
        return ok

    # ------------------------------------------------------------------ Actions
    def dispatch_to_ui(self, fn: Callable[[], None]) -> None:
        if self._closing:
            return
        try:
            self.root.after(0, fn)
        except (tk.TclError, RuntimeError):
            pass

    def show_window(self) -> None:
        if self._closing:
            return
        self._visible = True
        self.root.deiconify()
        if not self._is_settings_topmost_preview_active():
            self._effective_topmost = bool(self.config["topmost"])
        self._apply_effective_topmost_state(self._effective_topmost, enforce_zorder=False)
        prev_enforce_ts = self._last_topmost_enforce_ts
        self._clamp_window_to_screen()
        self._apply_dwm_rounding()
        if self._effective_topmost:
            if self._last_topmost_enforce_ts == prev_enforce_ts:
                self._ensure_topmost_zorder(force=True)
        else:
            self._lift_open_aux_windows()

    def _save_config_patch(self, patch: Dict[str, Any]) -> Dict[str, Any]:
        """Persist only changed keys via ConfigStore.save_patch (with disk-merge fallback)."""
        clean_patch = dict(patch or {})
        save_patch = getattr(self.config_store, "save_patch", None)
        if callable(save_patch):
            self.config = save_patch(clean_patch)
            return self.config
        latest = self.config_store.load()
        latest.update(clean_patch)
        self.config = self.config_store.save(latest)
        return self.config

    def _preview_window_alpha(self, alpha: float) -> None:
        if self._closing:
            return
        clamped = max(0.72, min(1.0, float(alpha)))
        apply_alpha = facade_attr("_apply_win32_window_alpha", _apply_win32_window_alpha)
        apply_alpha(self.root, clamped)
        if self._details_win is not None:
            apply_alpha(self._details_win, min(1.0, clamped + 0.03))

    def _restore_window_alpha_from_config(self) -> None:
        self._preview_window_alpha(float(self.config.get("window_alpha", 0.95)))

    def _close_detail_window(self) -> None:
        if self._detail_win is not None:
            dw = self._detail_win
            self._detail_win = None
            dw.close()

    def _close_slots_window(self) -> None:
        if self._slots_win is not None:
            sw = self._slots_win
            self._slots_win = None
            sw.close()

    def _close_settings_window(self) -> None:
        if self._settings_win is not None:
            sw = self._settings_win
            self._settings_win = None
            try:
                sw.close()
            except Exception:
                pass
            self._restore_window_alpha_from_config()
            self._apply_effective_topmost_state(bool(self.config.get("topmost", True)), enforce_zorder=self._visible)

    def _close_appearance_window(self) -> None:
        if self._appearance_win is not None:
            aw = self._appearance_win
            self._appearance_win = None
            try:
                aw.close()
            except Exception:
                pass
        if self._appearance_preview_override is not None:
            self._appearance_preview_override = None
            self._apply_runtime_appearance(rerender=True)

    def hide_window(self) -> None:
        if self._closing:
            return
        self._visible = False
        if getattr(self._dragger, "proxy_active", False) and hasattr(self._dragger, "cancel"):
            try:
                self._dragger.cancel(restore_real=False)
            except TypeError:
                self._dragger.cancel()
        else:
            try:
                self._dragger.finish_or_cancel(commit=self._dragger.moved, force=True)
            except TypeError:
                self._dragger.finish_or_cancel(commit=self._dragger.moved)
        self._hide_conv_tooltip()
        self._close_detail_window()
        self._close_slots_window()
        self._close_settings_window()
        self._close_appearance_window()
        if self._details_win is not None:
            try:
                self._details_win.withdraw()
            except tk.TclError:
                pass
        self.root.withdraw()

    def toggle_visible(self) -> None:
        if self._visible:
            self.hide_window()
        else:
            self.show_window()

    def set_expanded(self, expanded: bool) -> None:
        if self._closing:
            return
        try:
            if not self.root.winfo_exists():
                return
        except tk.TclError:
            return
        self._expanded = bool(expanded)
        self._last_conv_bars_sig = None
        self._hide_conv_tooltip()
        try:
            if self._expanded:
                self._ensure_expanded_panel()
                self._btn_expand.configure(text="▴")
                self._suppress_render_clamp = True
                try:
                    if self._latest_snapshot is not None:
                        self.render_snapshot(self._latest_snapshot)
                finally:
                    self._suppress_render_clamp = False
                self._clamp_window_to_screen(force=True)
                self._apply_dwm_rounding()
                self.root.update_idletasks()
                self._last_wp_render_sig = None
                self._redraw_expanded_wallpaper()
                return
            else:
                self._hide_conv_tooltip()
                self._close_detail_window()
                self._close_slots_window()
                if self._details_win is not None:
                    try:
                        self._details_win.withdraw()
                    except tk.TclError:
                        pass
                self._btn_expand.configure(text="▾")
            self._clamp_window_to_screen()
            self._apply_dwm_rounding()
            self.root.update_idletasks()
            if self._effective_topmost:
                self._ensure_topmost_zorder(force=True)
            if self._latest_snapshot is not None:
                self.render_snapshot(self._latest_snapshot)
        except tk.TclError:
            return

    def toggle_expand(self) -> None:
        if not self._visible:
            self.show_window()
        self.set_expanded(not self._expanded)

    def _broadcast_theme_to_aux_windows(self) -> None:
        for aux_attr in ("_detail_win", "_slots_win", "_settings_win", "_appearance_win"):
            aux = getattr(self, aux_attr, None)
            if aux is None or getattr(aux, "_closed", False):
                continue
            fn = getattr(aux, "apply_theme", None)
            if callable(fn):
                fn(self.theme)

    def _apply_runtime_appearance(self, *, rerender: bool = True, reclamp: bool = True) -> None:
        if self._closing:
            return
        eff_cfg = self._active_appearance_config()
        self.theme = self._resolve_runtime_theme(cfg_override=eff_cfg)
        self._preview_window_alpha(float(eff_cfg.get("window_alpha", 0.95)))
        self._apply_collapsed_bar_visibility()
        self._last_conv_bars_sig = None
        self._apply_theme_colors()
        self._broadcast_theme_to_aux_windows()
        if rerender and self._latest_snapshot is not None:
            self.render_snapshot(self._latest_snapshot)
        if reclamp and self._visible:
            self._clamp_window_to_screen(force=False)
            if self._expanded and self._expanded_built:
                self._redraw_expanded_wallpaper()
        if self.tray is not None:
            self.tray.refresh_menu()

    def _apply_theme_change(self, theme_name: str, *, persist: bool = True, rerender: bool = True) -> None:
        if theme_name not in THEMES:
            return
        if persist:
            self._preview_theme_name = None
            self._save_config_patch({"theme": theme_name})
        else:
            self._preview_theme_name = theme_name
        self.theme = self._resolve_runtime_theme(override_theme=theme_name)
        self._last_conv_bars_sig = None
        self._apply_theme_colors()
        self._broadcast_theme_to_aux_windows()
        if rerender and self._latest_snapshot is not None:
            self.render_snapshot(self._latest_snapshot)
        if self.tray is not None:
            self.tray.refresh_menu()

    def set_theme(self, theme_name: str) -> None:
        self._apply_theme_change(theme_name, persist=True, rerender=True)

    def cycle_theme(self) -> None:
        next_theme = get_next_theme_name(str(self.config.get("theme", "midnight_blue")))
        self.set_theme(next_theme)

    def _preview_appearance_patch(self, patch: Dict[str, Any]) -> None:
        if self._closing:
            return
        self._appearance_preview_override = dict(patch or {})
        self._apply_runtime_appearance(rerender=True, reclamp=True)

    def apply_appearance_patch(self, patch: Dict[str, Any]) -> Dict[str, Any]:
        """Persist appearance/wallpaper customization patch and hot-apply across all windows."""
        self._appearance_preview_override = None
        self.config = self._save_config_patch(dict(patch or {}))
        self._apply_runtime_appearance(rerender=True, reclamp=True)
        if self._settings_win is not None and not getattr(self._settings_win, "_closed", False):
            sync_app = getattr(self._settings_win, "sync_appearance_from_config", None)
            if callable(sync_app):
                sync_app(dict(self.config))
        return dict(self.config)

    def open_appearance_window(self) -> None:
        if self._closing:
            return
        self._hide_conv_tooltip()
        if self._appearance_win is None or getattr(self._appearance_win, "_closed", False):
            from ui.appearance_window import AppearanceStudioWindow

            def _on_closed() -> None:
                self._appearance_win = None
                self._flush_aux_drag_deferred_updates()
                if self._appearance_preview_override is not None:
                    self._appearance_preview_override = None
                    self._apply_runtime_appearance(rerender=True, reclamp=True)

            self._appearance_win = AppearanceStudioWindow(
                parent=self.root,
                theme=self.theme,
                get_config=lambda: dict(self.config),
                on_save_patch=self.apply_appearance_patch,
                on_preview_appearance=self._preview_appearance_patch,
                on_drag_state_changed=self._on_aux_window_drag_state,
                on_closed=_on_closed,
                apply_rounding_fn=facade_attr("_apply_win11_rounded_corners", _apply_win11_rounded_corners),
                screen_bounds_fn=facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds),
            )
            self._appearance_win.show(place_near_parent=True)
        else:
            self._appearance_win.show(place_near_parent=False)

    def toggle_topmost(self) -> None:
        new_val = not bool(self.config["topmost"])
        self._save_config_patch({"topmost": new_val})
        eff = bool(self.config["topmost"])
        self._var_topmost.set(eff)
        if self._settings_win is not None and not getattr(self._settings_win, "_closed", False):
            sync_tm = getattr(self._settings_win, "sync_topmost", None)
            if callable(sync_tm):
                sync_tm(eff)
        if self._appearance_win is not None and not getattr(self._appearance_win, "_closed", False):
            sync_app_tm = getattr(self._appearance_win, "sync_topmost", None)
            if callable(sync_app_tm):
                sync_app_tm(eff)
        self._apply_effective_topmost_state(eff, enforce_zorder=True)
        self._sync_action_button_labels()
        if self.tray is not None:
            self.tray.refresh_menu()

    def toggle_notifications(self) -> None:
        new_val = not bool(self.config["notifications_enabled"])
        self._save_config_patch({"notifications_enabled": new_val})
        self._var_notifications.set(bool(self.config["notifications_enabled"]))
        self._sync_action_button_labels()
        if self.tray is not None:
            self.tray.refresh_menu()

    def toggle_start_minimized(self) -> None:
        new_val = not bool(self.config["start_minimized"])
        self._save_config_patch({"start_minimized": new_val})
        self._var_start_min.set(bool(self.config["start_minimized"]))
        if self.tray is not None:
            self.tray.refresh_menu()

    def _sync_slots_auto_button(self) -> None:
        enabled = bool(self.config.get("slot_auto_clean_enabled", False))
        self._var_auto_clean.set(enabled)
        if not self._expanded_built:
            return
        t = self.theme
        if enabled:
            self._btn_slots_auto.configure(text="自动:开", bg=t["green_bg"], fg=t["green"])
        else:
            self._btn_slots_auto.configure(text="自动:关", bg=t["card_alt_bg"], fg=t["text_muted"])

    def _set_slots_clean_btn(self, text: str, fg: str) -> None:
        if self._expanded_built:
            self._btn_slots_clean.configure(text=text, fg=fg)

    def toggle_auto_clean_slots(self) -> None:
        new_val = not bool(self.config.get("slot_auto_clean_enabled", False))
        self._save_config_patch({"slot_auto_clean_enabled": new_val})
        self.engine.update_config(self.config)
        self._sync_slots_auto_button()
        if self._slots_win is not None and not self._slots_win._closed:
            self._slots_win.sync_auto_button()
        if self.tray is not None:
            self.tray.refresh_menu()

    def _preview_window_theme(self, theme_name: str) -> None:
        if self._closing or theme_name not in THEMES:
            return
        self._apply_theme_change(theme_name, persist=False, rerender=True)

    def _preview_window_topmost(self, topmost: bool) -> None:
        if self._closing:
            return
        self._apply_effective_topmost_state(bool(topmost), enforce_zorder=True)

    def _flush_aux_drag_deferred_updates(self) -> None:
        if self._closing or self._is_any_window_dragging():
            return
        self._drag_idle_event.set()
        if self._pending_clamp:
            self._pending_clamp = False
            self._clamp_window_to_screen(force=True)
        pending_snap = self._pending_drag_snapshot
        self._pending_drag_snapshot = None
        if pending_snap is not None:
            self.render_snapshot(pending_snap)
        if self._effective_topmost and not self._closing:
            self._ensure_topmost_zorder(force=False)

    def _on_aux_window_drag_state(self, active: bool) -> None:
        if self._closing:
            return
        if active:
            self._hide_conv_tooltip()
            self._drag_idle_event.clear()
        else:
            self._flush_aux_drag_deferred_updates()

    def open_settings_window(self) -> None:
        if self._closing:
            return
        self._hide_conv_tooltip()
        if self._settings_win is None or getattr(self._settings_win, "_closed", False):
            from ui.settings_window import MonitorSettingsWindow

            def _on_closed() -> None:
                self._settings_win = None
                self._preview_theme_name = None
                self._flush_aux_drag_deferred_updates()
                self._preview_window_topmost(bool(self.config.get("topmost", True)))
                if self._appearance_preview_override is not None:
                    # Preserve active Appearance Studio live preview instead of clobbering it with saved config!
                    self._apply_runtime_appearance(rerender=True, reclamp=False)
                    return
                self._restore_window_alpha_from_config()
                expected_theme = self._resolve_runtime_theme()
                if self.theme != expected_theme:
                    self._apply_theme_change(str(self.config.get("theme", "midnight_blue")), persist=False, rerender=True)
                    self._preview_theme_name = None

            self._settings_win = MonitorSettingsWindow(
                parent=self.root,
                theme=self.theme,
                get_config=lambda: dict(self.config),
                on_save_patch=self.apply_settings_patch,
                on_preview_alpha=self._preview_window_alpha,
                on_preview_theme=self._preview_window_theme,
                on_preview_topmost=self._preview_window_topmost,
                on_drag_state_changed=self._on_aux_window_drag_state,
                on_closed=_on_closed,
                on_open_appearance=self.open_appearance_window,
                apply_rounding_fn=facade_attr("_apply_win11_rounded_corners", _apply_win11_rounded_corners),
                screen_bounds_fn=facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds),
            )
            self._settings_win.show(place_near_parent=True)
        else:
            self._settings_win.show(place_near_parent=False)

    def apply_settings_patch(self, patch: Dict[str, Any]) -> Dict[str, Any]:
        """Hot-reload configuration patch from settings modal without losing external JSON edits."""
        eff_patch = dict(patch or {})
        if "freshness_window_sec" in eff_patch and "idle_rewarm_sec" not in eff_patch:
            eff_patch["idle_rewarm_sec"] = eff_patch["freshness_window_sec"]
        if "update_mode" in eff_patch and eff_patch["update_mode"] in ("download", "auto_restart", "notify"):
            upd_enabled = bool(eff_patch.get("update_check_enabled", self.config.get("update_check_enabled", True)))
            eff_patch["auto_update_restart"] = (eff_patch["update_mode"] == "auto_restart") and upd_enabled
        if "update_check_enabled" in eff_patch and not bool(eff_patch["update_check_enabled"]):
            eff_patch["auto_update_restart"] = False

        prev_theme = str(self.config.get("theme", "midnight_blue"))
        self.config = self._save_config_patch(eff_patch)
        self.engine.update_config(self.config)

        # Sync alpha (root & detached details window with +0.03 offset) & topmost
        self._restore_window_alpha_from_config()
        topmost = bool(self.config.get("topmost", True))
        self._apply_effective_topmost_state(topmost, enforce_zorder=True)
        if self._appearance_win is not None and not getattr(self._appearance_win, "_closed", False):
            sync_app_tm = getattr(self._appearance_win, "sync_topmost", None)
            if callable(sync_app_tm):
                sync_app_tm(topmost)

        # Sync all Tk menu variables & view controls
        self._var_topmost.set(topmost)
        self._var_notifications.set(bool(self.config.get("notifications_enabled", True)))
        self._var_start_min.set(bool(self.config.get("start_minimized", False)))
        self._var_auto_clean.set(bool(self.config.get("slot_auto_clean_enabled", False)))
        self._var_update_check.set(bool(self.config.get("update_check_enabled", True)))
        self._var_update_mode.set(self._current_update_mode())
        self._var_auto_update.set(bool(self.config.get("auto_update_restart", False)))
        if hasattr(self, "_var_ctx_theme"):
            self._var_ctx_theme.set(str(self.config.get("theme", "midnight_blue")))
        if str(self.config.get("conv_filter", "")) in ("main", "subagent", "all"):
            self._conv_filter = str(self.config["conv_filter"])
        self._conv_list_rows = max(3, min(12, int(self.config.get("conv_list_rows", self._conv_list_rows))))

        new_theme = str(self.config.get("theme", prev_theme))
        if new_theme != prev_theme and new_theme in THEMES:
            self._apply_theme_change(new_theme, persist=False, rerender=False)

        self._sync_action_button_labels()
        self._sync_slots_auto_button()
        self._sync_update_auto_button()
        self._refresh_filter_buttons()

        if self._detail_win is not None and not getattr(self._detail_win, "_closed", False):
            upd_tps = getattr(self._detail_win, "update_slow_tps_threshold", None)
            if callable(upd_tps):
                upd_tps(float(self.config.get("slow_tps_threshold", 40.0)))
        if self._slots_win is not None and not getattr(self._slots_win, "_closed", False):
            self._slots_win.sync_auto_button()
            self._slots_win.refresh()
        if self.tray is not None:
            self.tray.refresh_menu()
        if self._latest_snapshot is not None and not self._closing:
            self.render_snapshot(self._latest_snapshot)
        self.request_immediate_poll()
        return dict(self.config)

    def open_slots_window(self) -> None:
        if self._closing:
            return
        self._hide_conv_tooltip()
        if self._slots_win is None or self._slots_win._closed:
            def _on_closed() -> None:
                self._slots_win = None
                self._flush_aux_drag_deferred_updates()

            sw_kwargs: Dict[str, Any] = {
                "parent": self.root,
                "theme": self.theme,
                "load_inventory": lambda: self.engine.read_slot_inventory(include_items=True, force=True),
                "on_clean_now": self._run_manual_clean_async,
                "is_auto_clean_enabled": lambda: bool(self.config.get("slot_auto_clean_enabled", False)),
                "on_toggle_auto_clean": self.toggle_auto_clean_slots,
                "get_protect_age_min": lambda: max(30, int(self.config.get("slot_protect_age_min", 120))),
                "get_clean_mode": lambda: str(self.config.get("slot_clean_mode", "recycle")),
                "on_closed": _on_closed,
                "on_drag_state_changed": self._on_aux_window_drag_state,
                "apply_rounding_fn": facade_attr("_apply_win11_rounded_corners", _apply_win11_rounded_corners),
                "screen_bounds_fn": facade_attr("_get_virtual_screen_bounds", _get_virtual_screen_bounds),
                "async_refresh": True,
                "topmost": bool(self._effective_topmost),
            }
            try:
                self._slots_win = facade_attr("ConversationSlotsWindow", ConversationSlotsWindow)(**sw_kwargs)
            except TypeError:
                sw_kwargs.pop("topmost", None)
                sw_kwargs.pop("on_drag_state_changed", None)
                self._slots_win = facade_attr("ConversationSlotsWindow", ConversationSlotsWindow)(**sw_kwargs)
            self._slots_win.show(place_near_parent=True)
        else:
            self._slots_win.show(place_near_parent=False)

    def _run_manual_clean_async(self, on_done: Optional[Callable[[SlotCleanupResult], None]] = None) -> None:
        import time as _time
        if self._slots_cleaning_busy:
            if on_done is not None:
                busy_res = SlotCleanupResult(
                    started_at=_time.time(),
                    finished_at=_time.time(),
                    trigger="manual",
                    mode=str(self.config.get("slot_clean_mode", "recycle")),
                    protect_age_min=max(30, int(self.config.get("slot_protect_age_min", 120))),
                    dry_run=False,
                    error="cleanup_already_running",
                )
                self.dispatch_to_ui(lambda: on_done(busy_res))
            return
        self._slots_cleaning_busy = True

        def _worker() -> None:
            res: SlotCleanupResult
            try:
                res = self.engine.clean_old_subagents(
                    trigger="manual",
                    dry_run=False,
                    stop_event=self._stop_event,
                )
            except Exception as exc:
                now_t = _time.time()
                res = SlotCleanupResult(
                    started_at=now_t,
                    finished_at=now_t,
                    trigger="manual",
                    mode=str(self.config.get("slot_clean_mode", "recycle")),
                    protect_age_min=max(30, int(self.config.get("slot_protect_age_min", 120))),
                    dry_run=False,
                    error=str(exc),
                )

            def _finish() -> None:
                self._slots_cleaning_busy = False
                if self._closing:
                    return
                self.request_immediate_poll()
                if on_done is not None:
                    try:
                        on_done(res)
                    except Exception:
                        pass

            self.dispatch_to_ui(_finish)

        threading.Thread(target=_worker, name="SlotCleanupThread", daemon=True).start()

    def trigger_manual_subagent_cleanup(self) -> None:
        if self._closing or self._slots_cleaning_busy:
            return
        if self.engine.read_only:
            self._run_guarded_messagebox(
                facade_attr("messagebox", messagebox).showwarning,
                "只读模式禁止清理",
                "当前监控以 --readonly 严格只读模式运行，已禁止执行任何本地文件清理操作。",
                parent=self.root,
            )
            return
        self._set_slots_clean_btn("盘点中…", self.theme["orange"])

        def _scan_bg() -> None:
            try:
                inv = self.engine.read_slot_inventory(include_items=True, force=True)
            except Exception as exc:
                self.dispatch_to_ui(
                    lambda: (
                        self._set_slots_clean_btn("清理", self.theme["btn_text"]),
                        self._run_guarded_messagebox(facade_attr("messagebox", messagebox).showwarning, "盘点失败", str(exc), parent=self.root),
                    )
                    if not self._closing
                    else None
                )
                return

            def _prompt_and_clean() -> None:
                if self._closing:
                    return
                self._set_slots_clean_btn("清理", self.theme["btn_text"])
                protect_min = max(30, int(self.config.get("slot_protect_age_min", 120)))
                if not inv.summary_db_ok:
                    self._run_guarded_messagebox(
                        facade_attr("messagebox", messagebox).showwarning,
                        "无法执行安全清理",
                        f"未能读取本地 conversation_summaries.db（{inv.summary_db_error or '文件不可读'}），为保护主对话已中止清理。",
                        parent=self.root,
                    )
                    return
                if inv.cleanable_sub_count <= 0:
                    self.open_slots_window()
                    if self._slots_win is not None and not self._slots_win._closed:
                        self._slots_win.set_status_message(
                            f"当前没有超过 {protect_min} 分钟的可清理子代理（主对话 {inv.main_count} / 保护中子代理 {inv.protected_sub_count}）",
                            "text_secondary",
                        )
                    return
                mode_map = {
                    "recycle": "移入 Windows 系统回收站（可随时还原）",
                    "archive": "先打 tar + SHA-256 复验再删除",
                    "delete": "直接删除",
                }
                mode_desc = mode_map.get(str(self.config.get("slot_clean_mode", "recycle")), "移入 Windows 系统回收站")
                ok = self._run_guarded_messagebox(
                    facade_attr("messagebox", messagebox).askyesno,
                    "确认清理历史子代理",
                    (
                        f"准备安全清理 {inv.cleanable_sub_count} 条已结束老旧子代理（超过 {protect_min} 分钟，约 {format_bytes_human(inv.cleanable_bytes)}）。\n\n"
                        f"• 清理方式：{mode_desc}\n"
                        f"• 永久保护：{inv.main_count} 条主对话、{inv.protected_sub_count} 条保护中子代理、{inv.unknown_count} 条未知文件（0 受影响）\n"
                        f"• 遇进程句柄占用将自动跳过，绝不强杀 Antigravity\n\n"
                        "确认立即执行吗？"
                    ),
                    parent=self.root,
                )
                if not ok or self._closing:
                    return
                self._set_slots_clean_btn("清理中…", self.theme["orange"])

                def _after_clean(res: SlotCleanupResult) -> None:
                    if self._closing:
                        return
                    self._set_slots_clean_btn("清理", self.theme["btn_text"])
                    if res.error:
                        msg = f"子代理清理中止：{res.error}"
                    else:
                        skip = f"（跳过占用 {res.skipped_locked_count}）" if res.skipped_locked_count else ""
                        msg = f"已清理 {res.removed_count} 条子代理，释放 {format_bytes_human(res.freed_bytes)}，当前剩余 {res.remaining_db_count} 条会话{skip}"
                    if self._expanded and self._expanded_built:
                        self._lbl_banner.configure(text=msg, fg=self.theme["red"] if res.error else self.theme["green"])
                    if self._slots_win is not None and not self._slots_win._closed:
                        self._slots_win.refresh()
                        self._slots_win.set_status_message(msg, "red" if res.error else "green")

                self._run_manual_clean_async(_after_clean)

            self.dispatch_to_ui(_prompt_and_clean)

        threading.Thread(target=_scan_bg, name="SlotPreCleanScanThread", daemon=True).start()

    def toggle_startup(self) -> None:
        """Toggle Windows Startup shortcut asynchronously so PowerShell COM never blocks UI."""
        if self._startup_busy:
            return
        self._startup_busy = True
        target_state = not self._startup_cached

        def _worker() -> None:
            err_msg = ""
            actual = self._startup_cached
            try:
                actual = facade_attr("set_startup_enabled", set_startup_enabled)(target_state, self.app_root)
            except Exception as exc:
                err_msg = str(exc)
                actual = facade_attr("is_startup_enabled", is_startup_enabled)()

            def _finish() -> None:
                self._startup_busy = False
                if self._closing:
                    return
                self._startup_cached = actual
                self._var_startup.set(actual)
                if self.tray is not None:
                    self.tray.refresh_menu()
                    if err_msg:
                        self.tray.notify("开机自启切换失败", err_msg[:180])
                elif err_msg and self._expanded and self._expanded_built:
                    self._lbl_banner.configure(text=f"开机自启切换失败: {err_msg[:80]}")

            self.dispatch_to_ui(_finish)

        threading.Thread(target=_worker, name="StartupToggleThread", daemon=True).start()

    def _sync_action_button_labels(self) -> None:
        if not self._expanded_built:
            return
        self._action_buttons["topmost"].configure(text=f"置顶:{'开' if self.config['topmost'] else '关'}")
        self._action_buttons["notify"].configure(text=f"通知:{'开' if self.config['notifications_enabled'] else '关'}")

    def copy_summary_to_clipboard(self) -> None:
        if self._latest_snapshot is None:
            return
        text = format_text_summary(self._latest_snapshot)
        try:
            self.root.clipboard_clear()
            self.root.clipboard_append(text)
            self.root.update_idletasks()
        except tk.TclError:
            return
        if self._expanded_built:
            btn = self._action_buttons["copy"]
            btn.configure(text="已复制 ✓", fg=self.theme["green"])
            prev_aid = getattr(self, "_copy_summary_aid", None)
            if prev_aid:
                try:
                    self.root.after_cancel(prev_aid)
                except tk.TclError:
                    pass
                if prev_aid in self._after_ids:
                    self._after_ids.remove(prev_aid)
            aid = self.root.after(1500, lambda: btn.configure(text="复制摘要", fg=self.theme["btn_text"]) if not self._closing else None)
            self._copy_summary_aid = aid
            self._after_ids.append(aid)

    def open_logs_folder(self) -> None:
        log_dir = self.engine.ls_log_path.parent
        if not log_dir.exists():
            log_dir = self.engine.brain_dir
        if log_dir.exists() and os.name == "nt":
            try:
                os.startfile(str(log_dir))  # type: ignore[attr-defined]
            except OSError:
                pass

    def request_immediate_poll(self) -> None:
        self._force_poll_event.set()

    def _refresh_range_buttons(self) -> None:
        if not self._expanded_built:
            return
        t = self.theme
        for rk, btn in self._range_buttons.items():
            active = rk == self._history_range
            btn.configure(
                bg=t["btn_hover"] if active else t["card_alt_bg"],
                fg=t["cyan"] if active else t["text_muted"],
                font=(UI_FONT, 7, "bold") if active else (UI_FONT, 7),
            )

    def set_history_range(self, range_key: str) -> None:
        if range_key not in HISTORY_RANGE_SPECS:
            return
        with self._view_lock:
            if range_key == self._history_range:
                return
            self._history_range = range_key
            self._view_gen += 1
        self._refresh_range_buttons()
        self.request_immediate_poll()

    def set_view_account(self, account_label: str) -> None:
        clean = (account_label or "").strip()
        snap = self._latest_snapshot
        if (
            clean
            and clean != "__all__"
            and snap is not None
            and snap.account.online
            and snap.account.short_label
            and clean.lower() == snap.account.short_label.strip().lower()
        ):
            clean = ""
        with self._view_lock:
            if clean == self._view_account:
                return
            self._view_account = clean
            self._view_gen += 1
        self._pinned_conv_id = None
        self.request_immediate_poll()

    def reset_live_view(self) -> None:
        with self._view_lock:
            changed = bool(self._view_account) or (self._history_range != "30m")
            self._view_account = ""
            self._history_range = "30m"
            if changed:
                self._view_gen += 1
        self._pinned_conv_id = None
        self._refresh_range_buttons()
        if changed:
            self.request_immediate_poll()

    def _show_account_selector_menu(self, event: tk.Event) -> None:
        self._hide_conv_tooltip()
        self._dragger.finish_or_cancel(commit=self._dragger.moved)
        t = self.theme
        snap = self._latest_snapshot
        cur_online = snap.account.short_label if (snap and snap.account.online) else ""
        known = list(snap.available_accounts) if snap else []
        with self._view_lock:
            cur_view = self._view_account
        menu = tk.Menu(
            self.root,
            tearoff=0,
            bg=t["card_bg"],
            fg=t["text_primary"],
            activebackground=t["btn_hover"],
            activeforeground=t["cyan"],
            bd=1,
        )
        eff_cur_view = (
            ""
            if (cur_view and cur_view != "__all__" and cur_online and cur_view.lower() == cur_online.lower())
            else cur_view
        )
        auto_lbl = f"● 自动跟随当前 ({cur_online})" if cur_online else "● 自动跟随当前账号"
        if eff_cur_view:
            auto_lbl = auto_lbl.replace("● ", "   ")
        menu.add_command(label=auto_lbl, command=lambda: self.set_view_account(""))
        other_accounts = [
            acc for acc in known
            if not (cur_online and acc.lower() == cur_online.lower())
        ]
        if other_accounts:
            menu.add_separator()
            for acc in other_accounts:
                mark = "● " if (eff_cur_view and eff_cur_view.lower() == acc.lower()) else "   "
                menu.add_command(label=f"{mark}{acc} (历史记录)", command=lambda a=acc: self.set_view_account(a))
        menu.add_separator()
        all_mark = "● " if eff_cur_view == "__all__" else "   "
        menu.add_command(label=f"{all_mark}全机合并视角", command=lambda: self.set_view_account("__all__"))
        self._popup_guard_depth += 1
        try:
            menu.tk_popup(event.x_root, event.y_root)
        finally:
            self._popup_guard_depth = max(0, self._popup_guard_depth - 1)
            try:
                menu.grab_release()
            except tk.TclError:
                pass
            if self._effective_topmost and not self._closing:
                self._ensure_topmost_zorder(force=False)
            try:
                self.root.after(500, lambda m=menu: m.destroy() if m.winfo_exists() else None)
            except tk.TclError:
                pass

    def _ensure_updater(self) -> UpdateManager:
        if self._updater is None:
            from core.updater import UpdateManager

            self._updater = UpdateManager(app_root=self.app_root)
        return self._updater

    def _set_temp_banner_notice(self, text: str, duration_sec: float = 6.0, level: str = "cyan") -> None:
        self._temp_banner_text = text
        self._temp_banner_until = time.monotonic() + max(1.0, float(duration_sec))
        self._temp_banner_level = "green" if level == "green" else "cyan"
        if self._expanded_built:
            t = self.theme
            if self._temp_banner_level == "green":
                self._banner_frame.configure(bg=t["green_bg"], highlightbackground=t["green"], highlightcolor=t["green"])
                self._lbl_banner.configure(bg=t["green_bg"], fg=t["green"], text=text)
            else:
                self._banner_frame.configure(bg=t["card_alt_bg"], highlightbackground=t["cyan"], highlightcolor=t["cyan"])
                self._lbl_banner.configure(bg=t["card_alt_bg"], fg=t["cyan"], text=text)

    def _current_update_mode(self) -> str:
        raw = str(self.config.get("update_mode") or "").strip()
        if raw in ("download", "auto_restart", "notify"):
            return raw
        return "auto_restart" if bool(self.config.get("auto_update_restart", False)) else "download"

    def _active_update_candidate(self) -> Optional[UpdateCheckResult]:
        upd = self._latest_update
        if upd is None or not upd.has_update or not upd.remote_version:
            return None
        ignored = str(self.config.get("update_ignored_version") or "").strip()
        if ignored and ignored == upd.remote_version and self._current_update_mode() != "auto_restart":
            return None
        return upd

    def _format_update_menu_label(self) -> str:
        if self._update_busy:
            return "正在更新中…"
        if self._downloaded_ready_version:
            return f"立即重启应用 v{self._downloaded_ready_version}"
        upd = self._active_update_candidate()
        if upd is not None:
            return f"更新至 v{upd.remote_version} 并重启"
        return f"立即检查更新 (v{self._running_version})"

    def _apply_update_banner_theme(self, is_error: Optional[bool] = None) -> None:
        if is_error is not None:
            self._update_banner_is_error = bool(is_error)
        if not self._expanded_built:
            return
        err_flag = self._update_banner_is_error
        t = self.theme
        bg = t["orange_bg"] if err_flag else t["card_alt_bg"]
        border = t["orange"] if err_flag else t["cyan"]
        fg = t["orange"] if err_flag else t["cyan"]
        self._update_banner_frame.configure(bg=bg, highlightbackground=border, highlightcolor=border)
        self._update_banner_top.configure(bg=bg)
        self._update_banner_btns.configure(bg=bg)
        self._lbl_update_banner.configure(bg=bg, fg=fg)
        btn_bg = t["orange"] if err_flag else t["cyan"]
        btn_fg = "#FFFFFF" if contrast_ratio("#FFFFFF", btn_bg) >= contrast_ratio("#0B111C", btn_bg) else "#0B111C"
        self._btn_update_now.configure(
            bg=btn_bg,
            fg=btn_fg,
        )
        self._btn_update_dismiss.configure(bg=t["btn_bg"], fg=t["text_secondary"])
        self._sync_update_auto_button()

    def _sync_update_auto_button(self) -> None:
        if not self._expanded_built:
            return
        t = self.theme
        mode = self._current_update_mode()
        if mode == "auto_restart":
            self._btn_update_auto.configure(text="自动重启", bg=t["green_bg"], fg=t["green"])
        elif mode == "download":
            self._btn_update_auto.configure(text="后台下载", bg=t["btn_hover"], fg=t["cyan"])
        else:
            self._btn_update_auto.configure(text="仅提示", bg=t["btn_bg"], fg=t["text_secondary"])

    def _on_bar_update_click(self) -> None:
        self.show_window()
        if not self._expanded:
            self.set_expanded(True)

    def _on_btn_update_now_click(self) -> None:
        if self._update_busy:
            return
        if self._downloaded_ready_version:
            self.restart_app()
            return
        self.trigger_apply_update(auto_triggered=False, restart_on_done=True)

    def _show_update_banner(self, text: str, is_error: bool = False, badge_ver: str = "") -> None:
        self._pending_update_banner = (text, bool(is_error), str(badge_ver or ""))
        self._update_banner_is_error = bool(is_error)
        geometry_changed = False
        if self._expanded_built:
            self._lbl_update_banner.configure(text=text)
            self._apply_update_banner_theme(is_error=is_error)
            if self._update_busy:
                self._btn_update_now.configure(text="更新中…")
            elif self._downloaded_ready_version and not is_error:
                self._btn_update_now.configure(text="立即重启")
            else:
                self._btn_update_now.configure(text="立即更新重启")
            if not self._update_banner_visible:
                self._update_banner_frame.pack(fill="x", pady=(5, 0))
                self._update_banner_visible = True
                geometry_changed = True
        else:
            self._update_banner_visible = True
        if badge_ver:
            self._lbl_bar_update.configure(text=f"↑v{badge_ver}")
            if not self._lbl_bar_update.winfo_manager():
                self._sep_upd.pack(side="left")
                self._lbl_bar_update.pack(side="left", padx=(0, 6))
                geometry_changed = True
        if geometry_changed and self._visible:
            self._clamp_window_to_screen()

    def _hide_update_banner(self) -> None:
        changed = False
        self._pending_update_banner = None
        if self._expanded_built:
            if self._update_banner_visible or self._update_banner_frame.winfo_manager():
                self._update_banner_frame.pack_forget()
                self._update_banner_visible = False
                changed = True
        else:
            self._update_banner_visible = False
        if self._lbl_bar_update.winfo_manager():
            self._sep_upd.pack_forget()
            self._lbl_bar_update.pack_forget()
            changed = True
        if changed and self._visible:
            self._clamp_window_to_screen()

    def _notify_update_error_once(self, dedupe_key: str, title: str, message: str) -> None:
        if self.tray is None:
            return
        if dedupe_key and dedupe_key == self._notified_update_error_key:
            return
        self._notified_update_error_key = dedupe_key
        self.tray.notify(title, message)

    def set_update_mode(self, mode: str) -> None:
        if mode not in ("download", "auto_restart", "notify"):
            return
        patch: Dict[str, Any] = {
            "update_mode": mode,
            "auto_update_restart": (mode == "auto_restart"),
        }
        if mode in ("download", "auto_restart"):
            patch["update_check_enabled"] = True
            self._var_update_check.set(True)
        self._save_config_patch(patch)
        self._var_update_mode.set(self._current_update_mode())
        self._var_auto_update.set(bool(self.config.get("auto_update_restart", False)))
        if hasattr(self, "_var_ctx_theme"):
            self._var_ctx_theme.set(str(self.config.get("theme", "midnight_blue")))
        self._sync_update_auto_button()
        if self.tray is not None:
            self.tray.refresh_menu()
        if self._downloaded_ready_version and mode == "auto_restart":
            aid = self.root.after(350, self.restart_app)
            self._after_ids.append(aid)
            return
        upd = self._active_update_candidate()
        if mode in ("download", "auto_restart") and upd is not None and not self._update_busy:
            self._ensure_updater().clear_failed_auto_version(upd.remote_version)
            self.trigger_apply_update(auto_triggered=True, restart_on_done=(mode == "auto_restart"))

    def cycle_update_mode(self) -> None:
        order = ("download", "auto_restart", "notify")
        cur = self._current_update_mode()
        nxt = order[(order.index(cur) + 1) % len(order)] if cur in order else "download"
        self.set_update_mode(nxt)

    def toggle_update_check_enabled(self) -> None:
        new_val = not bool(self.config.get("update_check_enabled", True))
        patch: Dict[str, Any] = {"update_check_enabled": new_val}
        if not new_val:
            # Disabling background update checks must also turn off auto-update-restart to keep UI/state consistent
            patch["auto_update_restart"] = False
            self._var_auto_update.set(False)
        self._save_config_patch(patch)
        self._var_update_check.set(bool(self.config.get("update_check_enabled", new_val)))
        self._var_update_mode.set(self._current_update_mode())
        self._sync_update_auto_button()
        if self.tray is not None:
            self.tray.refresh_menu()
        if new_val:
            self.check_for_updates_now(is_manual=False)

    def toggle_auto_update_restart(self) -> None:
        new_val = not bool(self.config.get("auto_update_restart", False))
        self.set_update_mode("auto_restart" if new_val else "download")

    def dismiss_current_update(self) -> None:
        if self._update_busy:
            return
        upd = self._latest_update
        if upd is not None and upd.remote_version:
            self._save_config_patch({"update_ignored_version": upd.remote_version})
        self._latest_update = None
        self._hide_update_banner()
        if self.tray is not None:
            self.tray.refresh_menu()

    def check_for_updates_now(self, is_manual: bool = True) -> None:
        if self._closing or self._update_busy:
            return
        if is_manual:
            self._set_temp_banner_notice(f"正在检查 GitHub 更新（当前 v{self._running_version}）…", duration_sec=6.0)
        updater = self._ensure_updater()
        updater.trigger_async_check(
            on_result=lambda res: self.dispatch_to_ui(lambda r=res: self._on_update_check_result(r)),
            is_manual=is_manual,
        )

    def check_or_apply_update(self) -> None:
        if self._downloaded_ready_version and not self._update_busy:
            self.restart_app()
            return
        upd = self._active_update_candidate()
        if upd is not None and not self._update_busy:
            self.trigger_apply_update(auto_triggered=False, restart_on_done=True)
        else:
            self.check_for_updates_now(is_manual=True)

    def trigger_apply_update(self, auto_triggered: bool = False, restart_on_done: Optional[bool] = None) -> None:
        if self._closing or self._update_busy:
            return
        updater = self._ensure_updater()
        upd = self._active_update_candidate()
        target_ver = upd.remote_version if upd is not None else ""
        if restart_on_done is None:
            restart_on_done = (not auto_triggered) or (self._current_update_mode() == "auto_restart")
        self._update_busy = True
        ver_txt = f"v{target_ver}" if target_ver else "最新版"
        if restart_on_done:
            prefix = "已开启自动重启，正在拉取" if auto_triggered else "正在下载并更新至"
            tail = "，完成后将自动重启…"
        else:
            prefix = "正在后台静默下载"
            tail = "（下次启动生效）…"
        self._show_update_banner(f"{prefix} {ver_txt}{tail}", is_error=False, badge_ver=target_ver)
        if self.tray is not None:
            self.tray.refresh_menu()
            if auto_triggered and restart_on_done and bool(self.config.get("notifications_enabled", True)):
                self.tray.notify("反重力监控 · 自动更新", f"检测到 {ver_txt}，正在后台自动更新并重启…")

        updater.trigger_async_apply(
            expected_remote_version=target_ver,
            on_done=lambda res, tv=target_ver, r_done=bool(restart_on_done): self.dispatch_to_ui(
                lambda r=res, a=auto_triggered, exp=tv, rd=r_done: self._on_update_apply_done(
                    r, a, expected_version=exp, restart_on_done=rd
                )
            ),
        )

    def _on_update_check_result(self, res: UpdateCheckResult) -> None:
        if self._closing:
            return
        self._local_version = res.local_version or self._local_version
        if res.error:
            self._consecutive_update_check_errors += 1
            if res.is_manual:
                self._set_temp_banner_notice(f"更新检查暂不可用：{res.error}", duration_sec=8.0)
                self._notify_update_error_once(f"chk:manual:{res.error[:64]}", "反重力监控 · 更新检查失败", res.error[:180])
            elif self._consecutive_update_check_errors >= 3:
                self._notify_update_error_once(
                    f"chk:bg:{res.error[:64]}",
                    "反重力监控 · 后台检查更新异常",
                    f"连续 {self._consecutive_update_check_errors} 次检查更新失败：{res.error[:140]}",
                )
            return

        self._consecutive_update_check_errors = 0
        if not res.has_update:
            self._latest_update = res
            if self._downloaded_ready_version and is_newer_version(self._downloaded_ready_version, self._running_version):
                self._show_update_banner(
                    f"✓ 已后台下载 v{self._downloaded_ready_version}（下次启动自动生效）",
                    is_error=False,
                    badge_ver=self._downloaded_ready_version,
                )
            else:
                self._hide_update_banner()
                if res.is_manual:
                    msg = f"✓ 当前已是最新版本 v{self._running_version}（{res.install_mode} 模式）"
                    self._set_temp_banner_notice(msg, duration_sec=6.0)
                    if self.tray is not None and (not self._visible or not self._expanded):
                        self.tray.notify("反重力监控 · 已是最新", msg)
            if self.tray is not None:
                self.tray.refresh_menu()
            return

        mode = self._current_update_mode()
        ignored = str(self.config.get("update_ignored_version") or "").strip()
        if (not res.is_manual) and ignored and ignored == res.remote_version and mode != "auto_restart":
            self._latest_update = None
            return

        self._latest_update = res
        if self._downloaded_ready_version == res.remote_version:
            self._show_update_banner(
                f"✓ 已后台下载 v{res.remote_version}（下次启动自动生效）",
                is_error=False,
                badge_ver=res.remote_version,
            )
            return

        summary_tail = f" · {truncate_display_width(res.summary, 42)}" if res.summary else ""
        banner_txt = f"发现新版本 v{res.remote_version}（当前 v{self._running_version}）{summary_tail}"
        self._show_update_banner(banner_txt, is_error=False, badge_ver=res.remote_version)

        if self.tray is not None:
            self.tray.refresh_menu()
            if self._notified_update_version != res.remote_version:
                self._notified_update_version = res.remote_version
                if mode == "notify" and bool(self.config.get("notifications_enabled", True)):
                    self.tray.notify(
                        f"反重力监控 · 新版本 v{res.remote_version}",
                        f"当前 v{self._running_version}{summary_tail}，点开悬浮窗可一键更新重启",
                    )

        # Default "download" silently prepares the update for next launch; "auto_restart" also restarts automatically
        if mode in ("download", "auto_restart") and not self._update_busy:
            updater = self._ensure_updater()
            if not updater.has_failed_auto_version(res.remote_version):
                self.trigger_apply_update(auto_triggered=True, restart_on_done=(mode == "auto_restart"))

    def _on_update_apply_done(
        self,
        res: UpdateApplyResult,
        auto_triggered: bool,
        expected_version: str = "",
        restart_on_done: bool = True,
    ) -> None:
        if self._closing:
            return
        self._update_busy = False
        if res.ok and res.needs_restart:
            self._notified_update_error_key = ""
            if self.config.get("update_ignored_version"):
                self._save_config_patch({"update_ignored_version": ""})
            if res.missing_requirements:
                miss_txt = ", ".join(res.missing_requirements[:4])
                warn_msg = f"已更新至 v{res.to_version}，缺少新依赖({miss_txt})，请先执行 pip install -r requirements.txt 后手动重启"
                self._show_update_banner(warn_msg, is_error=True, badge_ver=res.to_version)
                if self.tray is not None:
                    self.tray.refresh_menu()
                self._notify_update_error_once(f"req:{res.to_version}:{miss_txt}", "反重力监控 · 更新需补装依赖", warn_msg)
                return
            self._downloaded_ready_version = res.to_version
            if restart_on_done:
                self._show_update_banner(
                    f"✓ 已更新至 v{res.to_version}，正在安全重启监控…",
                    is_error=False,
                    badge_ver=res.to_version,
                )
                if self.tray is not None:
                    self.tray.refresh_menu()
                aid = self.root.after(350, self.restart_app)
                self._after_ids.append(aid)
            else:
                self._show_update_banner(
                    f"✓ 已后台下载 v{res.to_version}（下次启动自动生效）",
                    is_error=False,
                    badge_ver=res.to_version,
                )
                if self.tray is not None:
                    self.tray.refresh_menu()
                    if bool(self.config.get("notifications_enabled", True)):
                        self.tray.notify(
                            f"反重力监控 · v{res.to_version} 已就绪",
                            f"已在后台更新至 v{res.to_version}，下次启动自动生效（也可点悬浮窗立即重启）",
                        )
            return

        if res.ok and not res.needs_restart:
            self._latest_update = None
            self._hide_update_banner()
            msg = res.message or f"✓ 当前已是最新版本 v{res.to_version}"
            self._set_temp_banner_notice(msg, duration_sec=6.0)
            if self.tray is not None:
                self.tray.refresh_menu()
                if not self._visible or not self._expanded:
                    self.tray.notify("反重力监控 · 已是最新", msg)
            return

        # Failure path: distinguish permanent blockers (dirty tree/fork) vs transient network blips, ALWAYS alert user clearly!
        updater = self._ensure_updater()
        for ver_key in {v for v in (expected_version, res.to_version) if v}:
            if res.dirty_blocked:
                updater.mark_auto_version_failed(ver_key, permanent=True)
            elif auto_triggered:
                updater.mark_auto_version_failed(ver_key, permanent=False)
        err_short = truncate_display_width(res.error or "更新失败，请稍后重试", 54)
        self._show_update_banner(f"更新异常：{err_short}", is_error=True, badge_ver=res.to_version or expected_version)
        if self.tray is not None:
            self.tray.refresh_menu()
        err_body = res.error[:180] if res.error else "更新失败，请稍后重试"
        self._notify_update_error_once(
            f"apply:{res.to_version or expected_version}:{err_body[:64]}",
            "反重力监控 · 更新异常提醒",
            err_body,
        )

    def restart_app(self) -> None:
        if self._closing:
            return
        cb = self._on_restart
        if cb is not None:
            cb()
        self.shutdown()
