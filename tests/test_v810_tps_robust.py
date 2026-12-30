"""v8.1.0: robust 10-step average speed, cacheable hit average, Helium family and freshness display helpers.

Shares tests/fixtures/tps_robust_golden.json with the Rust test
`formatting::tests::robust_tps_matches_shared_golden_vectors` so both ends stay 1:1.
"""

from __future__ import annotations

import json
import unittest
from pathlib import Path
from types import SimpleNamespace

from core.monitor.formatting import (
    _is_light_immune_model,
    classify_speed_model_family,
    compute_cacheable_hit_avg,
    compute_robust_avg_tps,
    compute_scope_avg_tps,
    format_freshness_bar_value,
    format_freshness_card_header,
    format_freshness_card_main,
    format_freshness_survival_line,
    format_model_name,
    format_model_short,
    format_thousands,
    format_window_short,
    is_step_discount_light_model,
    normalize_model_compare_key,
    resolve_model_freshness_window_sec,
    resolve_model_speed_thresholds,
)

_GOLDEN = Path(__file__).resolve().parent / "fixtures" / "tps_robust_golden.json"


class RobustTpsGoldenTests(unittest.TestCase):
    def test_shared_golden_vectors(self) -> None:
        data = json.loads(_GOLDEN.read_text(encoding="utf-8"))
        cases = data["cases"]
        self.assertGreaterEqual(len(cases), 10)
        for case in cases:
            with self.subTest(case=case["name"]):
                samples = [(s["tps"], s["streaming_sec"], s["output_tokens"]) for s in case["samples"]]
                fam_max = case.get("family_max_tps", 0.0)
                if case.get("mode", "recent") == "scope":
                    got = compute_scope_avg_tps(samples, fam_max)
                else:
                    got = compute_robust_avg_tps(samples, fam_max)
                exp = case["expect"]
                if exp["value"] is None:
                    self.assertIsNone(got.value)
                else:
                    self.assertIsNotNone(got.value)
                    self.assertAlmostEqual(got.value, exp["value"], delta=1e-6)
                self.assertEqual(got.samples, exp["samples"])
                self.assertEqual(got.regime_shift, exp["regime_shift"])
                self.assertEqual(got.weak, exp["weak"])
                if exp["spread_pct"] is None:
                    self.assertIsNone(got.spread_pct)
                else:
                    self.assertIsNotNone(got.spread_pct)
                    self.assertAlmostEqual(got.spread_pct, exp["spread_pct"], delta=1e-6)

    def test_accepts_attribute_objects(self) -> None:
        pts = [SimpleNamespace(tps=300.0, streaming_sec=10.0, output_tokens=3000) for _ in range(4)]
        self.assertAlmostEqual(compute_robust_avg_tps(pts, 420.0).value, 300.0)


class CacheableHitAvgTests(unittest.TestCase):
    @staticmethod
    def _st(cls: str, cr: int, inp: int) -> SimpleNamespace:
        return SimpleNamespace(classification=cls, cache_read_tokens=cr, input_tokens=inp, total_tokens=cr + inp)

    def test_excludes_expected_cold_and_weights_tokens(self) -> None:
        steps = [
            self._st("expected_cold", 0, 300_000),
            self._st("hit", 99_000, 1_000),
            self._st("hit", 198_000, 2_000),
            self._st("abnormal_miss", 0, 100_000),
        ]
        pct, n = compute_cacheable_hit_avg(steps)
        self.assertEqual(n, 3)
        self.assertAlmostEqual(pct, 74.25, places=9)
        self.assertEqual(compute_cacheable_hit_avg([self._st("expected_cold", 0, 5_000)]), (None, 0))


