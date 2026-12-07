"""Win32 topmost Z-order watchdog, fullscreen/presentation detection, DWM rounding, and screen bounds."""

from __future__ import annotations

import ctypes
from ctypes import wintypes
import os
import sys
import tkinter as tk
from typing import Any, Dict, List, Optional, Tuple, TypeVar

_T = TypeVar("_T")


def facade_attr(name: str, default: _T) -> Any:
    """Resolve ``name`` from ``ui.capsule_app`` when loaded without importing ``ui.capsule`` (zero cycle)."""
    mod = sys.modules.get("ui.capsule_app")
    if mod is not None and hasattr(mod, name):
        return getattr(mod, name)
    return default

_WIN32_USER32: Optional[ctypes.WinDLL] = None
_WIN32_DWMAPI: Optional[ctypes.WinDLL] = None
_WIN32_SHELL32: Optional[ctypes.WinDLL] = None

_GWL_EXSTYLE = -20
_GW_HWNDPREV = 3
_GA_ROOT = 2
_WS_EX_TOPMOST = 0x00000008
_WS_EX_TRANSPARENT = 0x00000020
_WS_EX_LAYERED = 0x00080000
_HWND_TOPMOST = -1
_HWND_NOTOPMOST = -2
_SWP_NOSIZE = 0x0001
_SWP_NOMOVE = 0x0002
_SWP_NOZORDER = 0x0004
_SWP_NOACTIVATE = 0x0010
_SWP_FRAMECHANGED = 0x0020
_SWP_NOOWNERZORDER = 0x0200
_SWP_TOPMOST_FLAGS = _SWP_NOMOVE | _SWP_NOSIZE | _SWP_NOACTIVATE | _SWP_NOOWNERZORDER
_SWP_STYLE_REFRESH_FLAGS = _SWP_NOMOVE | _SWP_NOSIZE | _SWP_NOZORDER | _SWP_NOACTIVATE | _SWP_FRAMECHANGED
_RDW_STYLE_REFRESH_FLAGS = 0x0001 | 0x0004 | 0x0080 | 0x0100  # INVALIDATE | ERASE | ALLCHILDREN | UPDATENOW
_DWMWA_CLOAKED = 14
_QUNS_RUNNING_D3D_FULL_SCREEN = 3
_QUNS_PRESENTATION_MODE = 4

# System shell / IME / task-view / popup window classes that a floating HUD should always yield to
_TOPMOST_YIELD_CLASSES = frozenset(
    {
        "shell_traywnd",
        "shell_secondarytraywnd",
        "notifyiconoverflowwindow",
        "toplevelwindowforoverflowxamlisland",
        "windows.ui.core.corewindow",
        "xamlexplorerhostislandwindow",
        "xaml_windowedpopupclass",
        "taskmanagerwindow",
        "multitaskingviewframe",
        "tasklistthumbnailwnd",
        "shell_inputswitchtoplevelwindow",
        "foregroundstaging",
        "livepreview",
        "winuidesktopwin32windowclass",
        "popuphost",
        "msctfime ui",
        "ime",
        "cicmarshalwndclass",
        "tooltips_class32",
        "#32768",
        "progman",
        "workerw",
    }
)


