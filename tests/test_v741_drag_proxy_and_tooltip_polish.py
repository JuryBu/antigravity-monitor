"""v7.4.1 regression tests: main bar 2-HWND opaque drag proxy (size-unlock & live title),
tooltip (0,0) anti-flash pool & topmost/theme/menu hygiene, WS_EX_LAYERED round-trip sync
(mapped & unmapped), and auxiliary modal withdraw->show anti-flash positioning."""

from __future__ import annotations

import ctypes
from ctypes import wintypes
import os
from pathlib import Path
import tempfile
import tkinter as tk
from types import SimpleNamespace
import unittest

from core.config_store import ConfigStore
from core.log_monitor import AntigravityMonitorEngine
from core.slot_manager import SlotInventorySnapshot
from ui.appearance_window import AppearanceStudioWindow
from ui.capsule_app import AntigravityCapsuleApp
from ui.detail_window import ConversationDetailWindow
from ui.drag_proxy import LightweightProxyDragger, resolve_root_hwnd
from ui.settings_window import MonitorSettingsWindow
from ui.slots_window import ConversationSlotsWindow
from ui.themes import THEMES
from ui.win32_topmost import (
    _WS_EX_LAYERED,
    _apply_win32_window_alpha,
    _is_win32_window_topmost,
)


def _count_tk_non_menu_descendants(widget: tk.Misc) -> int:
    total = 0
    stack = list(widget.winfo_children())
    while stack:
        w = stack.pop()
        if isinstance(w, (tk.Menu, tk.Toplevel)):
            continue
        total += 1
        stack.extend(w.winfo_children())
    return total


def _has_win32_layered(win: tk.Misc) -> bool:
    if os.name != "nt":
        return False
    hwnd = resolve_root_hwnd(win)
    if not hwnd:
        return False
    u32 = ctypes.windll.user32
    gwl = getattr(u32, "GetWindowLongPtrW", None) or u32.GetWindowLongW
    return bool(int(gwl(wintypes.HWND(hwnd), -20)) & _WS_EX_LAYERED)


def _get_win32_layered_alpha_byte(win: tk.Misc) -> int:
    if os.name != "nt":
        return -1
    hwnd = resolve_root_hwnd(win)
    if not hwnd:
        return -1
    u32 = ctypes.windll.user32
    a = ctypes.c_ubyte(0)
    fl = wintypes.DWORD(0)
    ok = bool(u32.GetLayeredWindowAttributes(wintypes.HWND(hwnd), None, ctypes.byref(a), ctypes.byref(fl)))
    return int(a.value) if ok else -1


def _count_win32_child_hwnds(win: tk.Misc) -> int:
    if os.name != "nt":
        return 0
    hwnd = resolve_root_hwnd(win)
    if not hwnd:
        return 0
    u32 = ctypes.windll.user32
    children = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def _cb(ch, _lp):
        children.append(int(ch))
        return True

    u32.EnumChildWindows(wintypes.HWND(hwnd), _cb, 0)
    return len(children)


