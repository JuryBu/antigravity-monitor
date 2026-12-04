"""v7.4.0 regression tests: modular architecture slimming, multi-theme WCAG harmonizer, wallpaper engine, and Appearance Studio."""

from __future__ import annotations

import ast
import json
import os
import tempfile
import tkinter as tk
import unittest
from pathlib import Path
from typing import Any, Dict, List

from PIL import Image

from core.config_store import (
    ConfigStore,
    DEFAULT_CONFIG,
    export_appearance_preset,
    parse_appearance_preset,
    sanitize_config,
)
from core.log_monitor import AntigravityMonitorEngine, MonitorSnapshot
from core.slot_manager import SlotInventorySnapshot
from ui.appearance_window import AppearanceStudioWindow
from ui.capsule_app import AntigravityCapsuleApp
from ui.themes import (
    THEMES,
    THEME_ORDER,
    contrast_ratio,
    get_next_theme_name,
    get_theme,
    is_light_theme,
    resolve_effective_theme,
)
from ui.wallpaper import (
    WALLPAPER_MODES,
    WALLPAPER_PRESETS,
    WallpaperManager,
    is_safe_wallpaper_path,
)

REPO_ROOT = Path(__file__).resolve().parent.parent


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


class TestV740ModularArchitecture(unittest.TestCase):
    def test_facade_slimming_and_zero_reverse_dependency(self) -> None:
        lm_lines = len((REPO_ROOT / "core" / "log_monitor.py").read_text(encoding="utf-8").splitlines())
        ca_lines = len((REPO_ROOT / "ui" / "capsule_app.py").read_text(encoding="utf-8").splitlines())
        self.assertLessEqual(lm_lines, 400, f"core/log_monitor.py facade too large: {lm_lines}")
        self.assertLessEqual(ca_lines, 320, f"ui/capsule_app.py facade too large: {ca_lines}")

        # Verify expected sub-packages exist
        for rel in (
            "core/monitor/constants.py",
            "core/monitor/models.py",
            "core/monitor/formatting.py",
            "core/monitor/step_classifier.py",
            "core/monitor/log_tailer.py",
            "core/monitor/serializers.py",
            "core/monitor/engine_transcripts.py",
            "core/monitor/engine_quota.py",
            "core/monitor/engine_diagnostics.py",
            "core/monitor/engine_poll.py",
            "ui/win32_topmost.py",
            "ui/capsule/formatters.py",
            "ui/capsule/builder.py",
            "ui/capsule/actions.py",
            "ui/capsule/tooltips.py",
            "ui/capsule/rendering.py",
            "ui/wallpaper.py",
            "ui/appearance_window.py",
        ):
            self.assertTrue((REPO_ROOT / rel).is_file(), f"Missing modular file: {rel}")

        # Sub-windows must NEVER reverse-import ui.capsule_app
        for subwin in ("ui/appearance_window.py", "ui/settings_window.py", "ui/wallpaper.py", "ui/themes.py"):
            tree = ast.parse((REPO_ROOT / subwin).read_text(encoding="utf-8"))
            for node in ast.walk(tree):
                if isinstance(node, ast.ImportFrom) and node.module and "capsule_app" in node.module:
                    self.fail(f"{subwin} reverse-imports {node.module}")
                if isinstance(node, ast.Import):
                    for alias in node.names:
                        if "capsule_app" in alias.name:
                            self.fail(f"{subwin} reverse-imports {alias.name}")


