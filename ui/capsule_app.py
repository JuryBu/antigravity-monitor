"""Borderless Win11 rounded floating capsule & expandable diagnostics dashboard (facade)."""

from __future__ import annotations

import queue
import threading
import tkinter as tk
from tkinter import messagebox
from pathlib import Path
from typing import TYPE_CHECKING, Any, Callable, Dict, List, Optional, Tuple

from core.config_store import ConfigStore
from core.log_monitor import AntigravityMonitorEngine, MonitorSnapshot
from core.startup_manager import is_startup_enabled, set_startup_enabled
from core.version import APP_VERSION, read_local_version_info
from ui.capsule import (
    CapsuleActionsMixin,
    CapsuleBuilderMixin,
    CapsuleRenderingMixin,
    CapsuleTooltipsMixin,
)
from ui.capsule.formatters import (
    FRESHNESS_RESCUE_WINDOW_SEC,
    MONO_FONT,
    UI_FONT,
    _BJ_TZ,
    _CACHE_REASON_CN_FALLBACK,
    _COLD_SHORT_BADGE_FALLBACK,
    _LOG_CELL_TITLES,
    _format_beijing_reset_clock,
    _format_duration_short,
    _lerp_hex,
    _resolve_reset_remaining_sec,
    compute_steps_color,
    format_freshness_status,
    resolve_cache_visual_tier,
    resolve_tier_display,
)
from ui.detail_window import ConversationDetailWindow
from ui.drag_proxy import LightweightProxyDragger
from ui.slots_window import ConversationSlotsWindow
from ui.themes import THEMES, get_theme
from ui.wallpaper import WallpaperManager
from ui.win32_topmost import (
    _DWMWA_CLOAKED,
    _GA_ROOT,
    _GWL_EXSTYLE,
    _GW_HWNDPREV,
    _HWND_NOTOPMOST,
    _HWND_TOPMOST,
    _QUNS_PRESENTATION_MODE,
    _QUNS_RUNNING_D3D_FULL_SCREEN,
    _SWP_NOACTIVATE,
    _SWP_NOMOVE,
    _SWP_NOOWNERZORDER,
    _SWP_NOSIZE,
    _SWP_TOPMOST_FLAGS,
    _TOPMOST_YIELD_CLASSES,
    _WIN32_DWMAPI,
    _WIN32_SHELL32,
    _WIN32_USER32,
    _WS_EX_LAYERED,
    _WS_EX_TOPMOST,
    _WS_EX_TRANSPARENT,
    _apply_win11_rounded_corners,
    _apply_win32_window_alpha,
    _check_win32_topmost_health,
    _enforce_win32_topmost_noactivate,
    _get_virtual_screen_bounds,
    _get_win32_dwmapi,
    _get_win32_shell32,
    _get_win32_user32,
    _is_own_foreground_popup_or_dialog,
    _is_win32_fullscreen_or_presentation,
    _is_win32_window_cloaked,
    _is_win32_window_disabled,
    _is_win32_window_topmost,
    _resolve_tk_toplevel_hwnd,
    _sort_win32_hwnds_bottom_to_top,
    _strip_win32_layered_style,
)
from ui.window_drag import SmoothWindowDragger

if TYPE_CHECKING:
    from core.updater import UpdateCheckResult, UpdateManager