def _get_win32_user32() -> Optional[ctypes.WinDLL]:
    global _WIN32_USER32
    if os.name != "nt":
        return None
    if _WIN32_USER32 is not None:
        return _WIN32_USER32
    try:
        u32 = ctypes.WinDLL("user32", use_last_error=True)
        u32.GetParent.argtypes = [wintypes.HWND]
        u32.GetParent.restype = wintypes.HWND
        u32.GetAncestor.argtypes = [wintypes.HWND, wintypes.UINT]
        u32.GetAncestor.restype = wintypes.HWND
        u32.GetSystemMetrics.argtypes = [ctypes.c_int]
        u32.GetSystemMetrics.restype = ctypes.c_int
        u32.IsWindow.argtypes = [wintypes.HWND]
        u32.IsWindow.restype = wintypes.BOOL
        u32.IsWindowVisible.argtypes = [wintypes.HWND]
        u32.IsWindowVisible.restype = wintypes.BOOL
        u32.IsWindowEnabled.argtypes = [wintypes.HWND]
        u32.IsWindowEnabled.restype = wintypes.BOOL
        u32.IsIconic.argtypes = [wintypes.HWND]
        u32.IsIconic.restype = wintypes.BOOL
        u32.GetWindow.argtypes = [wintypes.HWND, wintypes.UINT]
        u32.GetWindow.restype = wintypes.HWND
        u32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
        u32.GetWindowRect.restype = wintypes.BOOL
        u32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
        u32.GetWindowThreadProcessId.restype = wintypes.DWORD
        u32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
        u32.GetClassNameW.restype = ctypes.c_int
        u32.GetForegroundWindow.argtypes = []
        u32.GetForegroundWindow.restype = wintypes.HWND
        u32.SetWindowPos.argtypes = [
            wintypes.HWND,
            wintypes.HWND,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            wintypes.UINT,
        ]
        u32.SetWindowPos.restype = wintypes.BOOL
        gwl_fn = getattr(u32, "GetWindowLongPtrW", None) or u32.GetWindowLongW
        gwl_fn.argtypes = [wintypes.HWND, ctypes.c_int]
        gwl_fn.restype = ctypes.c_ssize_t
        swl_fn = getattr(u32, "SetWindowLongPtrW", None) or u32.SetWindowLongW
        swl_fn.argtypes = [wintypes.HWND, ctypes.c_int, ctypes.c_ssize_t]
        swl_fn.restype = ctypes.c_ssize_t
        u32.SetLayeredWindowAttributes.argtypes = [wintypes.HWND, wintypes.COLORREF, ctypes.c_ubyte, wintypes.DWORD]
        u32.SetLayeredWindowAttributes.restype = wintypes.BOOL
        u32.RedrawWindow.argtypes = [wintypes.HWND, ctypes.c_void_p, ctypes.c_void_p, wintypes.UINT]
        u32.RedrawWindow.restype = wintypes.BOOL
        _WIN32_USER32 = u32
        return u32
    except Exception:
        return None


def _get_win32_dwmapi() -> Optional[ctypes.WinDLL]:
    global _WIN32_DWMAPI
    if os.name != "nt":
        return None
    if _WIN32_DWMAPI is not None:
        return _WIN32_DWMAPI
    try:
        dwmapi = ctypes.WinDLL("dwmapi", use_last_error=True)
        dwmapi.DwmSetWindowAttribute.argtypes = [
            wintypes.HWND,
            wintypes.DWORD,
            ctypes.c_void_p,
            wintypes.DWORD,
        ]
        dwmapi.DwmSetWindowAttribute.restype = ctypes.c_long
        dwmapi.DwmGetWindowAttribute.argtypes = [
            wintypes.HWND,
            wintypes.DWORD,
            ctypes.c_void_p,
            wintypes.DWORD,
        ]
        dwmapi.DwmGetWindowAttribute.restype = ctypes.c_long
        _WIN32_DWMAPI = dwmapi
        return dwmapi
    except Exception:
        return None


def _get_win32_shell32() -> Optional[ctypes.WinDLL]:
    global _WIN32_SHELL32
    if os.name != "nt":
        return None
    if _WIN32_SHELL32 is not None:
        return _WIN32_SHELL32
    try:
        shell32 = ctypes.WinDLL("shell32", use_last_error=True)
        shell32.SHQueryUserNotificationState.argtypes = [ctypes.POINTER(ctypes.c_int)]
        shell32.SHQueryUserNotificationState.restype = ctypes.c_long
        _WIN32_SHELL32 = shell32
        return shell32
    except Exception:
        return None


def _is_win32_fullscreen_or_presentation() -> bool:
    """Return True when a D3D fullscreen app/game or presentation mode is active (yield cleanly)."""
    shell32 = facade_attr("_get_win32_shell32", _get_win32_shell32)()
    if shell32 is None:
        return False
    try:
        state = ctypes.c_int(0)
        hr = int(shell32.SHQueryUserNotificationState(ctypes.byref(state)))
        return hr == 0 and int(state.value) in (_QUNS_RUNNING_D3D_FULL_SCREEN, _QUNS_PRESENTATION_MODE)
    except Exception:
        return False