class TestV740ThemesAndConfig(unittest.TestCase):
    def test_eight_curated_themes_wcag_accent_and_identity(self) -> None:
        self.assertEqual(len(THEME_ORDER), 8)
        required_keys = set(THEMES["midnight_blue"].keys())
        for tkey in THEME_ORDER:
            pal = THEMES[tkey]
            self.assertTrue(required_keys.issubset(set(pal.keys())), f"Theme {tkey} missing palette keys")
            # Primary text must maintain strong readability against card_bg
            self.assertGreaterEqual(contrast_ratio(pal["text_primary"], pal["card_bg"]), 7.0, tkey)

        self.assertTrue(is_light_theme(THEMES["nordic_frost"]))
        self.assertTrue(is_light_theme(THEMES["peach_blossom"]))
        self.assertFalse(is_light_theme(THEMES["midnight_blue"]))
        self.assertIs(get_theme("midnight_blue"), THEMES["midnight_blue"])
        self.assertEqual(get_next_theme_name("midnight_blue"), "obsidian_dark")
        self.assertEqual(get_next_theme_name(THEME_ORDER[-1]), THEME_ORDER[0])

        # Hostile low-contrast accents must be automatically corrected for readability
        dark_eff = resolve_effective_theme("midnight_blue", accent_color="#0D1117", border_style="accent")
        self.assertGreaterEqual(contrast_ratio(dark_eff["cyan"], dark_eff["card_bg"]), 4.2)
        light_eff = resolve_effective_theme("peach_blossom", accent_color="#FFFDF8", wallpaper_tint="#F48FB1")
        self.assertGreaterEqual(contrast_ratio(light_eff["cyan"], light_eff["card_bg"]), 4.2)
        # Base theme dict remains pristine
        self.assertEqual(THEMES["midnight_blue"]["cyan"], "#60D5FA")

    def test_appearance_config_sanitize_and_preset_privacy(self) -> None:
        dirty = {
            "theme": "sakura_dusk",
            "accent_color": "f48fb1",
            "wallpaper_source": "file",
            "wallpaper_path": r"C:\Users\secret_user\Pictures\my_waifu.png",
            "wallpaper_mode": "showcase",
            "wallpaper_blur": 99,
            "wallpaper_dim": 5,
            "wallpaper_anchor": "top",
            "border_style": "accent",
            "ui_density": "relaxed",
            "custom_subtitle": "夏空\n晴朗   写码中" + "x" * 40,
            "bar_show_tps": False,
            "bar_show_steps": False,
            "slot_clean_mode": "delete",
            "slot_archive_dir": r"C:\private\archive",
        }
        clean = sanitize_config(dirty)
        self.assertEqual(clean["theme"], "sakura_dusk")
        self.assertEqual(clean["accent_color"], "#F48FB1")
        self.assertEqual(clean["wallpaper_blur"], 16)
        self.assertEqual(clean["wallpaper_dim"], 15)
        self.assertLessEqual(len(clean["custom_subtitle"]), 28)
        self.assertNotIn("\n", clean["custom_subtitle"])

        # Portable preset export strips private local machine path and falls back source to preset
        exported = export_appearance_preset(clean)
        self.assertEqual(exported["preset_schema"], "antigravity-monitor-appearance-v1")
        self.assertNotIn("wallpaper_path", exported)
        self.assertEqual(exported["wallpaper_source"], "preset")
        self.assertNotIn("slot_clean_mode", exported)
        self.assertNotIn("slot_archive_dir", exported)

        # Importing untrusted preset ignores non-appearance keys
        untrusted = dict(exported)
        untrusted["slot_clean_mode"] = "delete"
        untrusted["topmost"] = False
        untrusted["slot_auto_clean_enabled"] = True
        parsed = parse_appearance_preset(untrusted)
        self.assertEqual(parsed["theme"], "sakura_dusk")
        self.assertEqual(parsed["bar_show_tps"], False)
        self.assertNotIn("slot_clean_mode", parsed)
        self.assertNotIn("topmost", parsed)
        self.assertNotIn("slot_auto_clean_enabled", parsed)