class AntigravityCapsuleApp(
    CapsuleBuilderMixin,
    CapsuleActionsMixin,
    CapsuleTooltipsMixin,
    CapsuleRenderingMixin,
):
    """Two-state floating HUD (compact capsule + expandable 5-section diagnostic panel)."""

    def __init__(
        self,
        app_root: Path,
        config_store: ConfigStore,
        engine: AntigravityMonitorEngine,
        enable_tray: bool = True,
        start_minimized_override: Optional[bool] = None,
        on_restart: Optional[Callable[[], None]] = None,
        update_manager: Optional[UpdateManager] = None,
    ) -> None:
        self.app_root = Path(app_root).resolve()
        self.config_store = config_store
        self.engine = engine
        self.config: Dict[str, Any] = self.config_store.load()
        self.engine.update_config(self.config)
        self._wallpaper_mgr = WallpaperManager()
        self._appearance_preview_override: Optional[Dict[str, Any]] = None
        self._wallpaper_photo: Any = None
        self._banner_photo: Any = None
        self._wp_redraw_after_id: Optional[str] = None
        self._last_wp_render_sig: Optional[Tuple[Any, ...]] = None
        self.theme: Dict[str, str] = self._resolve_runtime_theme()
        self._on_restart = on_restart
        self._enable_tray = enable_tray
        self._start_minimized_override = start_minimized_override
        self._updater: Optional[UpdateManager] = update_manager
        self._local_version: str = str(read_local_version_info(self.app_root).get("version") or APP_VERSION)
        self._running_version: str = self._local_version

        self._expanded: bool = False
        self._expanded_built: bool = False
        self._details_win: Optional[tk.Toplevel] = None
        self._details_outer: Optional[tk.Frame] = None
        self._pending_update_banner: Optional[Tuple[str, bool, str]] = None
        self._visible: bool = True
        self._closing: bool = False
        self._latest_snapshot: Optional[MonitorSnapshot] = None
        self._last_steps_pct: int = 0
        self._last_steps_color: str = self.theme["green"]
        self._last_slots_pct: int = 0
        self._last_slots_color: str = self.theme["green"]
        self._startup_cached: bool = is_startup_enabled()
        self._startup_busy: bool = False

        self._dragging: bool = False
        self._drag_idle_event = threading.Event()
        self._drag_idle_event.set()
        if hasattr(self.engine, "set_should_yield_fn"):
            self.engine.set_should_yield_fn(self._is_any_window_dragging)
        self._pending_drag_snapshot: Optional[MonitorSnapshot] = None
        self._pending_clamp: bool = False
        self._root_min_w: int = 1
        self._suppress_render_clamp: bool = False
        self._last_expanded_geom_sig: Optional[Tuple[int, ...]] = None
        self._last_conv_bars_sig: Optional[Tuple[Any, ...]] = None

        self._after_ids: List[str] = []
        self._snapshot_queue: "queue.Queue[Tuple[int, MonitorSnapshot]]" = queue.Queue(maxsize=2)
        self._stop_event = threading.Event()
        self._force_poll_event = threading.Event()
        self._view_lock = threading.Lock()
        self._view_gen: int = 0
        self._worker_thread: Optional[threading.Thread] = None
        self.tray = None

        self.root = tk.Tk()
        self.root.withdraw()
        self.root.title("反重力监控")
        self.root.overrideredirect(True)
        self.root.attributes("-topmost", bool(self.config["topmost"]))
        init_alpha = max(0.72, min(1.0, float(self.config["window_alpha"])))
        if init_alpha < 0.995:
            self.root.attributes("-alpha", init_alpha)
        self.root.configure(bg=self.theme["border"])
        self._dragger = LightweightProxyDragger(
            self.root,
            move_threshold=4,
            on_drag_start=self._on_dragger_started,
            on_drag_move_start=self._on_dragger_move_started,
            on_drag_end=self._on_dragger_ended,
            on_drag_cancel=self._on_dragger_cancelled,
            size_provider=self._get_collapsed_bar_size,
            theme_provider=lambda: self.theme,
            title_provider=self._get_drag_proxy_title,
            header_height_provider=self._get_collapsed_bar_height,
            screen_bounds_fn=lambda _w: _get_virtual_screen_bounds(self.root),
            exact_bar_height=True,
            focus_on_restore=False,
            lock_size_on_restore=False,
            restore_clamp_fn=self._clamp_main_bar_restore_pos,
            custom_draw_fn=self._draw_main_bar_drag_proxy,
            prefer_direct_chase=True,
        )
        self.root.bind("<FocusOut>", self._on_root_focus_out)

        ico_path = self.app_root / "assets" / "app-icon.ico"
        if ico_path.is_file():
            try:
                self.root.iconbitmap(default=str(ico_path))
            except tk.TclError:
                pass

        self._outer = tk.Frame(self.root, bg=self.theme["border"], padx=1, pady=1)
        self._outer.pack(fill="both", expand=True)
        self._surface = tk.Frame(self._outer, bg=self.theme["panel_bg"])
        self._surface.pack(fill="both", expand=True)

        self._var_topmost = tk.BooleanVar(master=self.root, value=bool(self.config["topmost"]))
        self._effective_topmost: bool = bool(self.config["topmost"])
        self._popup_guard_depth: int = 0
        self._last_topmost_check_ts: float = 0.0
        self._last_topmost_enforce_ts: float = 0.0
        self._topmost_blocker_hwnd: int = 0
        self._topmost_blocker_fails: int = 0
        self._var_startup = tk.BooleanVar(master=self.root, value=self._startup_cached)
        self._var_notifications = tk.BooleanVar(master=self.root, value=bool(self.config["notifications_enabled"]))
        self._var_start_min = tk.BooleanVar(master=self.root, value=bool(self.config["start_minimized"]))
        self._var_auto_clean = tk.BooleanVar(master=self.root, value=bool(self.config.get("slot_auto_clean_enabled", False)))
        self._var_update_check = tk.BooleanVar(master=self.root, value=bool(self.config.get("update_check_enabled", True)))
        self._var_update_mode = tk.StringVar(master=self.root, value=self._current_update_mode())
        self._var_auto_update = tk.BooleanVar(master=self.root, value=bool(self.config.get("auto_update_restart", False)))

        self._tooltip_win: Optional[tk.Toplevel] = None
        self._tooltip_pool_win: Optional[tk.Toplevel] = None
        self._tooltip_pool_inner: Optional[tk.Frame] = None
        self._tooltip_pool_lbl: Optional[tk.Label] = None
        self._conv_hover_texts: List[str] = []
        self._conv_row_ids: List[str] = []
        self._conv_row_carryover: List[bool] = []
        self._hovered_row_idx: Optional[int] = None
        self._pinned_conv_id: Optional[str] = None
        self._status_hover_override: Optional[str] = None
        self._cache_hover_override: Optional[str] = None
        self._acc_hover_override: Optional[str] = None
        self._fresh_hover_override: Optional[str] = None
        self._speed_hover_override: Optional[str] = None
        self._steps_hover_override: Optional[str] = None
        self._slots_hover_override: Optional[str] = None
        self._detail_win: Optional[ConversationDetailWindow] = None
        self._slots_win: Optional[ConversationSlotsWindow] = None
        self._settings_win: Optional[Any] = None
        self._appearance_win: Optional[Any] = None
        self._slots_cleaning_busy: bool = False
        self._auto_clean_thread: Optional[threading.Thread] = None
        self._last_main_risk_alerted: bool = False
        self._ctx_clean_menu_idx: Optional[int] = None
        self._ctx_update_menu_idx: Optional[int] = None
        self._latest_update: Optional[UpdateCheckResult] = None
        self._update_busy: bool = False
        self._downloaded_ready_version: str = ""
        self._notified_update_version: str = ""
        self._notified_update_error_key: str = ""
        self._consecutive_update_check_errors: int = 0
        self._update_banner_visible: bool = False
        self._update_banner_is_error: bool = False
        self._temp_banner_until: float = 0.0
        self._temp_banner_text: str = ""
        self._temp_banner_level: str = "cyan"
        self._conv_filter: str = str(self.config.get("conv_filter", "main"))
        self._view_account: str = ""
        self._history_range: str = "30m"
        self._conv_list_rows: int = int(self.config.get("conv_list_rows", 5))
        self._conv_row_px: int = 24
        self._resize_origin_y: int = 0
        self._resize_origin_rows: int = self._conv_list_rows
        self._scroll_drag_origin_y: int = 0
        self._scroll_drag_origin_top: float = 0.0

        self._build_collapsed_bar()
        self._apply_collapsed_bar_visibility()
        self._build_context_menu()
        self._apply_theme_colors()

        self.root.update_idletasks()
        self._place_initial_window()

        start_min = self.config["start_minimized"] if start_minimized_override is None else start_minimized_override
        if start_min and enable_tray:
            self.hide_window()
        else:
            self.root.deiconify()
            self.root.update_idletasks()
            self._apply_dwm_rounding()
            try:
                aid = self.root.after(120, self._warm_up_main_drag_proxy)
                self._after_ids.append(aid)
            except tk.TclError:
                pass

        self.root.protocol("WM_DELETE_WINDOW", self.hide_window if enable_tray else self.shutdown)
