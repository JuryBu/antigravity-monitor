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


if __name__ == "__main__":
    unittest.main()