class TestV740WallpaperEngine(unittest.TestCase):
    def test_security_guards_procedural_presets_and_local_image(self) -> None:
        # Hostile paths MUST fail validation cleanly
        for bad_path in (
            "",
            r"\\192.168.1.1\share\wall.png",
            "//evil-host/share/wall.png",
            r"\\.\PhysicalDrive0",
            "CON.png",
            "bad\x00path.png",
            str(REPO_ROOT / "main.py"),
            str(REPO_ROOT / "nonexistent_wall_12345.png"),
        ):
            ok, err = is_safe_wallpaper_path(bad_path)
            self.assertFalse(ok, f"Expected reject for {bad_path!r}")
            self.assertTrue(bool(err))

        mgr = WallpaperManager()
        try:
            # All 4 procedural presets x 3 modes render valid RGB images at exact requested size
            for preset_key, _lbl, _hex in WALLPAPER_PRESETS:
                for mode_key, _mlbl in WALLPAPER_MODES:
                    im = mgr.render_pil_image(
                        source="preset",
                        preset=preset_key,
                        file_path="",
                        mode=mode_key,
                        width=420,
                        height=180,
                        blur_radius=4,
                        dim_pct=50,
                        anchor="top",
                        theme=THEMES["peach_blossom"],
                    )
                    self.assertIsNotNone(im)
                    self.assertEqual(im.size, (420, 180))
                    self.assertEqual(im.mode, "RGB")

            # Real local PNG wallpaper + dominant accent extraction + corrupt image graceful fallback
            with tempfile.TemporaryDirectory() as td:
                wp = Path(td) / "sample_sky.png"
                img = Image.new("RGB", (640, 360), (74, 168, 232))
                img.save(wp, format="PNG")
                ok, err = is_safe_wallpaper_path(str(wp))
                self.assertTrue(ok, err)
                acc = mgr.extract_accent("file", "summer_sky", str(wp))
                self.assertTrue(acc.startswith("#") and len(acc) == 7, acc)
                out = mgr.render_pil_image(
                    source="file",
                    preset="summer_sky",
                    file_path=str(wp),
                    mode="banner",
                    width=500,
                    height=110,
                    blur_radius=2,
                    dim_pct=45,
                    anchor="top",
                    theme=THEMES["midnight_blue"],
                )
                self.assertIsNotNone(out)
                self.assertEqual(out.size, (500, 110))

                corrupt = Path(td) / "corrupt.png"
                corrupt.write_bytes(b"not a valid png payload")
                bad_out = mgr.render_pil_image(
                    source="file",
                    preset="summer_sky",
                    file_path=str(corrupt),
                    mode="backdrop",
                    width=300,
                    height=200,
                    blur_radius=4,
                    dim_pct=50,
                    anchor="center",
                    theme=THEMES["midnight_blue"],
                )
                self.assertIsNone(bad_out)
                self.assertTrue(bool(mgr.last_error))
        finally:
            mgr.clear()