def _resolve_tk_toplevel_hwnd(win: Optional[tk.Misc]) -> int:
    """Resolve outer Win32 HWND for a Tk root/Toplevel without forcing layout."""
    if os.name != "nt" or win is None:
        return 0
    try:
        if not win.winfo_exists():
            return 0
        wid = int(win.winfo_id() or 0)
        if not wid:
            return 0
        u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
        if u32 is None:
            return 0
        ga_fn = getattr(u32, "GetAncestor", None)
        root_h = int(ga_fn(wintypes.HWND(wid), _GA_ROOT) or 0) if callable(ga_fn) else 0
        if not root_h:
            root_h = int(u32.GetParent(wintypes.HWND(wid)) or 0)
        hwnd = root_h if root_h else wid
        return hwnd if u32.IsWindow(wintypes.HWND(hwnd)) else 0
    except Exception:
        return 0


def _is_win32_window_cloaked(hwnd: int) -> bool:
    dwmapi = facade_attr("_get_win32_dwmapi", _get_win32_dwmapi)()
    if dwmapi is None or not hwnd:
        return False
    try:
        cloaked = wintypes.DWORD(0)
        hr = dwmapi.DwmGetWindowAttribute(
            wintypes.HWND(hwnd),
            wintypes.DWORD(_DWMWA_CLOAKED),
            ctypes.byref(cloaked),
            wintypes.DWORD(ctypes.sizeof(cloaked)),
        )
        return hr == 0 and int(cloaked.value) != 0
    except Exception:
        return False


def _is_win32_window_topmost(hwnd: int) -> bool:
    if os.name != "nt" or not hwnd:
        return False
    u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
    if u32 is None:
        return False
    try:
        h = wintypes.HWND(hwnd)
        if not u32.IsWindow(h):
            return False
        gwl_fn = getattr(u32, "GetWindowLongPtrW", None) or u32.GetWindowLongW
        return bool(int(gwl_fn(h, _GWL_EXSTYLE)) & _WS_EX_TOPMOST)
    except Exception:
        return False


def _is_win32_window_disabled(hwnd: int) -> bool:
    """Return True when Win32 disabled a window (e.g. an active native modal messagebox/filedialog owns it)."""
    if os.name != "nt" or not hwnd:
        return False
    u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
    if u32 is None:
        return False
    try:
        h = wintypes.HWND(hwnd)
        if not u32.IsWindow(h):
            return False
        is_en = getattr(u32, "IsWindowEnabled", None)
        if not callable(is_en):
            return False
        return not bool(is_en(h))
    except Exception:
        return False


def _sort_win32_hwnds_bottom_to_top(hwnds: List[int], *, max_walk: int = 512) -> List[int]:
    """Sort a small list of same-process HWNDs in exact Win32 Z-order from bottom-most to top-most."""
    if len(hwnds) <= 1 or os.name != "nt":
        return list(hwnds)
    u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
    if u32 is None:
        return list(hwnds)
    target_set = set(hwnds)
    above_counts: Dict[int, int] = {}
    try:
        for h in hwnds:
            count = 0
            cur = int(u32.GetWindow(wintypes.HWND(h), _GW_HWNDPREV) or 0)
            steps = 0
            while cur and steps < max_walk:
                steps += 1
                if cur in target_set:
                    count += 1
                cur = int(u32.GetWindow(wintypes.HWND(cur), _GW_HWNDPREV) or 0)
            above_counts[h] = count
    except Exception:
        return list(hwnds)
    return [h for _, h in sorted(enumerate(hwnds), key=lambda pair: (-above_counts.get(pair[1], 0), pair[0]))]