class TestV741DragProxyAndTooltipPolish(unittest.TestCase):
    def test_main_bar_proxy_drag_unlocks_size_keeps_cache_title_and_18_hwnd_redline(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tdir = Path(tmp)
            store = ConfigStore(tdir / "config.json")
            store.save(store.load())
            eng = AntigravityMonitorEngine(config=store.load(), read_only=True)
            app = AntigravityCapsuleApp(app_root=tdir, config_store=store, engine=eng, enable_tray=False)
            try:
                app.root.update()
                self.assertIsInstance(app._dragger, LightweightProxyDragger)
                self.assertTrue(app._dragger._exact_bar_height)
                self.assertFalse(app._dragger._focus_on_restore)
                self.assertFalse(app._dragger._lock_size_on_restore)
                self.assertEqual(app._dragger._move_threshold, 4)
                self.assertEqual(_count_tk_non_menu_descendants(app.root), 21)
                if os.name == "nt":
                    self.assertEqual(_count_win32_child_hwnds(app.root), 18)

                # Proxy bar title must include status + cache hit rate + TPS (regression for _lbl_bar_cache typo)
                app._lbl_bar_status.configure(text="T0 健康")
                app._lbl_bar_cache_k.configure(text="缓存")
                app._lbl_bar_cache_v.configure(text="98.6%")
                app._lbl_bar_tps.configure(text="142 t/s")
                proxy_title = app._get_drag_proxy_title()
                self.assertIn("T0 健康", proxy_title)
                self.assertIn("98.6%", proxy_title)
                self.assertIn("142 t/s", proxy_title)

                # Pre-warm proxy offscreen without affecting root child count
                app._warm_up_main_drag_proxy()
                app.root.update()
                self.assertEqual(_count_tk_non_menu_descendants(app.root), 21)
                if os.name == "nt":
                    self.assertEqual(_count_win32_child_hwnds(app.root), 18)

                # Exercise full drag cycle via _on_drag_start -> _on_drag_move -> _on_drag_end
                app._on_drag_start(SimpleNamespace(x_root=200, y_root=20))
                app._on_drag_move(SimpleNamespace(x_root=240, y_root=28))
                app._on_drag_end(SimpleNamespace(x_root=240, y_root=28))
                app.root.update()
                base_w = app.root.winfo_width()

                # Also exercise Win32 proxy swap/restore and verify collapsed bar STILL grows dynamically (not locked!)
                if os.name == "nt":
                    w, h = app._get_collapsed_bar_size()
                    app._dragger._orig_size = (w, h)
                    app._dragger._win_origin_x = 240
                    app._dragger._win_origin_y = 8
                    phwnd = app._dragger._activate_proxy_at(240, 8)
                    app.root.update()
                    self.assertGreater(phwnd, 0)
                    self.assertTrue(app._dragger.proxy_active)
                    self.assertEqual(app.root.state(), "withdrawn")
                    pw = app._dragger._proxy_win
                    self.assertIsNotNone(pw)
                    self.assertFalse(_has_win32_layered(pw))
                    self.assertLessEqual(_count_win32_child_hwnds(pw), 2)
                    self.assertLessEqual(int(app._dragger._proxy_bar_h), 44)

                    # FocusOut on self.root while proxy_active must NOT prematurely kill drag
                    app._on_root_focus_out(SimpleNamespace(widget=app.root))
                    self.assertTrue(app._dragger.proxy_active)

                    # Restore without locking WxH
                    app._dragger._restore_real_window_from_proxy((260, 8), restore_visible=True)
                    app._on_dragger_ended(moved=True)
                    app.root.update()
                    self.assertFalse(app._dragger.proxy_active)
                    self.assertEqual(pw.state(), "withdrawn")
                    self.assertEqual(_count_win32_child_hwnds(app.root), 18)

                    # Now widen collapsed bar content dramatically: root MUST expand, never stay locked at old width
                    app._lbl_bar_acc.configure(text="long_account_label[U] G:95%/周88% 槽位危")
                    app.root.update()
                    self.assertGreaterEqual(app.root.winfo_width(), app.root.winfo_reqwidth() - 2)
                    self.assertGreater(app.root.winfo_width(), base_w)

                    # Expanded drag restore must align root width with details_win width
                    app.set_expanded(True)
                    app.root.update()
                    self.assertIsNotNone(app._details_win)
                    app._on_dragger_move_started()
                    app._dragger._orig_size = app._get_collapsed_bar_size()
                    app._dragger._activate_proxy_at(220, 20)
                    app._dragger._restore_real_window_from_proxy((240, 20), restore_visible=True)
                    app._on_dragger_ended(moved=True)
                    app.root.update()
                    self.assertLessEqual(abs(app.root.winfo_width() - app._details_win.winfo_width()), 2)
            finally:
                app.shutdown()

    def test_main_bar_drag_proxy_mirrors_live_colors_segments_and_hides_placeholder(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tdir = Path(tmp)
            store = ConfigStore(tdir / "config.json")
            cfg = store.load()
            cfg["theme"] = "obsidian_dark"
            store.save(cfg)
            eng = AntigravityMonitorEngine(config=store.load(), read_only=True)
            app = AntigravityCapsuleApp(app_root=tdir, config_store=store, engine=eng, enable_tray=False)
            try:
                t = app.theme
                app._dot_canvas.itemconfig(app._dot_oval, fill=t["orange"])
                app._lbl_bar_status.configure(text="留意预警", fg=t["orange"])
                app._lbl_bar_cache_k.configure(text=" 缓存 ", fg=t["text_secondary"])
                app._lbl_bar_cache_v.configure(text="97.7%", fg=t["green"])
                app._lbl_bar_tps.configure(text="116 t/s", fg=t["cyan"])
                app._lbl_bar_fresh.configure(text="保鲜 失效", fg=t["orange"])
                app._lbl_bar_acc.configure(text="demo***1[U] G:52%/周32%", fg=t["text_secondary"])
                app._lbl_bar_steps.configure(text="7170/1200", fg=t["red"])
                app.root.update()

                # Draw proxy directly via _draw_proxy_bar (works identically on all platforms and Win32 handoff)
                app._dragger._ensure_proxy_window()
                w, h = app._get_collapsed_bar_size()
                app._dragger._draw_proxy_bar(w, h)
                cv = app._dragger._proxy_canvas
                self.assertIsNotNone(cv)

                items = cv.find_all()
                rect_items = [i for i in items if cv.type(i) == "rectangle"]
                oval_items = [i for i in items if cv.type(i) == "oval"]
                text_items = [i for i in items if cv.type(i) == "text"]

                self.assertGreaterEqual(len(rect_items), 1)
                self.assertEqual(cv.itemcget(rect_items[0], "fill").lower(), t["panel_bg"].lower())
                self.assertEqual(cv.itemcget(rect_items[0], "outline").lower(), t["border"].lower())

                self.assertEqual(len(oval_items), 1)
                self.assertEqual(cv.itemcget(oval_items[0], "fill").lower(), t["orange"].lower())

                rendered = {cv.itemcget(i, "text"): cv.itemcget(i, "fill").lower() for i in text_items}
                self.assertNotIn("拖动定位", rendered)
                expected_colors = {
                    "留意预警": t["orange"].lower(),
                    " 缓存 ": t["text_secondary"].lower(),
                    "97.7%": t["green"].lower(),
                    "116 t/s": t["cyan"].lower(),
                    "保鲜 失效": t["orange"].lower(),
                    "demo***1[U] G:52%/周32%": t["text_secondary"].lower(),
                    "7170/1200": t["red"].lower(),
                    "▾": t["text_secondary"].lower(),
                    "—": t["text_secondary"].lower(),
                }
                for text_val, col in expected_colors.items():
                    self.assertIn(text_val, rendered, f"Missing live bar segment {text_val!r} on drag proxy")
                    self.assertEqual(rendered[text_val], col, f"Color mismatch on proxy segment {text_val!r}")

                # Hiding optional segments must immediately hide them on the drag proxy too
                app.config["bar_show_tps"] = False
                app.config["bar_show_steps"] = False
                app._apply_collapsed_bar_visibility()
                app.root.update()
                w2, h2 = app._get_collapsed_bar_size()
                app._dragger._draw_proxy_bar(w2, h2)
                rendered_hidden = {cv.itemcget(i, "text") for i in cv.find_all() if cv.type(i) == "text"}
                self.assertNotIn("116 t/s", rendered_hidden)
                self.assertNotIn("7170/1200", rendered_hidden)
                self.assertIn("97.7%", rendered_hidden)

                # Switching to a real light theme must repaint proxy with matching light panel_bg & border
                app.set_theme("nordic_frost")
                app.root.update()
                lt = app.theme
                self.assertEqual(lt.get("tone"), "light")
                w3, h3 = app._get_collapsed_bar_size()
                app._dragger._draw_proxy_bar(w3, h3)
                l_rects = [i for i in cv.find_all() if cv.type(i) == "rectangle"]
                self.assertGreaterEqual(len(l_rects), 1)
                self.assertEqual(cv.itemcget(l_rects[0], "fill").lower(), lt["panel_bg"].lower())
                self.assertEqual(cv.itemcget(l_rects[0], "outline").lower(), lt["border"].lower())
                self.assertNotEqual(lt["panel_bg"].lower(), t["panel_bg"].lower())

                # Live Win32 swap keeps <=2 child HWNDs, zero WS_EX_LAYERED, and 18-HWND root redline
                if os.name == "nt":
                    app._dragger._orig_size = (w3, h3)
                    phwnd = app._dragger._activate_proxy_at(220, 20)
                    app.root.update()
                    self.assertGreater(phwnd, 0)
                    pw = app._dragger._proxy_win
                    self.assertIsNotNone(pw)
                    self.assertFalse(_has_win32_layered(pw))
                    self.assertLessEqual(_count_win32_child_hwnds(pw), 2)
                    app._dragger._restore_real_window_from_proxy((240, 20), restore_visible=True)
                    app._on_dragger_ended(moved=True)
                    app.root.update()
                    self.assertEqual(_count_win32_child_hwnds(app.root), 18)
            finally:
                app.shutdown()

    def test_main_bar_direct_chase_moves_continuously_from_frame_one_zero_freeze(self) -> None:
        if os.name != "nt":
            self.skipTest("Windows-only Win32 direct-chase continuous drag trajectory test")
        import time
        import ui.drag_proxy as dp

        with tempfile.TemporaryDirectory() as tmp:
            tdir = Path(tmp)
            store = ConfigStore(tdir / "config.json")
            cfg = store.load()
            cfg["theme"] = "obsidian_dark"
            cfg["window_alpha"] = 0.95
            store.save(cfg)
            eng = AntigravityMonitorEngine(config=store.load(), read_only=True)
            app = AntigravityCapsuleApp(app_root=tdir, config_store=store, engine=eng, enable_tray=False)
            orig_pressed = dp._is_primary_button_pressed
            try:
                app.root.geometry("+220+20")
                for _ in range(4):
                    app.root.update()
                self.assertTrue(app._dragger._prefer_direct_chase)

                cur_pos = [320, 35]
                btn_down = [True]
                dp._is_primary_button_pressed = lambda _u: btn_down[0]
                app._dragger._read_win32_cursor = lambda _u: tuple(cur_pos)  # type: ignore[method-assign]

                app._on_drag_start(SimpleNamespace(x_root=320, y_root=35))
                self.assertTrue(app._dragger.use_win32_cursor)

                # Cross threshold -> must IMMEDIATELY enter direct chase (ZERO 220ms SC_MOVE stall!)
                cur_pos[:] = [320, 42]
                app._on_drag_move(SimpleNamespace(x_root=320, y_root=42))
                self.assertTrue(app._dragger.proxy_active)
                self.assertFalse(app._dragger.native_drag_active)
                self.assertTrue(app._dragger._fallback_chasing)
                ph = app._dragger._proxy_hwnd
                self.assertGreater(ph, 0)

                u32 = ctypes.windll.user32
                distinct_positions = set()
                early_moved = False
                t0 = time.perf_counter()
                for step in range(1, 21):
                    cur_pos[:] = [320 + step * 4, 42 + step * 12]
                    app.root.update()
                    time.sleep(0.01)
                    app.root.update()
                    r = wintypes.RECT()
                    u32.GetWindowRect(wintypes.HWND(ph), ctypes.byref(r))
                    distinct_positions.add((int(r.left), int(r.top)))
                    if (time.perf_counter() - t0) <= 0.06 and int(r.top) >= 50:
                        early_moved = True

                # Must move within first 60ms (proving zero 220ms freeze) and visit many intermediate positions
                self.assertTrue(early_moved, "Drag proxy stalled in first 60ms instead of moving immediately!")
                self.assertGreaterEqual(len(distinct_positions), 10, f"Too few live drag steps: {distinct_positions}")

                # Release mouse button -> must restore real root at final chased position and release hi-res timer
                btn_down[0] = False
                for _ in range(6):
                    app.root.update()
                    time.sleep(0.01)
                self.assertFalse(app._dragger.active)
                self.assertFalse(app._dragger.proxy_active)
                self.assertFalse(app._dragger._hi_res_timer_active)
                self.assertEqual(app.root.state(), "normal")
                self.assertGreater(app.root.winfo_y(), 200)
                self.assertEqual(_count_win32_child_hwnds(app.root), 18)
            finally:
                dp._is_primary_button_pressed = orig_pressed
                app.shutdown()

    def test_tooltip_pool_anti_flash_shrink_topmost_theme_and_interruption_hygiene(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tdir = Path(tmp)
            store = ConfigStore(tdir / "config.json")
            cfg = store.load()
            cfg["topmost"] = False
            store.save(cfg)
            eng = AntigravityMonitorEngine(config=store.load(), read_only=True)
            app = AntigravityCapsuleApp(app_root=tdir, config_store=store, engine=eng, enable_tray=False)
            try:
                app.root.update()
                # Pre-create pool and instrument deiconify to prove geometry is placed BEFORE deiconify (zero (0,0) flash)
                pool = app._ensure_tooltip_pool()
                self.assertIsNotNone(pool)
                win = pool[0]
                self.assertEqual(win.state(), "withdrawn")
                pre_deiconify_records = []
                orig_deiconify = win.deiconify

                def _spy_deiconify():
                    pre_deiconify_records.append((win.state(), win.geometry()))
                    return orig_deiconify()

                win.deiconify = _spy_deiconify  # type: ignore[method-assign]

                big_table = "\n".join(f"行 {i:02d} | 500.0K | 缓存 99.1% | 140 t/s" for i in range(12))
                app._show_text_tooltip(big_table, SimpleNamespace(x_root=320, y_root=220))
                app.root.update()
                self.assertIs(app._tooltip_win, win)
                self.assertEqual(len(pre_deiconify_records), 1)
                self.assertEqual(pre_deiconify_records[0][0], "withdrawn")
                self.assertNotIn("+0+0", pre_deiconify_records[0][1])
                big_w, big_h = win.winfo_width(), win.winfo_height()
                if os.name == "nt":
                    self.assertFalse(_has_win32_layered(win))
                    # Must respect topmost=False (never force WS_EX_TOPMOST when user disabled topmost)
                    self.assertFalse(_is_win32_window_topmost(resolve_root_hwnd(win)))

                # Reuse same pool for short text -> must shrink cleanly without retaining stale big dimensions
                app._show_text_tooltip("OK", SimpleNamespace(x_root=420, y_root=260))
                app.root.update()
                self.assertIs(app._tooltip_win, win)
                self.assertLess(win.winfo_width(), big_w // 2)
                self.assertLess(win.winfo_height(), big_h // 2)

                # Theme switch while visible hides stale-colored tooltip
                app._apply_theme_colors()
                self.assertIsNone(app._tooltip_win)
                self.assertEqual(win.state(), "withdrawn")

                # Re-show then verify aux drag / expand / empty text all dismiss active tooltip
                app._show_text_tooltip("可见提示", SimpleNamespace(x_root=300, y_root=200))
                self.assertIsNotNone(app._tooltip_win)
                app._on_aux_window_drag_state(True)
                self.assertIsNone(app._tooltip_win)
                self.assertEqual(win.state(), "withdrawn")
                app._on_aux_window_drag_state(False)

                app._show_text_tooltip("可见提示2", SimpleNamespace(x_root=300, y_root=200))
                self.assertIsNotNone(app._tooltip_win)
                app._show_text_tooltip("", SimpleNamespace(x_root=300, y_root=200))
                self.assertIsNone(app._tooltip_win)
                self.assertEqual(win.state(), "withdrawn")
            finally:
                app.shutdown()
                self.assertIsNone(app._tooltip_pool_win)

    def test_win32_alpha_round_trip_and_unmapped_withdrawn_window_sync(self) -> None:
        if os.name != "nt":
            self.skipTest("Windows-only Win32 WS_EX_LAYERED round-trip check")
        root = tk.Tk()
        try:
            root.overrideredirect(True)
            root.geometry("300x30+200+80")
            root.update()
            # 1. Mapped window full round-trip: opaque -> 0.92 -> 1.0 -> 0.85 -> 1.0
            self.assertFalse(_has_win32_layered(root))
            _apply_win32_window_alpha(root, 0.92)
            root.update()
            self.assertTrue(_has_win32_layered(root))

            _apply_win32_window_alpha(root, 1.0)
            root.update()
            self.assertFalse(_has_win32_layered(root))
            self.assertAlmostEqual(float(root.attributes("-alpha")), 1.0, places=2)

            # Re-applying semi-transparency after strip MUST re-add WS_EX_LAYERED and real byte alpha
            _apply_win32_window_alpha(root, 0.85)
            root.update()
            self.assertTrue(_has_win32_layered(root))
            self.assertAlmostEqual(float(root.attributes("-alpha")), 0.85, places=2)
            a_byte = _get_win32_layered_alpha_byte(root)
            self.assertTrue(210 <= a_byte <= 224, f"Expected ~217 byte alpha, got {a_byte}")

            _apply_win32_window_alpha(root, 1.0)
            root.update()
            self.assertFalse(_has_win32_layered(root))
            self.assertAlmostEqual(float(root.attributes("-alpha")), 1.0, places=2)

            # 2. Unmapped (withdrawn) Toplevel: 0.80 -> 1.0 -> deiconify MUST land fully opaque & unlayered
            tw = tk.Toplevel(root)
            tw.withdraw()
            tw.overrideredirect(True)
            tw.geometry("240x120+240+140")
            _apply_win32_window_alpha(tw, 0.80)
            _apply_win32_window_alpha(tw, 1.0)
            tw.deiconify()
            tw.update()
            self.assertAlmostEqual(float(tw.attributes("-alpha")), 1.0, places=2)
            self.assertFalse(_has_win32_layered(tw))
            tw.destroy()
        finally:
            root.destroy()

    def test_auxiliary_modals_start_withdrawn_and_never_land_at_origin_on_first_show(self) -> None:
        root = tk.Tk()
        root.overrideredirect(True)
        root.geometry("500x30+420+80")
        root.update()
        try:
            cfg = {"theme": "midnight_blue", "topmost": True, "window_alpha": 1.0}
            sw = MonitorSettingsWindow(
                parent=root,
                theme=THEMES["midnight_blue"],
                get_config=lambda: dict(cfg),
                on_save_patch=lambda p: dict(cfg, **p),
            )
            aw = AppearanceStudioWindow(
                parent=root,
                theme=THEMES["midnight_blue"],
                get_config=lambda: dict(cfg),
                on_save_patch=lambda p: dict(cfg, **p),
            )
            dw = ConversationDetailWindow(
                parent=root,
                theme=THEMES["midnight_blue"],
                load_report=lambda _cid: None,
                on_toggle_pin=lambda _cid: None,
                is_pinned_fn=lambda _cid: False,
                async_load=False,
            )
            slw = ConversationSlotsWindow(
                parent=root,
                theme=THEMES["midnight_blue"],
                load_inventory=lambda: SlotInventorySnapshot(
                    observed_at=1.0,
                    cap=0,
                    total_db=0,
                    remaining_slots=0,
                    main_count=0,
                    protected_sub_count=0,
                    cleanable_sub_count=0,
                    cleanable_30m_count=0,
                    unknown_count=0,
                    pinned_floor_count=0,
                    cleanable_bytes=0,
                    status="ok",
                    main_at_risk=False,
                    risk_message="",
                    items=[],
                ),
                on_clean_now=lambda _cb: None,
                is_auto_clean_enabled=lambda: False,
                on_toggle_auto_clean=lambda: None,
                get_protect_age_min=lambda: 120,
                get_clean_mode=lambda: "recycle",
                async_refresh=False,
            )
            try:
                for name, win in (("settings", sw.win), ("appearance", aw.win), ("detail", dw.win), ("slots", slw.win)):
                    self.assertEqual(win.state(), "withdrawn", f"{name} modal must start withdrawn")

                # Even with place_near_parent=False on first withdrawn show, modals must NOT land at (0, 0)
                sw.show(place_near_parent=False)
                aw.show(place_near_parent=False)
                slw.show(place_near_parent=False)
                dw.show_conversation("conv-anti-origin", place_near_parent=False)
                root.update()

                for name, win in (("settings", sw.win), ("appearance", aw.win), ("detail", dw.win), ("slots", slw.win)):
                    self.assertNotEqual(win.state(), "withdrawn", f"{name} should be visible after show()")
                    self.assertGreater(win.winfo_width(), 200, f"{name} width collapsed")
                    self.assertGreater(win.winfo_height(), 200, f"{name} height collapsed")
                    self.assertFalse(
                        win.winfo_x() == 0 and win.winfo_y() == 0,
                        f"{name} landed at (0, 0) instead of anchored placement!",
                    )
            finally:
                for obj in (sw, aw, dw, slw):
                    obj.close()
        finally:
            root.destroy()


if __name__ == "__main__":
    unittest.main()