class HeliumFamilyTests(unittest.TestCase):
    def test_family_thresholds_and_names(self) -> None:
        self.assertEqual(classify_speed_model_family("gemini-helium-xhigh"), "helium")
        self.assertEqual(classify_speed_model_family("MODEL_PLACEHOLDER_M559"), "helium")
        self.assertEqual(classify_speed_model_family("gemini-4-hydrogen-tiered-high"), "light")
        th = resolve_model_speed_thresholds("gemini-helium-high", 40.0, 45.0)
        self.assertEqual(th.family, "helium")
        self.assertEqual(th.slow_tps, 50.0)
        self.assertEqual(th.slow_ttft, 40.0)
        self.assertEqual(th.full_speed_tps, 100.0)
        self.assertEqual(resolve_model_freshness_window_sec("gemini-helium-low", 210), 150)
        self.assertTrue(_is_light_immune_model("Gemini Helium (High)"))
        self.assertFalse(is_step_discount_light_model("Gemini Helium (High)"))
        self.assertTrue(is_step_discount_light_model("gemini-4-hydrogen-high"))
        self.assertEqual(
            normalize_model_compare_key("gemini-4-neon-high"),
            normalize_model_compare_key("Gemini Neon (High)"),
        )
        self.assertEqual(normalize_model_compare_key("gemini-4-hydrogen-tiered-high"), "gemini-hydrogen-high")
        self.assertEqual(normalize_model_compare_key("gemini-pro-orchestrator-neon"), "orchestrator-neon")
        self.assertEqual(normalize_model_compare_key("gemini-3-8-flash-high"), "gemini-3-8-flash-high")
        self.assertEqual(format_model_short("gemini-helium-xhigh"), "Helium XHigh")
        self.assertEqual(format_model_short("gemini-helium-medium"), "Helium Med")
        self.assertEqual(format_model_short("orchestrator-carbon"), "Orch Carbon")
        self.assertEqual(format_model_short("orchestrator"), "Orchestrator")
        self.assertIsNone(format_model_short("gemini-3-8-flash"))
        self.assertIsNone(format_model_short("gemini-exp-1206"))
        self.assertEqual(format_model_name("gemini-helium-xhigh"), "Helium XHigh")
        self.assertEqual(format_model_name("Gemini Helium (Low)"), "Helium Low")


class FreshnessDisplayTests(unittest.TestCase):
    def test_bar_card_header_and_survival(self) -> None:
        self.assertEqual(format_freshness_bar_value("safe", 440, 92), ("7:20", "green"))
        self.assertEqual(format_freshness_bar_value("warn", 45, 86), ("0:45", "orange"))
        self.assertEqual(format_freshness_bar_value("rescue", -30, 78), ("抢救78%", "orange"))
        self.assertEqual(format_freshness_bar_value("expired"), ("已冷", "red"))
        self.assertEqual(format_freshness_bar_value("invalid"), ("失效", "red"))
        self.assertEqual(format_freshness_bar_value(""), ("—", "muted"))
        self.assertEqual(format_freshness_card_main("safe", 440, None, 92, 0)[0], "剩 7:20 · 命中 92%")
        self.assertEqual(format_freshness_card_main("rescue", -30, 190, 78, 0)[0], "抢救中 · 命中 78% · 再 3:10 转冷")
        self.assertEqual(format_freshness_card_main("invalid", None, None, None, 3), ("缓存失效（连掉 3 步）", "red"))
        self.assertEqual(format_freshness_card_header(600, 1800, "measured"), "大上下文缓存保鲜 · 安全 10m / 过期 30m")
        self.assertEqual(format_freshness_card_header(1800, 1800, "prior"), "大上下文缓存保鲜 · 长效 ≥30m (先验)")
        self.assertEqual(format_window_short(165), "2m45s")
        self.assertEqual(format_thousands(68_969), "68,969")
        self.assertEqual(
            format_freshness_survival_line("Neon", [(180, 0.92), (300, 0.89), (600, 0.82)], 68_969),
            "Neon 实测：3m 92%｜5m 89%｜10m 82% · 近3天加权 n=68,969",
        )