def _check_win32_topmost_health(
    hwnd: int,
    *,
    own_pid: int,
    max_total_walk: int = 512,
    max_visible_walk: int = 32,
) -> Tuple[bool, str, int]:
    """Read-only Win32 check: detect lost WS_EX_TOPMOST or Z-order demotion behind a normal non-topmost app.

    Returns ``(needs_restore, reason, blocker_hwnd)``. Always yields cleanly to other topmost layers,
    system shell/IME/task-view windows, and click-through overlays (zero fighting, zero flicker).
    """
    if os.name != "nt" or not hwnd:
        return False, "unsupported", 0
    u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
    if u32 is None:
        return False, "no_user32", 0
    try:
        h = wintypes.HWND(hwnd)
        if not u32.IsWindow(h) or not u32.IsWindowVisible(h) or u32.IsIconic(h):
            return False, "not_visible", 0
        trect = wintypes.RECT()
        if not u32.GetWindowRect(h, ctypes.byref(trect)):
            return False, "no_rect", 0
        if (trect.right - trect.left) <= 0 or (trect.bottom - trect.top) <= 0:
            return False, "empty_rect", 0

        gwl_fn = getattr(u32, "GetWindowLongPtrW", None) or u32.GetWindowLongW
        ex = int(gwl_fn(h, _GWL_EXSTYLE))
        if not (ex & _WS_EX_TOPMOST):
            return True, "exstyle_lost", 0

        cls_buf = ctypes.create_unicode_buffer(256)
        prect = wintypes.RECT()
        cur = int(u32.GetWindow(h, _GW_HWNDPREV) or 0)
        total_steps = 0
        vis_steps = 0
        while cur and total_steps < max_total_walk and vis_steps < max_visible_walk:
            total_steps += 1
            ph = wintypes.HWND(cur)
            nxt = int(u32.GetWindow(ph, _GW_HWNDPREV) or 0)
            if not u32.IsWindowVisible(ph) or u32.IsIconic(ph):
                cur = nxt
                continue
            ppid = wintypes.DWORD(0)
            u32.GetWindowThreadProcessId(ph, ctypes.byref(ppid))
            if int(ppid.value) == own_pid:
                cur = nxt
                continue
            vis_steps += 1
            pex = int(gwl_fn(ph, _GWL_EXSTYLE))
            # Always yield to click-through transparent overlays and legitimate third-party/system topmost layers
            if (pex & _WS_EX_TRANSPARENT) or (pex & _WS_EX_TOPMOST):
                cur = nxt
                continue
            clen = int(u32.GetClassNameW(ph, cls_buf, 256) or 0)
            cls_low = cls_buf.value[:clen].strip().lower() if clen > 0 else ""
            if cls_low in _TOPMOST_YIELD_CLASSES:
                cur = nxt
                continue
            if not u32.GetWindowRect(ph, ctypes.byref(prect)):
                cur = nxt
                continue
            pw = prect.right - prect.left
            ph_px = prect.bottom - prect.top
            if pw < 40 or ph_px < 20 or prect.right <= -10000 or prect.bottom <= -10000:
                cur = nxt
                continue
            if facade_attr("_is_win32_window_cloaked", _is_win32_window_cloaked)(cur):
                cur = nxt
                continue
            # A real visible non-topmost window sits in front of us -> Z-order demoted out of topmost band!
            return True, "behind_non_topmost", cur
        return False, "ok", 0
    except Exception:
        return False, "error", 0


def _enforce_win32_topmost_noactivate(
    hwnd: int,
    *,
    insert_after: int = _HWND_TOPMOST,
    pulse_reset: bool = False,
) -> bool:
    """Reassert Win32 topmost Z-order without activating, moving, resizing, or flashing."""
    if os.name != "nt" or not hwnd:
        return False
    u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
    if u32 is None:
        return False
    try:
        h = wintypes.HWND(hwnd)
        if not u32.IsWindow(h):
            return False
        if pulse_reset:
            # Break Windows DWM / Tk cached-topmost staleness by toggling NOTOPMOST -> target silently
            u32.SetWindowPos(h, wintypes.HWND(_HWND_NOTOPMOST), 0, 0, 0, 0, _SWP_TOPMOST_FLAGS)
        return bool(u32.SetWindowPos(h, wintypes.HWND(insert_after), 0, 0, 0, 0, _SWP_TOPMOST_FLAGS))
    except Exception:
        return False


