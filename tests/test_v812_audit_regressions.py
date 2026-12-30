"""Regression tests for v8.1.2 full-repo audit fixes (multimodal, config, updater, ledger, adaptive steps)."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from core.account_ledger import AccountSwitchLedger, _mask_short
from core.adaptive_steps import compute_adaptive_steps_v2
from core.config_store import ConfigStore, sanitize_config
from core.log_monitor import AntigravityMonitorEngine
from core.updater import UpdateManager


class TestV812AuditRegressions(unittest.TestCase):
    def test_config_store_bom_corrupt_guard_and_bool_strings(self) -> None:
        san = sanitize_config({"topmost": "false", "notifications_enabled": "0", "start_minimized": "true"})
        self.assertFalse(san["topmost"])
        self.assertFalse(san["notifications_enabled"])
        self.assertTrue(san["start_minimized"])

        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "config.json"
            p.write_bytes(b'\xef\xbb\xbf{"theme":"obsidian_dark","poll_interval_ms":3000}')
            store = ConfigStore(p)
            cfg = store.load()
            self.assertEqual(cfg["theme"], "obsidian_dark")
            self.assertEqual(cfg["poll_interval_ms"], 3000)

            p.write_text("{corrupt json", encoding="utf-8")
            store2 = ConfigStore(p)
            _ = store2.load()
            with self.assertRaises(Exception):
                store2.save_patch({"theme": "nordic_frost"})
            self.assertEqual(p.read_text(encoding="utf-8"), "{corrupt json")

    def test_updater_rejects_missing_remote_version_and_git_zip_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / ".git").mkdir()
            (root / "version.json").write_text(json.dumps({"version": "8.1.2"}), encoding="utf-8")
            mgr = UpdateManager(root)

            with mock.patch.object(mgr, "_http_get", return_value=b'{"summary":"no version"}'):
                res = mgr.check_for_update(is_manual=True)
                self.assertFalse(res.has_update)
                self.assertTrue(bool(res.error))

            # `.git` repo where `git` fails/times out must NEVER degrade to ZIP overwrite
            with mock.patch.object(mgr, "_run_git", return_value=(127, "", "git_not_found")):
                apply_res = mgr.apply_update(expected_remote_version="9.9.9")
                self.assertFalse(apply_res.ok)
                self.assertTrue(apply_res.dirty_blocked)
                self.assertIn("ZIP", apply_res.error)

    def test_account_ledger_mask_strict_carry_forward_and_readonly(self) -> None:
        # Strict mask guard never passes through malformed '***' strings untouched
        self.assertEqual(_mask_short("foo***bar@evil.com"), "fo***r")
        self.assertEqual(_mask_short("al***3"), "al***3")

        with tempfile.TemporaryDirectory() as td:
            lp = Path(td) / "account_ledger.json"
            led = AccountSwitchLedger(lp, read_only=False)
            t0 = 1_760_000_000.0
            led.observe_online("al***3", t0)
            t_later = t0 + 15.0 * 86_400.0
            led.observe_online("al***3", t_later)
            tl = led.get_timeline(t_later - 48 * 3600.0)
            self.assertEqual(led.attribute_timestamp(t_later - 86_400.0, tl), "al***3")

            led_ro = AccountSwitchLedger(lp, read_only=True)
            before = led_ro.get_adaptive_anchor("al***3")
            led_ro.set_adaptive_anchor("al***3", 9999, now_ts=t_later + 10.0)
            self.assertEqual(led_ro.get_adaptive_anchor("al***3"), before)

    def test_adaptive_steps_v3_peer_self_exclusion_hour25_and_round50(self) -> None:
        now_ts = 1_760_000_000.0
        cur_h = int(now_ts // 3600)
        max_settled_h = cur_h - 24

        own = {max_settled_h: {"steps": 250}}
        peers = {
            "alice3@example.com": {max_settled_h - 24: {"steps": 9000}},  # same user raw email -> excluded
            "pe***9": {
                max_settled_h - 24: {"steps": 8000},
                max_settled_h - 48: {"steps": 8000},
                max_settled_h - 72: {"steps": 8000},
            },
        }
        res = compute_adaptive_steps_v2(
            960,
            1200,
            own,
            now_ts=now_ts,
            account_label="al***3",
            account_tier="ultra",
            peer_hourly_by_account=peers,
            peer_tiers={"al***3": "ultra", "pe***9": "ultra"},
            live_24h_raw_steps=250,
        )
        self.assertGreaterEqual(res.alert_limit, 3500)

        # Small elapsed delta must NOT ratchet -50 per poll via round50
        own_only = {max_settled_h - 24: {"steps": 6000}}
        res2 = compute_adaptive_steps_v2(
            960,
            1200,
            own_only,
            now_ts=now_ts,
            account_label="al***3",
            account_tier="ultra",
            live_24h_raw_steps=100,
            a_prev=6000,
            a_prev_ts=now_ts - 900.0,
        )
        self.assertEqual(res2.alert_limit, 6000)

    def test_multimodal_generic_read_file_dedup_and_revert(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            p_vid = root / "demo.mp4"
            p_aud = root / "voice.mp3"
            p_img = root / "shot.webp"
            p_pdf = root / "paper.pdf"
            p_vid.write_bytes(b"v" * 500)
            p_aud.write_bytes(b"a" * 200)
            p_img.write_bytes(b"i" * 100)
            p_pdf.write_bytes(b"p" * 300)

            tf = root / "transcript.jsonl"
            lines = [
                json.dumps({
                    "step_index": 1,
                    "type": "GENERIC",
                    "created_at": "2026-12-30T10:00:00Z",
                    "media": [{"mime_type": "video/mp4", "uri": p_vid.as_posix()}],
                }),
                json.dumps({
                    "step_index": 2,
                    "type": "GENERIC",
                    "created_at": "2026-12-30T10:00:01Z",
                    "media": [
                        {"mime_type": "video/mp4", "uri": str(p_vid)},
                        {"mime_type": "audio/mpeg", "uri": p_aud.as_posix()},
                    ],
                }),
                json.dumps({
                    "step_index": 3,
                    "type": "GENERIC",
                    "created_at": "2026-12-30T10:00:02Z",
                    "media": [
                        {"mime_type": "image/webp", "uri": p_img.as_posix()},
                        {"mime_type": "application/pdf", "uri": p_pdf.as_posix()},
                    ],
                }),
                json.dumps({
                    "step_index": 4,
                    "type": "PLANNER_RESPONSE",
                    "created_at": "2026-12-30T10:00:05Z",
                    "model": "gemini-4-neon-xhigh",
                    "input_tokens": 50000,
                    "cache_read_tokens": 45000,
                    "output_tokens": 600,
                }),
                json.dumps({
                    "step_index": 2,
                    "type": "USER_INPUT",
                    "created_at": "2026-12-30T10:00:10Z",
                    "content": "revert to step 2",
                }),
                json.dumps({
                    "step_index": 5,
                    "type": "PLANNER_RESPONSE",
                    "created_at": "2026-12-30T10:00:12Z",
                    "model": "gemini-4-neon-xhigh",
                    "input_tokens": 50000,
                    "cache_read_tokens": 45000,
                    "output_tokens": 300,
                }),
                json.dumps({
                    "step_index": 6,
                    "type": "CHECKPOINT",
                    "created_at": "2026-12-30T10:00:15Z",
                }),
                json.dumps({
                    "step_index": 7,
                    "type": "PLANNER_RESPONSE",
                    "created_at": "2026-12-30T10:00:18Z",
                    "model": "gemini-4-neon-xhigh",
                    "input_tokens": 50000,
                    "cache_read_tokens": 45000,
                    "output_tokens": 300,
                }),
            ]
            tf.write_text("\n".join(lines) + "\n", encoding="utf-8")
            eng = AntigravityMonitorEngine(read_only=True)
            steps, _, _ = eng._read_transcript_cached("test_v812_media", tf)
            self.assertEqual(len(steps), 3)
            s0, s1, s2 = steps
            self.assertEqual(s0.active_media_count, 4)
            self.assertEqual(s0.active_media_bytes, 1100)
            self.assertEqual((s0.active_media_images, s0.active_media_videos, s0.active_media_audios, s0.active_media_docs), (1, 1, 1, 1))
            # After revert to step 2: only step 1's video survives
            self.assertEqual(s1.active_media_count, 1)
            self.assertEqual(s1.active_media_videos, 1)
            self.assertEqual(s1.active_media_bytes, 500)
            # After CHECKPOINT: cleared to 0
            self.assertEqual(s2.active_media_count, 0)
            self.assertEqual(s2.active_media_bytes, 0)


if __name__ == "__main__":
    unittest.main()