class TestV740CapsulePersonalizationUI(unittest.TestCase):
    def test_wallpaper_modes_bar_toggles_18_hwnd_redline_and_studio_rollback(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cfg_store = ConfigStore(root / "config.json")
            engine = AntigravityMonitorEngine(
                paths={
                    "brain_dir": root / "brain",
                    "conversations_dir": root / "conversations",
                    "ls_log_path": root / "ls.log",
                    "daemon_dir": root / "daemon",
                    "cockpit_quota_db": root / "cockpit.sqlite",
                    "ledger_path": root / "ledger.json",
                },
                read_only=True,
            )
            app = AntigravityCapsuleApp(
                app_root=REPO_ROOT,
                config_store=cfg_store,
                engine=engine,
                enable_tray=False,
                start_minimized_override=False,
            )
            try:
                app.root.update_idletasks()
                base_tk_count = _count_tk_non_menu_descendants(app.root)
                self.assertEqual(base_tk_count, 21)

                # Expand and exercise all 3 wallpaper modes + light theme + custom accent + subtitle + density
                app.set_expanded(True)
                app.root.update_idletasks()

                for mode in ("banner", "showcase", "backdrop"):
                    app.apply_appearance_patch(
                        {
                            "theme": "peach_blossom" if mode == "banner" else "sakura_dusk",
                            "accent_color": "#E66B9C",
                            "wallpaper_source": "preset",
                            "wallpaper_preset": "summer_sky" if mode == "banner" else "sakura_wash",
                            "wallpaper_mode": mode,
                            "wallpaper_blur": 4,
                            "wallpaper_dim": 48,
                            "border_style": "accent",
                            "ui_density": "relaxed" if mode == "showcase" else "compact",
                            "custom_subtitle": "夏空晴朗 · 监控护航",
                            "bar_show_tps": False,
                            "bar_show_freshness": True,
                            "bar_show_account": False,
                            "bar_show_steps": False,
                        }
                    )
                    app.root.update_idletasks()
                    # Even with all optional segments toggled & wallpaper active, self.root stays strictly 21 Tk descendants (18 HWNDs)!
                    self.assertEqual(_count_tk_non_menu_descendants(app.root), 21)

                # Trigger slot warning badge while bar_show_steps is OFF -> must NOT raise TclError!
                snap = engine.poll()
                snap.slot_inventory = SlotInventorySnapshot(
                    observed_at=1796390000.0,
                    cap=500,
                    total_db=460,
                    remaining_slots=40,
                    main_count=50,
                    protected_sub_count=110,
                    cleanable_sub_count=300,
                    cleanable_bytes=1024 * 1024,
                    cleanable_30m_count=300,
                    cleanable_30m_bytes=1024 * 1024,
                    unknown_count=0,
                    pinned_floor_count=40,
                    protect_age_min=120,
                    status="warn",
                    main_at_risk=False,
                    total_bytes=2 * 1024 * 1024,
                )
                app.render_snapshot(snap)
                app.root.update_idletasks()
                self.assertTrue(bool(app._lbl_bar_slots.winfo_manager()))

                # Open AppearanceStudioWindow -> live preview change -> close without saving -> full rollback!
                saved_before = dict(app.config)
                app.open_appearance_window()
                studio = app._appearance_win
                self.assertIsNotNone(studio)
                assert studio is not None
                studio._select_theme("amber_espresso")
                studio._select_wp_source("none")
                studio._var_alpha_pct.set(78)
                studio._on_slider_changed("78")
                studio._emit_live_preview()
                app.root.update_idletasks()
                self.assertEqual(app._active_appearance_config()["theme"], "amber_espresso")
                self.assertAlmostEqual(float(app.root.attributes("-alpha")), 0.78, places=2)

                # Cancel / close must roll back theme, wallpaper, and alpha cleanly
                studio.close()
                app.root.update_idletasks()
                self.assertIsNone(app._appearance_win)
                self.assertIsNone(app._appearance_preview_override)
                self.assertEqual(app.config["theme"], saved_before["theme"])
                self.assertAlmostEqual(float(app.root.attributes("-alpha")), float(saved_before["window_alpha"]), places=2)

                # Reopen and commit a save -> persists atomically
                app.open_appearance_window()
                studio2 = app._appearance_win
                assert studio2 is not None
                studio2._select_theme("emerald_mist")
                studio2._select_wp_preset("starlight_aurora")
                studio2._handle_save()
                app.root.update_idletasks()
                self.assertEqual(cfg_store.load()["theme"], "emerald_mist")
                self.assertEqual(cfg_store.load()["wallpaper_preset"], "starlight_aurora")
                self.assertEqual(_count_tk_non_menu_descendants(app.root), 21)

                # Dual-review regressions:
                # 1) showcase mode with missing local file must NOT enter infinite redraw loop
                redraw_calls = 0
                orig_redraw = app._redraw_expanded_wallpaper

                def _counted_redraw() -> None:
                    nonlocal redraw_calls
                    redraw_calls += 1
                    orig_redraw()

                app._redraw_expanded_wallpaper = _counted_redraw  # type: ignore[method-assign]
                app.apply_appearance_patch(
                    {
                        "wallpaper_source": "file",
                        "wallpaper_path": str(root / "missing_file_xyz.png"),
                        "wallpaper_mode": "showcase",
                    }
                )
                for _ in range(6):
                    app.root.update()
                self.assertLessEqual(redraw_calls, 3)

                # 2) Settings + Appearance Studio co-existence: saving Studio syncs open Settings form
                app.open_settings_window()
                app.open_appearance_window()
                studio3 = app._appearance_win
                assert studio3 is not None
                studio3._select_theme("peach_blossom")
                studio3._var_alpha_pct.set(86)
                studio3._select_wp_source("none")
                studio3._handle_save()
                app.root.update_idletasks()
                # Now saving Settings (changing poll interval) must NOT clobber peach_blossom / 0.86!
                sw = app._settings_win
                assert sw is not None
                sw._var_poll_sec.set("3.0")
                sw._handle_save()
                app.root.update_idletasks()
                final_cfg = cfg_store.load()
                self.assertEqual(final_cfg["theme"], "peach_blossom")
                self.assertAlmostEqual(float(final_cfg["window_alpha"]), 0.86, places=2)
                self.assertEqual(int(final_cfg["poll_interval_ms"]), 3000)
            finally:
                app.shutdown()

    def test_dual_review_security_wcag_and_zero_cycle_imports(self) -> None:
        import subprocess, sys
        from ui.capsule.formatters import compute_steps_color

        # 1) Standalone import of ui.win32_topmost MUST succeed with zero circular import
        proc = subprocess.run(
            [sys.executable, "-c", "import ui.win32_topmost; assert hasattr(ui.win32_topmost, '_HWND_TOPMOST')"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)

        # 2) Multi-dot reserved device names & external wallpaper_path in presets MUST be rejected/stripped
        ok_con, _ = is_safe_wallpaper_path("CON.foo.png")
        self.assertFalse(ok_con)
        parsed = parse_appearance_preset(
            {"theme": "peach_blossom", "wallpaper_source": "file", "wallpaper_path": r"\\evil\share\x.png"}
        )
        self.assertNotIn("wallpaper_path", parsed)
        self.assertEqual(parsed["wallpaper_source"], "preset")

        # 3) DecompressionBomb >40M pixels MUST be rejected before full decode
        with tempfile.TemporaryDirectory() as td:
            bomb = Path(td) / "bomb.png"
            # Minimal valid PNG header claiming 9000x9000 (81M pixels > 40M cap)
            Image.new("1", (9000, 9000), 0).save(bomb, format="PNG")
            mgr = WallpaperManager()
            try:
                out = mgr.render_pil_image(
                    source="file",
                    preset="summer_sky",
                    file_path=str(bomb),
                    mode="banner",
                    width=400,
                    height=100,
                    blur_radius=0,
                    dim_pct=40,
                    anchor="top",
                    theme=THEMES["midnight_blue"],
                )
                self.assertIsNone(out)
                self.assertIn("分辨率过高", mgr.last_error)
            finally:
                mgr.clear()

        # 4) All 8 themes text_muted and tinted cyan/btn_active meet strong readability + light steps gradient readable
        for tkey in THEME_ORDER:
            pal = THEMES[tkey]
            self.assertGreaterEqual(contrast_ratio(pal["text_muted"], pal["card_bg"]), 4.5, f"{tkey} text_muted")
            eff = resolve_effective_theme(tkey, wallpaper_tint="#5BA8E6", border_style="accent")
            self.assertGreaterEqual(contrast_ratio(eff["cyan"], eff["btn_active"]), 4.4, f"{tkey} cyan/btn_active")
            self.assertGreaterEqual(contrast_ratio(eff["cyan"], eff["card_bg"]), 4.4, f"{tkey} cyan/card_bg")

        light_step_mid = compute_steps_color(
            1000, 960, 1200, THEMES["peach_blossom"]["green"], THEMES["peach_blossom"]["red"], light_theme=True
        )
        self.assertGreaterEqual(contrast_ratio(light_step_mid, THEMES["peach_blossom"]["card_bg"]), 4.5)



if __name__ == "__main__":
    unittest.main()