def _is_own_foreground_popup_or_dialog(own_pid: int) -> bool:
    """Return True when this process currently owns a foreground Win32 popup menu (#32768) or dialog (#32770)."""
    if os.name != "nt":
        return False
    u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
    if u32 is None:
        return False
    try:
        fg = int(u32.GetForegroundWindow() or 0)
        if not fg:
            return False
        pid = wintypes.DWORD(0)
        u32.GetWindowThreadProcessId(wintypes.HWND(fg), ctypes.byref(pid))
        if int(pid.value) != own_pid:
            return False
        buf = ctypes.create_unicode_buffer(256)
        clen = int(u32.GetClassNameW(wintypes.HWND(fg), buf, 256) or 0)
        cls = buf.value[:clen].strip().lower() if clen > 0 else ""
        return cls in ("#32768", "#32770")
    except Exception:
        return False


def _get_virtual_screen_bounds(root: tk.Tk) -> Tuple[int, int, int, int]:
    """Return (left, top, right, bottom) across multi-monitor Windows setups (supports negative coords)."""
    if os.name == "nt":
        try:
            u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
            if u32 is not None:
                vx = int(u32.GetSystemMetrics(76))  # SM_XVIRTUALSCREEN
                vy = int(u32.GetSystemMetrics(77))  # SM_YVIRTUALSCREEN
                vw = int(u32.GetSystemMetrics(78))  # SM_CXVIRTUALSCREEN
                vh = int(u32.GetSystemMetrics(79))  # SM_CYVIRTUALSCREEN
                if vw > 0 and vh > 0:
                    return vx, vy, vx + vw, vy + vh
        except Exception:
            pass
    return 0, 0, root.winfo_screenwidth(), root.winfo_screenheight()


def _apply_win11_rounded_corners(hwnd: int) -> None:
    """Request Windows 11 DWM native rounded corners; silently ignored on older OS."""
    if os.name != "nt" or not hwnd:
        return
    try:
        dwmapi = facade_attr("_get_win32_dwmapi", _get_win32_dwmapi)()
        if dwmapi is None:
            return
        DWMWA_WINDOW_CORNER_PREFERENCE = 33
        DWMWCP_ROUND = ctypes.c_int(2)
        dwmapi.DwmSetWindowAttribute(
            wintypes.HWND(hwnd),
            wintypes.DWORD(DWMWA_WINDOW_CORNER_PREFERENCE),
            ctypes.byref(DWMWCP_ROUND),
            wintypes.DWORD(ctypes.sizeof(DWMWCP_ROUND)),
        )
    except Exception:
        pass


def _strip_win32_layered_style(win: Optional[tk.Misc]) -> bool:
    """Clear lingering Win32 WS_EX_LAYERED left behind by Tk 8.6 even after alpha returns to 1.0."""
    if os.name != "nt" or win is None:
        return False
    hwnd = _resolve_tk_toplevel_hwnd(win)
    if not hwnd:
        return False
    u32 = facade_attr("_get_win32_user32", _get_win32_user32)()
    if u32 is None:
        return False
    try:
        gwl_fn = getattr(u32, "GetWindowLongPtrW", None) or u32.GetWindowLongW
        swl_fn = getattr(u32, "SetWindowLongPtrW", None) or u32.SetWindowLongW
        ex = int(gwl_fn(wintypes.HWND(hwnd), _GWL_EXSTYLE))
        if not (ex & _WS_EX_LAYERED):
            return False
        swl_fn(wintypes.HWND(hwnd), _GWL_EXSTYLE, ctypes.c_ssize_t(ex & ~_WS_EX_LAYERED))
        u32.SetWindowPos(
            wintypes.HWND(hwnd),
            wintypes.HWND(0),
            0,
            0,
            0,
            0,
            wintypes.UINT(_SWP_STYLE_REFRESH_FLAGS),
        )
        if bool(u32.IsWindowVisible(wintypes.HWND(hwnd))):
            u32.RedrawWindow(wintypes.HWND(hwnd), None, None, wintypes.UINT(_RDW_STYLE_REFRESH_FLAGS))
        return True
    except Exception:
        return False