class CarbonV811RegressionTests(unittest.TestCase):
    def test_cjk_adjacent_email_and_preset_and_cross_drive_path_privacy(self) -> None:
        from core.config_store import export_appearance_preset
        from core.monitor.formatting import mask_email, sanitize_local_paths

        self.assertEqual(
            mask_email("账号alice123@example.com的配额异常"),
            "账号al***3@example.com的配额异常",
        )
        preset = export_appearance_preset({"custom_subtitle": "主号 owner99@corp.com 的监控"})
        self.assertNotIn("owner99@corp.com", preset["custom_subtitle"])
        self.assertIn("ow***9@corp.com", preset["custom_subtitle"])

        raw_err = r"tar_archive_failed:[Errno 13] Permission denied: 'D:\Users\RealName\AgyArchives\a.tar'"
        clean = sanitize_local_paths(raw_err)
        self.assertNotIn("RealName", clean)
        self.assertIn(r"D:\Users\***\AgyArchives\a.tar", clean)

    def test_detail_window_short_model_tag_zero_truncation_for_helium_and_orch(self) -> None:
        from ui.detail_window import _short_model_tag

        self.assertEqual(_short_model_tag("Helium XHigh"), "Helium XHigh")
        self.assertEqual(_short_model_tag("Helium High"), "Helium High")
        self.assertEqual(_short_model_tag("Orch Neon"), "Orch Neon")
        self.assertEqual(_short_model_tag("Orch Carbon"), "Orch Carbon")
        self.assertEqual(_short_model_tag("Orch Helium"), "Orch Helium")
        self.assertEqual(_short_model_tag("Argon XHigh"), "Argon XHigh")

    def test_unpinned_focus_pools_all_active_cache_and_speed_while_freshness_picks_most_urgent(self) -> None:
        from ui.capsule.formatters import resolve_focus

        def _mk_step(cr: int, inp: int) -> SimpleNamespace:
            return SimpleNamespace(
                classification="hit",
                reason="cached",
                cache_read_tokens=cr,
                input_tokens=inp,
                is_compact=False,
                is_revert=False,
            )

        c_low = SimpleNamespace(
            conversation_id="cid-low",
            short_id="cidlow",
            is_subagent=False,
            model="Neon XHigh",
            hit_avg10=88.0,
            hit_avg10_n=1,
            latest_hit_rate=88.0,
            latest_cache_reason="cached",
            recent_steps=[_mk_step(88_000, 12_000)],
            tps=130.0,
            tps_avg10_n=5,
            tps_spread_pct=5.0,
            tps_regime_shift=False,
            recent_tps_list=[130.0],
            recent_ttfts=[10.0],
            speed_status="ok",
            effective_slow_tps_th=40.0,
            effective_slow_ttft_th=45.0,
            ttft_sec=10.0,
            ttft_avg_sec=10.0,
            ttft_max_sec=10.0,
            freshness_zone="safe",
            freshness_remaining_sec=450,
            freshness_window_sec=480,
            freshness_rescue_sec=90,
            freshness_expire_sec=570,
            freshness_hit_prob_pct=98,
            freshness_basis="measured",
            freshness_invalid_reason="",
            consec_miss=0,
        )
        c_high = SimpleNamespace(
            conversation_id="cid-high",
            short_id="cidhig",
            is_subagent=False,
            model="Neon XHigh",
            hit_avg10=98.0,
            hit_avg10_n=1,
            latest_hit_rate=98.0,
            latest_cache_reason="cached",
            recent_steps=[_mk_step(98_000, 2_000)],
            tps=210.0,
            tps_avg10_n=5,
            tps_spread_pct=3.0,
            tps_regime_shift=False,
            recent_tps_list=[210.0],
            recent_ttfts=[4.0],
            speed_status="ok",
            effective_slow_tps_th=40.0,
            effective_slow_ttft_th=45.0,
            ttft_sec=4.0,
            ttft_avg_sec=4.0,
            ttft_max_sec=4.0,
            freshness_zone="warn",
            freshness_remaining_sec=35,
            freshness_window_sec=480,
            freshness_rescue_sec=90,
            freshness_expire_sec=570,
            freshness_hit_prob_pct=88,
            freshness_basis="measured",
            freshness_invalid_reason="",
            consec_miss=0,
        )
        snap = SimpleNamespace(
            active_conversations=[c_low, c_high],
            large_freshness_list=[c_high, c_low],
            primary_conversation_id="cid-low",
            min_freshness_conv="cidhig",
            max_consec_miss=0,
            active_model="Neon XHigh",
        )
        # Unpinned: cache = (88k+98k)/200k = 93.0%, speed = (130*5+210*5)/10 = 170.0 t/s,
        # freshness = most urgent c_high (35s), NOT primary c_low (450s)!
        f = resolve_focus(snap, None)
        self.assertTrue(f.is_pooled)
        self.assertAlmostEqual(f.hit_avg10, 93.0, places=4)
        self.assertAlmostEqual(f.tps_avg10, 170.0, places=4)
        self.assertEqual(f.fresh_conv.conversation_id, "cid-high")
        self.assertEqual(f.freshness_remaining_sec, 35)

        # Pinned to c_low: locks strictly onto c_low
        fp = resolve_focus(snap, "cid-low")
        self.assertTrue(fp.is_pinned)
        self.assertAlmostEqual(fp.hit_avg10, 88.0, places=4)
        self.assertAlmostEqual(fp.tps_avg10, 130.0, places=4)
        self.assertEqual(fp.fresh_conv.conversation_id, "cid-low")
        self.assertEqual(fp.freshness_remaining_sec, 450)


if __name__ == "__main__":
    unittest.main()