def _apply_win32_window_alpha(win: Optional[tk.Misc], alpha: float) -> None:
    """Apply window opacity while keeping Win32 WS_EX_LAYERED & Tk internal alpha cache strictly in sync."""
    if win is None:
        return
    clamped = max(0.72, min(1.0, float(alpha)))
    try:
        if not win.winfo_exists():
            return
        cur_tk_alpha = 1.0
        try:
            # Reading "-alpha" is read-only in Tk 8.6 (unlike "-topmost") and keeps unmapped cache in sync
            cur_tk_alpha = float(win.attributes("-alpha"))
        except (tk.TclError, ValueError, TypeError):
            cur_tk_alpha = 1.0

        if clamped >= 0.995:
            if os.name == "nt":
                hwnd = _resolve_tk_toplevel_hwnd(win)
                u32 = facade_attr("_get_win32_user32", _get_win32_user32)() if hwnd else None
                has_layered = False
                if u32 is not None and hwnd:
                    try:
                        gwl_fn = getattr(u32, "GetWindowLongPtrW", None) or u32.GetWindowLongW
                        has_layered = bool(int(gwl_fn(wintypes.HWND(hwnd), _GWL_EXSTYLE)) & _WS_EX_LAYERED)
                    except Exception:
                        has_layered = False
                if has_layered or cur_tk_alpha < 0.995:
                    win.attributes("-alpha", 1.0)
                if has_layered:
                    _strip_win32_layered_style(win)
                is_unmapped = False
                try:
                    is_unmapped = (not bool(win.winfo_ismapped())) or (win.state() == "withdrawn")
                except tk.TclError:
                    is_unmapped = False
                if is_unmapped and (has_layered or cur_tk_alpha < 0.995):
                    # Tk 8.6 keeps WS_EX_LAYERED in wmPtr->exStyle and rebuilds a brand-new wrapper HWND
                    # on first Map/deiconify; strip once as soon as the mapped wrapper appears.
                    setattr(win, "_ag_strip_layered_on_map", True)
                    if not getattr(win, "_ag_strip_layered_map_bound", False):
                        setattr(win, "_ag_strip_layered_map_bound", True)

                        def _on_map_strip(ev: tk.Event, w: tk.Misc = win) -> None:
                            if getattr(ev, "widget", None) is not w:
                                return
                            if getattr(w, "_ag_strip_layered_on_map", False):
                                setattr(w, "_ag_strip_layered_on_map", False)
                                _strip_win32_layered_style(w)

                        win.bind("<Map>", _on_map_strip, add="+")
                else:
                    setattr(win, "_ag_strip_layered_on_map", False)
            else:
                win.attributes("-alpha", 1.0)
        else:
            if os.name == "nt":
                setattr(win, "_ag_strip_layered_on_map", False)
                hwnd = _resolve_tk_toplevel_hwnd(win)
                u32 = facade_attr("_get_win32_user32", _get_win32_user32)() if hwnd else None
                if u32 is not None and hwnd:
                    try:
                        gwl_fn = getattr(u32, "GetWindowLongPtrW", None) or u32.GetWindowLongW
                        swl_fn = getattr(u32, "SetWindowLongPtrW", None) or u32.SetWindowLongW
                        ex = int(gwl_fn(wintypes.HWND(hwnd), _GWL_EXSTYLE))
                        if not (ex & _WS_EX_LAYERED):
                            # Re-add WS_EX_LAYERED when previously stripped so Tk's cached exStyle never drops alpha
                            swl_fn(wintypes.HWND(hwnd), _GWL_EXSTYLE, ctypes.c_ssize_t(ex | _WS_EX_LAYERED))
                            a_byte = max(25, min(255, int(round(clamped * 255))))
                            u32.SetLayeredWindowAttributes(
                                wintypes.HWND(hwnd),
                                wintypes.COLORREF(0),
                                ctypes.c_ubyte(a_byte),
                                wintypes.DWORD(0x00000002),  # LWA_ALPHA
                            )
                    except Exception:
                        pass
            win.attributes("-alpha", clamped)
    except tk.TclError:
        pass
