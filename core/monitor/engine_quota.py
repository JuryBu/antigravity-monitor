"""Account discovery, localhost Hub RPC quota polling, Cockpit fallback, and diagnostic log mixin."""

from __future__ import annotations

import base64
import datetime
import http.client
import json
import math
import os
import re
import sqlite3
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import deque
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from core.account_ledger import _mask_short
from core.monitor._compat import facade_attr
from core.monitor.constants import _DIAG_LOG_MAX_BYTES
from core.monitor.formatting import (
    _epoch_to_iso_local,
    _get_windows_pid_creation_ft,
    _inspect_windows_pid,
    _is_hub_language_server_pid,
    _is_windows_pid_alive,
    _mask_identifier,
    _normalize_reset_time,
    _open_localhost_url,
    mask_email,
    parse_iso_timestamp,
    resolve_tier_display,
    short_email_label,
)
from core.monitor.models import AccountQuotaInfo, QuotaPoolInfo
from core.monitor.step_classifier import (
    _is_five_hour_clamped_by_weekly,
    _is_reset_beyond_five_hour_window,
    _is_reset_matching_weekly,
    compute_quota_pool_velocity,
)
from core.sqlite_reader import parse_pb_map


class QuotaAndAccountMixin:
    """Handles account identity, Hub localhost RPC quota status, Cockpit weekly sync, and quota velocity."""

    def _find_recent_cold_switch_hint(self, since_ts: float, now: float) -> Optional[float]:
        """Locate the cold-start transition step (cr==0) in [since_ts, now] for a newly observed account.

        Refreshes hot transcripts modified since ``since_ts`` first so freshly written steps are never missed,
        and allows stepping back over immediate warm follow-ups of the new account while never crossing an earlier
        warm step that preceded the cold transition.
        """
        if since_ts <= 0.0 or since_ts >= now:
            return None
        # Refresh only freshly modified transcripts (typically 1-3 hot files in the last <=65s)
        hot_cutoff = since_ts - 5.0
        if self.brain_dir.is_dir():
            try:
                with os.scandir(self.brain_dir) as it:
                    for entry in it:
                        if not entry.is_dir():
                            continue
                        tp = Path(entry.path) / ".system_generated" / "logs" / "transcript.jsonl"
                        try:
                            st = os.stat(tp)
                        except OSError:
                            continue
                        if st.st_size > 0 and st.st_mtime >= hot_cutoff:
                            self._read_transcript_cached(entry.name, tp)
            except OSError:
                pass

        earliest_cold: Optional[float] = None
        for _cid, cached in self._transcript_cache.items():
            raw_steps = cached[1]
            if not raw_steps:
                continue
            # Scan backwards within [since_ts, now]:
            # - Before finding a cold step, skip over any tail warm steps (new account may have already run step 1+2 within 5s)
            # - Once a cacheable/first-turn cold step is found, stop immediately upon seeing an earlier warm step
            cand_cold: Optional[float] = None
            for idx in range(len(raw_steps) - 1, -1, -1):
                st = raw_steps[idx]
                ts = float(st.get("timestamp", 0.0) or 0.0)
                if ts < since_ts:
                    break
                if ts > now + 2.0:
                    continue
                cr = int(st.get("cache_read_tokens", 0) or 0)
                inp = int(st.get("input_tokens", 0) or 0)
                tot = inp + cr
                if cr > 0:
                    if cand_cold is not None:
                        # Do NOT cross back over an earlier warm hit that belonged to the previous account
                        break
                    continue
                if tot >= int(self.config.get("min_cacheable_tokens", 32000)) or idx == 0:
                    cand_cold = ts
            if cand_cold is not None and (earliest_cold is None or cand_cold < earliest_cold):
                earliest_cold = cand_cold
        return (earliest_cold - 0.5) if earliest_cold is not None else None

    def _is_cached_hub_still_same_process(self) -> bool:
        """Verify the cached Hub PID is still alive and (on Windows) has not been recycled."""
        pid = self._active_hub_pid
        if pid <= 0 or not _is_windows_pid_alive(pid):
            return False
        if os.name == "nt" and self._active_hub_creation_ft > 0:
            alive, _exe, cft = facade_attr('_inspect_windows_pid', _inspect_windows_pid)(pid)
            return bool(alive and cft > 0 and cft == self._active_hub_creation_ft)
        return True

    def _write_diag_log(self, now: float, state: str, detail: str, has_error: bool = False) -> None:
        """Write throttled, privacy-masked diagnostics strictly when read_only=False (<= 64 KB tail cap)."""
        if self.read_only or self.diag_log_path is None:
            return
        prev_state = self._last_diag_state
        state_changed = bool(prev_state) and (state != prev_state)
        is_initial_abnormal = (not prev_state) and (state in ("grace", "wait_pid_alive") or has_error)
        throttled_ok = (self._last_diag_log_ts <= 0.0) or ((now - self._last_diag_log_ts) >= 60.0)
        should_write = (
            state_changed
            or is_initial_abnormal
            or ((state in ("grace", "wait_pid_alive") or has_error) and throttled_ok)
        )
        self._last_diag_state = state
        if not should_write:
            return
        self._last_diag_log_ts = now
        try:
            ts_str = _epoch_to_iso_local(now)
        except (OSError, OverflowError, ValueError):
            ts_str = str(int(now))
        trans = f"{prev_state}->{state}" if (prev_state and prev_state != state) else state
        raw_line = f"[{ts_str}] [{trans}] {detail}".replace("\r", " ").replace("\n", " ")
        line = mask_email(raw_line)
        if len(line) > 320:
            line = line[:317] + "..."
        entry_bytes = (line + "\n").encode("utf-8", errors="replace")
        try:
            self.diag_log_path.parent.mkdir(parents=True, exist_ok=True)
            existing = b""
            if self.diag_log_path.is_file():
                with self.diag_log_path.open("rb") as fh:
                    existing = fh.read()
            combined = existing + entry_bytes
            if len(combined) > _DIAG_LOG_MAX_BYTES:
                keep = combined[-_DIAG_LOG_MAX_BYTES:]
                nl = keep.find(b"\n")
                if nl != -1 and nl + 1 < len(keep):
                    keep = keep[nl + 1 :]
                tmp_path = self.diag_log_path.with_name(f"{self.diag_log_path.name}.tmp.{os.getpid()}")
                try:
                    with tmp_path.open("wb") as fh:
                        fh.write(keep)
                    os.replace(tmp_path, self.diag_log_path)
                finally:
                    if tmp_path.exists():
                        try:
                            tmp_path.unlink()
                        except OSError:
                            pass
            else:
                with self.diag_log_path.open("ab") as fh:
                    fh.write(entry_bytes)
        except OSError:
            pass

    def _refresh_account_cache(self, now: float, active_family: str) -> None:
        """Unified account/quota refresh entry with live-Hub debounce and zero-delay true-offline drop.

        All timers strictly use the passed ``now`` timestamp (never ``time.monotonic()``).
        """
        seq_before = self._last_probe_seq
        probed = self._poll_account_and_quota(now, active_family)
        self._last_account_poll = now
        ran_real_probe = self._last_probe_seq != seq_before
        diag = dict(self._last_probe_diag) if ran_real_probe else {}

        if probed.online:
            self._account_cache = probed
            self._account_rpc_fail_count = 0
            self._last_account_rpc_ok_ts = now
            self._any_hub_pid_alive = True
            self._write_diag_log(
                now,
                "online",
                (
                    f"online=1 hub_pid_alive=1 fail=0 port={self._active_hub_port} "
                    f"probes={diag.get('probes', 0)} files={diag.get('files', 0)} "
                    f"acct={probed.short_label or 'unknown'}"
                ),
                has_error=False,
            )
            return

        any_alive = bool(self._last_probe_any_hub_pid_alive) if ran_real_probe else False
        err_kind = str(diag.get("err", "") or "")
        err_port = int(diag.get("port", 0) or 0)
        probes_n = int(diag.get("probes", 0) or 0)
        files_n = int(diag.get("files", 0) or 0)

        if not any_alive:
            # No alive Antigravity Hub process -> 0-debounce immediate offline transition
            self._active_hub_pid = 0
            self._active_hub_port = 0
            self._active_hub_token = ""
            self._active_hub_creation_ft = 0
            self._last_weekly_email = ""
            self._last_weekly_poll_ts = 0.0
            self._last_weekly_ok_ts = 0.0
            self._last_weekly_pools = {}
            self._any_hub_pid_alive = False
            self._account_rpc_fail_count = 0
            self._account_cache = AccountQuotaInfo(observed_at=now, quota_family=active_family, online=False)
            self._write_diag_log(
                now,
                "offline",
                (
                    f"online=0 hub_pid_alive=0 fail=0 port={err_port} "
                    f"err={err_kind or 'none'} probes={probes_n} files={files_n}"
                ),
                has_error=bool(err_kind),
            )
            return

        # Live Antigravity Hub PID detected -> protect cached Hub & weekly data, debounce transient RPC blips
        # If the previously cached Hub PID actually exited (another Hub PID is alive), clear stale cached Hub
        # fields immediately so hub_dropped does not hammer full scans every poll cycle and old account data
        # is never held in grace for a dead process.
        cached_hub_dead = (
            self._active_hub_pid > 0
            and not self._is_cached_hub_still_same_process()
        )
        if cached_hub_dead:
            self._active_hub_pid = 0
            self._active_hub_port = 0
            self._active_hub_token = ""
            self._active_hub_creation_ft = 0
        self._any_hub_pid_alive = True
        self._account_rpc_fail_count += 1
        within_grace = (
            not cached_hub_dead
            and self._account_cache.online
            and self._last_account_rpc_ok_ts > 0.0
            and self._account_rpc_fail_count < 3
            and (now - self._last_account_rpc_ok_ts) < 15.0
        )
        if within_grace:
            if self._account_cache.quota_family != active_family:
                if self._account_cache.pools:
                    self._sync_account_active_pool(self._account_cache, active_family)
                else:
                    self._account_cache.quota_family = active_family
            self._write_diag_log(
                now,
                "grace",
                (
                    f"online=1(grace) hub_pid_alive=1 fail={self._account_rpc_fail_count} "
                    f"port={err_port or self._active_hub_port} err={err_kind or 'rpc_fail'} "
                    f"probes={probes_n} files={files_n}"
                ),
                has_error=True,
            )
        else:
            self._account_cache = AccountQuotaInfo(observed_at=now, quota_family=active_family, online=False)
            self._write_diag_log(
                now,
                "wait_pid_alive",
                (
                    f"online=0 hub_pid_alive=1 fail={self._account_rpc_fail_count} "
                    f"port={err_port or self._active_hub_port} err={err_kind or 'rpc_fail'} "
                    f"probes={probes_n} files={files_n}"
                ),
                has_error=True,
            )

    def _probe_active_hub_account_fast(self) -> Optional[str]:
        """Lightweight <3ms check of the cached Hub's current masked email without full hub scan or Cockpit DB reads."""
        port = self._active_hub_port
        token = self._active_hub_token
        if not (port and token and self._is_cached_hub_still_same_process()):
            return None
        try:
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/GetUserStatus",
                data=b"{}",
                headers={
                    "Content-Type": "application/json",
                    "x-codeium-csrf-token": token,
                    "Connect-Protocol-Version": "1",
                },
            )
            with facade_attr('_open_localhost_url', _open_localhost_url)(req, timeout=0.8) as resp:
                payload = json.loads(resp.read().decode("utf-8", errors="replace"))
            live_email = str((payload.get("userStatus") or {}).get("email", "") or "")
            return short_email_label(live_email) if live_email else None
        except (OSError, ValueError, urllib.error.URLError, http.client.HTTPException, json.JSONDecodeError):
            return None

    @staticmethod
    def _classify_model_pool(label: str, model_id: str = "") -> str:
        low = f"{label} {model_id}".lower()
        if any(k in low for k in ("claude", "fable", "opus", "sonnet", "gpt")):
            return "3p"
        return "gemini"

    @staticmethod
    def _sync_account_active_pool(info: AccountQuotaInfo, active_family: str) -> None:
        info.quota_family = active_family
        info.tier_label, info.tier_short = resolve_tier_display(info.tier)
        chosen = (
            info.pools.get(active_family)
            or info.pools.get("gemini")
            or info.pools.get("3p")
            or (next(iter(info.pools.values())) if info.pools else None)
        )
        if chosen is not None:
            if getattr(chosen, "pool_name", ""):
                info.quota_family = chosen.pool_name
            info.five_hour_pct = chosen.five_hour_pct
            info.weekly_pct = chosen.weekly_pct
            info.five_hour_reset_at = chosen.five_hour_reset_at
            info.weekly_reset_at = chosen.weekly_reset_at
            info.five_hour_reset_in_sec = chosen.five_hour_reset_in_sec
            info.weekly_reset_in_sec = chosen.weekly_reset_in_sec
            info.burn_pct_per_hour = chosen.burn_pct_per_hour
            info.eta_exhaust_sec = chosen.eta_exhaust_sec
            info.will_exhaust_before_reset = chosen.will_exhaust_before_reset
            info.weekly_pace_ratio = chosen.weekly_pace_ratio
        else:
            info.five_hour_pct = None
            info.weekly_pct = None
            info.five_hour_reset_at = None
            info.weekly_reset_at = None
            info.five_hour_reset_in_sec = None
            info.weekly_reset_in_sec = None
            info.burn_pct_per_hour = None
            info.eta_exhaust_sec = None
            info.will_exhaust_before_reset = False
            info.weekly_pace_ratio = None

    def _record_and_compute_quota_velocity(
        self,
        info: AccountQuotaInfo,
        now_ts: float,
        *,
        record_sample: bool = True,
    ) -> None:
        acct_low = (info.short_label or "").strip().lower() if info.online else ""
        for pname, pool in info.pools.items():
            samples: List[Tuple[float, Optional[float], Optional[float], str, str]] = []
            if acct_low and acct_low not in ("离线", "离***", "offline", "unknown"):
                rkey = (acct_low, pname)
                ring = self._quota_sample_rings.get(rkey)
                if ring is None:
                    ring = deque(maxlen=600)
                    self._quota_sample_rings[rkey] = ring
                self._quota_sample_rings.move_to_end(rkey)
                while len(self._quota_sample_rings) > 32:
                    self._quota_sample_rings.popitem(last=False)
                if record_sample:
                    fh_clamped_sample = _is_reset_beyond_five_hour_window(pool.five_hour_reset_at, now_ts)
                    fh_hi = (
                        None
                        if fh_clamped_sample
                        else (
                            round(pool.five_hour_fraction * 100.0, 6)
                            if pool.five_hour_fraction is not None
                            else pool.five_hour_pct
                        )
                    )
                    wk_hi = (
                        round(pool.weekly_fraction * 100.0, 6)
                        if pool.weekly_fraction is not None
                        else pool.weekly_pct
                    )
                    fh_rst = "" if fh_clamped_sample else str(pool.five_hour_reset_at or "")
                    wk_rst = str(pool.weekly_reset_at or "")
                    if fh_hi is not None or wk_hi is not None:
                        should_add = False
                        if not ring:
                            should_add = True
                        else:
                            last = ring[-1]
                            if now_ts >= last[0]:
                                if (
                                    (now_ts - last[0]) >= 15.0
                                    or (fh_hi is not None and (last[1] is None or abs(fh_hi - last[1]) >= 0.005))
                                    or (wk_hi is not None and (last[2] is None or abs(wk_hi - last[2]) >= 0.005))
                                    or (fh_rst and fh_rst != last[3])
                                    or (wk_rst and wk_rst != last[4])
                                ):
                                    should_add = True
                        if should_add:
                            ring.append((float(now_ts), fh_hi, wk_hi, fh_rst, wk_rst))
                samples = list(ring)
            compute_quota_pool_velocity(pool, samples, now_ts)

    @staticmethod
    def _sanitize_rpc_error(exc: BaseException) -> str:
        if isinstance(exc, urllib.error.HTTPError):
            return f"HTTPError({exc.code})"
        if isinstance(exc, urllib.error.URLError):
            reason = getattr(exc, "reason", None)
            rname = type(reason).__name__ if reason is not None else "URLError"
            return f"URLError({rname})"
        return type(exc).__name__

    def _poll_account_and_quota(self, now: float, active_family: str = "gemini") -> AccountQuotaInfo:
        info = AccountQuotaInfo(observed_at=now, quota_family=active_family)
        live_email = ""
        prev_active_pid = self._active_hub_pid
        prev_active_port = self._active_hub_port
        prev_active_token = self._active_hub_token
        prev_active_cft = self._active_hub_creation_ft

        any_hub_pid_alive = False
        max_http_probes = 8
        http_probes_used = 0
        probed_endpoints: set[Tuple[int, int, str]] = set()
        last_err_kind = ""
        last_err_port = 0
        hub_file_count = 0

        def _try_hub_endpoint(
            pid: int,
            port: int,
            token: str,
            *,
            allow_alive_fallback: bool,
            timeout: float = 1.5,
            record_error: bool = True,
        ) -> bool:
            nonlocal live_email, any_hub_pid_alive, http_probes_used, last_err_kind, last_err_port
            if not (1 <= port <= 65535) or not token or ("\r" in token) or ("\n" in token):
                return False
            ep = (pid, port, token)
            if ep in probed_endpoints:
                return False
            probed_endpoints.add(ep)
            http_probes_used += 1
            try:
                req = urllib.request.Request(
                    f"http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/GetUserStatus",
                    data=b"{}",
                    headers={
                        "Content-Type": "application/json",
                        "x-codeium-csrf-token": token,
                        "Connect-Protocol-Version": "1",
                    },
                )
                with facade_attr('_open_localhost_url', _open_localhost_url)(req, timeout=timeout) as resp:
                    payload = json.loads(resp.read().decode("utf-8", errors="replace"))
                if not isinstance(payload, dict):
                    raise ValueError("Invalid GetUserStatus JSON payload")
                status = payload.get("userStatus") or {}
                if not isinstance(status, dict):
                    status = {}
                live_email = str(status.get("email", "") or "")
                info.email_masked = mask_email(live_email)
                info.short_label = short_email_label(live_email)
                info.tier = str((status.get("userTier") or {}).get("id", "") or "")
                info.tier_label, info.tier_short = resolve_tier_display(info.tier)
                plan_info = (status.get("planStatus") or {}).get("planInfo") or {}
                plan_name = str(plan_info.get("planName", "") or "").strip()
                teams_tier = str(plan_info.get("teamsTier", "") or "").strip()
                if plan_name and teams_tier and teams_tier.lower() not in plan_name.lower():
                    info.plan_status = f"{plan_name} ({teams_tier})"
                else:
                    info.plan_status = plan_name or teams_tier
                info.online = True
                any_hub_pid_alive = True
                self._active_hub_pid = pid
                self._active_hub_port = port
                self._active_hub_token = token
                self._active_hub_creation_ft = _get_windows_pid_creation_ft(pid)

                configs = (status.get("cascadeModelConfigData") or {}).get("clientModelConfigs") or []
                pools: Dict[str, QuotaPoolInfo] = {}
                for cfg in configs:
                    if not isinstance(cfg, dict):
                        continue
                    lbl = str(cfg.get("label", "") or "")
                    mid = str((cfg.get("modelOrAlias") or {}).get("model", "") or "")
                    if mid and lbl:
                        mkey = mid.strip().upper()
                        new_lbl = lbl.strip()
                        if self._model_enum_map.get(mkey) != new_lbl:
                            self._model_enum_map_version += 1
                        self._model_enum_map[mkey] = new_lbl
                        self._model_enum_map.move_to_end(mkey)
                        while len(self._model_enum_map) > 256:
                            self._model_enum_map.popitem(last=False)
                    qinfo = cfg.get("quotaInfo") or {}
                    frac = qinfo.get("remainingFraction")
                    reset_raw = qinfo.get("resetTime")
                    if frac is None and not reset_raw:
                        continue
                    pool_name = self._classify_model_pool(lbl, mid)
                    pool = pools.setdefault(pool_name, QuotaPoolInfo(name=pool_name))
                    pool.model_count += 1
                    norm_reset = _normalize_reset_time(reset_raw)
                    if frac is not None and not isinstance(frac, bool):
                        try:
                            fval = float(frac)
                        except (TypeError, ValueError):
                            fval = None
                        if fval is not None and math.isfinite(fval):
                            fval = round(max(0.0, min(1.0, fval)), 8)
                            pct_val = round(fval * 100.0, 2)
                            if pool.five_hour_fraction is None or fval < pool.five_hour_fraction:
                                pool.five_hour_fraction = fval
                                pool.five_hour_pct = pct_val
                                # Always bind the winning (lowest) model's own reset time so another model's
                                # <6h resetTime never leaks onto a weekly-clamped model.
                                pool.five_hour_reset_at = norm_reset or None
                            elif fval == pool.five_hour_fraction and norm_reset:
                                if not pool.five_hour_reset_at:
                                    pool.five_hour_reset_at = norm_reset
                                else:
                                    cur_rts = parse_iso_timestamp(pool.five_hour_reset_at)
                                    new_rts = parse_iso_timestamp(norm_reset)
                                    if new_rts is not None and (cur_rts is None or new_rts < cur_rts):
                                        pool.five_hour_reset_at = norm_reset
                    elif norm_reset and not pool.five_hour_reset_at:
                        pool.five_hour_reset_at = norm_reset

                info.pools = pools
                self._sync_account_active_pool(info, active_family)
                email_changed = live_email.lower() != self._last_weekly_email.lower()
                if email_changed or (now - self._last_titles_poll_ts >= 15.0):
                    self._poll_hub_titles(port, token)
                    self._last_titles_poll_ts = now
                return True
            except (OSError, ValueError, urllib.error.URLError, http.client.HTTPException, json.JSONDecodeError) as exc:
                if record_error:
                    last_err_kind = self._sanitize_rpc_error(exc)
                    last_err_port = port
                if (
                    allow_alive_fallback
                    and not any_hub_pid_alive
                    and facade_attr('_is_hub_language_server_pid', _is_hub_language_server_pid)(
                        pid,
                        expected_active_pid=prev_active_pid,
                        expected_creation_ft=prev_active_cft,
                    )
                ):
                    any_hub_pid_alive = True
                return False

        # 1. Fast path: probe cached active Hub first if its PID is still the exact same live process
        if (
            prev_active_pid > 0
            and prev_active_port > 0
            and prev_active_token
            and self._is_cached_hub_still_same_process()
        ):
            _try_hub_endpoint(
                prev_active_pid,
                prev_active_port,
                prev_active_token,
                allow_alive_fallback=True,
            )

        # 2. Race-safe full scan of daemon_dir/hub_*.json (no [:40] truncation, bounded by max_http_probes)
        if not info.online and self.daemon_dir.is_dir():
            try:
                raw_hub_files = list(self.daemon_dir.glob("hub_*.json"))
            except OSError:
                raw_hub_files = []
            hub_entries: List[Tuple[float, Path]] = []
            for hp in raw_hub_files:
                try:
                    hub_entries.append((hp.stat().st_mtime, hp))
                except OSError:
                    continue
            hub_entries.sort(key=lambda item: item[0], reverse=True)
            hub_file_count = len(hub_entries)

            fallback_alive_hubs: List[Tuple[int, int, str]] = []
            for _mtime, hp in hub_entries:
                try:
                    hub = json.loads(hp.read_text(encoding="utf-8"))
                    if not isinstance(hub, dict):
                        continue
                    pid = int(hub.get("pid", 0) or 0)
                    port = int(hub.get("httpPort", 0) or 0)
                    token = str(hub.get("csrfToken", "") or "")
                except (OSError, ValueError, TypeError, json.JSONDecodeError):
                    continue
                if not (pid > 0 and 1 <= port <= 65535 and token):
                    continue
                if os.name == "nt":
                    pid_alive, exe_name, creation_ft = facade_attr('_inspect_windows_pid', _inspect_windows_pid)(pid)
                    if not pid_alive:
                        continue
                    is_ls_proc = bool(
                        (exe_name and ("language_server" in exe_name or exe_name in ("antigravity.exe", "antigravity")))
                        or (
                            prev_active_pid > 0
                            and pid == prev_active_pid
                            and (
                                (prev_active_cft > 0 and creation_ft > 0 and creation_ft == prev_active_cft)
                                or (prev_active_cft <= 0 and not exe_name)
                            )
                        )
                    )
                    allow_fallback_probe = bool((not is_ls_proc) and (pid == os.getpid() or not exe_name))
                else:
                    if not _is_windows_pid_alive(pid):
                        continue
                    is_ls_proc = bool(prev_active_pid > 0 and pid == prev_active_pid)
                    allow_fallback_probe = not is_ls_proc
                if is_ls_proc:
                    any_hub_pid_alive = True
                    if http_probes_used < max_http_probes:
                        if _try_hub_endpoint(pid, port, token, allow_alive_fallback=True):
                            break
                    else:
                        break
                elif allow_fallback_probe and len(fallback_alive_hubs) < max_http_probes:
                    fallback_alive_hubs.append((pid, port, token))

            # 3. Fallback HTTP probe ONLY for same-PID test servers or access-denied unnamed PIDs:
            #    Uses short timeout & never pollutes last_err_kind or sets any_hub_pid_alive=True on failure.
            if not info.online:
                for pid, port, token in fallback_alive_hubs:
                    if http_probes_used >= max_http_probes:
                        break
                    if _try_hub_endpoint(
                        pid,
                        port,
                        token,
                        allow_alive_fallback=False,
                        timeout=0.25,
                        record_error=False,
                    ):
                        break

        # Enrich weekly quota: prefer official live Hub RetrieveUserQuotaSummary (~7ms local RPC,
        # matches official View Usage popup in real time without depending on Cockpit); fall back to
        # read-only Cockpit SQLite ONLY when older Antigravity builds lack the RPC or return no weekly pool.
        if info.online and live_email:
            email_low = live_email.lower()
            same_email = email_low == self._last_weekly_email.lower()
            # When GetUserStatus is clamped by a tighter weekly limit (e.g. reset >6h or cached weekly < 5h),
            # tighten RetrieveUserQuotaSummary polling from 30s to 10s (~1-6ms localhost RPC) so the true 5h
            # bucket stays fresh and never flickers back to the weekly-clamped GetUserStatus value.
            is_weekly_clamped_hint = any(
                _is_reset_beyond_five_hour_window(pl.five_hour_reset_at, now)
                for pl in info.pools.values()
            ) or (
                same_email
                and any(
                    (ct[0] is not None and ct[2] is not None and float(ct[0]) + 1.0 < float(ct[2]))
                    for ct in self._last_weekly_pools.values()
                )
            )
            summary_refresh_interval = 10.0 if is_weekly_clamped_hint else 30.0
            has_expired_cached_reset = False
            if same_email and self._last_weekly_pools:
                for ct in self._last_weekly_pools.values():
                    for r_iso in (ct[1], ct[3]):
                        if r_iso:
                            r_ts = parse_iso_timestamp(r_iso)
                            if r_ts is not None and r_ts <= now:
                                has_expired_cached_reset = True
                                break
                    if has_expired_cached_reset:
                        break
            need_summary_refresh = (
                (not same_email)
                or has_expired_cached_reset
                or (now - self._last_weekly_poll_ts >= summary_refresh_interval)
            )
            use_cached_overlay = not need_summary_refresh
            if need_summary_refresh:
                got_live_weekly = False
                got_cockpit_weekly = False
                if self._active_hub_port > 0 and self._active_hub_token:
                    got_live_weekly = self._poll_live_quota_summary(
                        self._active_hub_port,
                        self._active_hub_token,
                        info,
                        now_ts=now,
                    )
                if not got_live_weekly and self.cockpit_quota_db.is_file():
                    got_cockpit_weekly = bool(self._enrich_weekly_from_cockpit(info, live_email, now))
                if got_live_weekly or got_cockpit_weekly:
                    self._last_weekly_email = email_low
                    self._last_weekly_poll_ts = now
                    self._last_weekly_ok_ts = now
                    self._last_weekly_pools = {
                        pn: (
                            pl.weekly_pct,
                            pl.weekly_reset_at,
                            pl.five_hour_pct,
                            pl.five_hour_reset_at,
                            pl.weekly_fraction,
                            pl.five_hour_fraction,
                        )
                        for pn, pl in info.pools.items()
                    }
                else:
                    # Transient RPC failure: NEVER overwrite healthy same-email cache with weekly-clamped values!
                    # Keep fresh cache (<=120s) for fallback overlay and retry after a short 5s backoff.
                    if same_email and self._last_weekly_pools and self._last_weekly_ok_ts > 0.0 and (now - self._last_weekly_ok_ts) <= 120.0:
                        use_cached_overlay = True
                    else:
                        self._last_weekly_email = email_low
                        self._last_weekly_pools = {}
                        self._last_weekly_ok_ts = 0.0
                    self._last_weekly_poll_ts = now - summary_refresh_interval + 5.0
            if use_cached_overlay:
                for pn, cached_tup in self._last_weekly_pools.items():
                    wk_pct, wk_rst, fh_pct, fh_rst = cached_tup[:4]
                    wk_frac = cached_tup[4] if len(cached_tup) >= 6 else None
                    fh_frac = cached_tup[5] if len(cached_tup) >= 6 else None
                    # Ignore expired cached 5h cycle so a freshly reset 5h bucket is never reverted to stale %
                    fh_rst_expired = False
                    if fh_rst:
                        fh_rst_ts = parse_iso_timestamp(fh_rst)
                        if fh_rst_ts is not None and fh_rst_ts <= now:
                            fh_rst_expired = True
                    eff_fh_pct = None if fh_rst_expired else fh_pct
                    eff_fh_frac = None if fh_rst_expired else fh_frac
                    eff_fh_rst = None if fh_rst_expired else fh_rst
                    pool = info.pools.get(pn)
                    if pool is None and (wk_pct is not None or eff_fh_pct is not None):
                        pool = info.pools.setdefault(pn, QuotaPoolInfo(name=pn))
                    if pool is not None:
                        if wk_pct is not None:
                            pool.weekly_pct = wk_pct
                        if wk_frac is not None and pool.weekly_fraction is None:
                            pool.weekly_fraction = wk_frac
                        if wk_rst:
                            pool.weekly_reset_at = wk_rst
                        clamped_5h = _is_five_hour_clamped_by_weekly(
                            pool,
                            now,
                            summary_5h_pct=eff_fh_pct,
                            summary_5h_reset=eff_fh_rst,
                        )
                        if clamped_5h:
                            if eff_fh_pct is not None:
                                pool.five_hour_pct = eff_fh_pct
                                pool.five_hour_fraction = eff_fh_frac
                                if eff_fh_rst:
                                    pool.five_hour_reset_at = eff_fh_rst
                                elif _is_reset_beyond_five_hour_window(pool.five_hour_reset_at, now) or _is_reset_matching_weekly(
                                    pool.five_hour_reset_at, pool.weekly_reset_at
                                ):
                                    pool.five_hour_reset_at = None
                        else:
                            if pool.five_hour_pct is None and eff_fh_pct is not None:
                                pool.five_hour_pct = eff_fh_pct
                            if pool.five_hour_fraction is None and eff_fh_frac is not None:
                                pool.five_hour_fraction = eff_fh_frac
                            if not pool.five_hour_reset_at and eff_fh_rst:
                                pool.five_hour_reset_at = eff_fh_rst
            self._record_and_compute_quota_velocity(info, now, record_sample=True)
            self._sync_account_active_pool(info, active_family)
        elif info.online and info.pools:
            self._record_and_compute_quota_velocity(info, now, record_sample=True)
            self._sync_account_active_pool(info, active_family)

        self._last_probe_any_hub_pid_alive = bool(info.online or any_hub_pid_alive)
        self._last_probe_seq += 1
        self._last_probe_diag = {
            "err": "" if info.online else last_err_kind,
            "port": self._active_hub_port if info.online else last_err_port,
            "probes": http_probes_used,
            "files": hub_file_count,
            "any_alive": self._last_probe_any_hub_pid_alive,
        }
        return info

    def _poll_live_quota_summary(
        self,
        port: int,
        token: str,
        info: AccountQuotaInfo,
        *,
        timeout: float = 1.5,
        now_ts: Optional[float] = None,
    ) -> bool:
        """Query Antigravity's native localhost RetrieveUserQuotaSummary RPC for live weekly/5h pools."""
        if not (1 <= port <= 65535) or not token or ("\r" in token) or ("\n" in token):
            return False
        try:
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary",
                data=b"{}",
                headers={
                    "Content-Type": "application/json",
                    "x-codeium-csrf-token": token,
                    "Connect-Protocol-Version": "1",
                },
            )
            with facade_attr('_open_localhost_url', _open_localhost_url)(req, timeout=timeout) as resp:
                payload = json.loads(resp.read().decode("utf-8", errors="replace"))
        except (OSError, ValueError, urllib.error.URLError, http.client.HTTPException, json.JSONDecodeError):
            return False
        if not isinstance(payload, dict):
            return False
        root = payload.get("response") if isinstance(payload.get("response"), dict) else payload
        groups = root.get("groups")
        if not isinstance(groups, list):
            return False
        now_eff = float(now_ts if now_ts is not None else time.time())
        parsed_weekly: Dict[str, Tuple[Optional[float], Optional[float], Optional[str]]] = {}
        parsed_5h: Dict[str, Tuple[Optional[float], Optional[float], Optional[str]]] = {}
        for grp in groups:
            if not isinstance(grp, dict):
                continue
            g_name = str(grp.get("displayName", "") or "").lower()
            buckets = grp.get("buckets")
            if not isinstance(buckets, list):
                continue
            for bkt in buckets:
                if not isinstance(bkt, dict):
                    continue
                bid = str(bkt.get("bucketId", "") or "").lower()
                win = str(bkt.get("window", "") or "").lower()
                pool_name = ""
                if "gemini" in bid or "gemini" in g_name:
                    pool_name = "gemini"
                elif "3p" in bid or "claude" in g_name or "gpt" in g_name:
                    pool_name = "3p"
                if not pool_name:
                    continue
                is_weekly = (win == "weekly") or ("weekly" in bid)
                is_5h = (win == "5h") or ("5h" in bid)
                if not is_weekly and not is_5h:
                    continue
                frac = bkt.get("remainingFraction")
                pct_val: Optional[float] = None
                frac_val: Optional[float] = None
                if frac is not None and not isinstance(frac, bool):
                    try:
                        fval = float(frac)
                    except (TypeError, ValueError):
                        fval = None
                    if fval is not None and math.isfinite(fval):
                        frac_val = round(max(0.0, min(1.0, fval)), 8)
                        pct_val = round(frac_val * 100.0, 2)
                reset_iso = _normalize_reset_time(bkt.get("resetTime"))
                if pct_val is None and not reset_iso:
                    continue
                if is_weekly:
                    parsed_weekly[pool_name] = (pct_val, frac_val, reset_iso)
                elif is_5h:
                    parsed_5h[pool_name] = (pct_val, frac_val, reset_iso)

        # Apply weekly buckets first so 5h-clamping detection can compare against the live weekly bucket regardless of JSON order
        got_weekly = False
        for pool_name, (pct_val, frac_val, reset_iso) in parsed_weekly.items():
            pool = info.pools.setdefault(pool_name, QuotaPoolInfo(name=pool_name))
            if pct_val is not None:
                pool.weekly_pct = pct_val
                pool.weekly_fraction = frac_val
                got_weekly = True
            if reset_iso:
                pool.weekly_reset_at = reset_iso

        for pool_name, (pct_val, frac_val, reset_iso) in parsed_5h.items():
            pool = info.pools.setdefault(pool_name, QuotaPoolInfo(name=pool_name))
            clamped_5h = _is_five_hour_clamped_by_weekly(
                pool,
                now_eff,
                summary_5h_pct=pct_val,
                summary_5h_reset=reset_iso,
            )
            if pool.five_hour_pct is None or clamped_5h:
                if pct_val is not None:
                    pool.five_hour_pct = pct_val
                    pool.five_hour_fraction = frac_val
                    if reset_iso:
                        pool.five_hour_reset_at = reset_iso
                    elif clamped_5h and (
                        _is_reset_beyond_five_hour_window(pool.five_hour_reset_at, now_eff)
                        or _is_reset_matching_weekly(pool.five_hour_reset_at, pool.weekly_reset_at)
                    ):
                        pool.five_hour_reset_at = None
                elif (not clamped_5h) and reset_iso and not pool.five_hour_reset_at:
                    pool.five_hour_reset_at = reset_iso
            elif reset_iso and not pool.five_hour_reset_at:
                pool.five_hour_reset_at = reset_iso
        return got_weekly

    @staticmethod
    def _file_stamp_3(p: Path) -> Tuple[int, int, int]:
        try:
            st = p.stat()
            return (int(st.st_ino), int(st.st_size), int(st.st_mtime_ns))
        except OSError:
            return (0, 0, 0)

    def _enrich_weekly_from_cockpit(self, info: AccountQuotaInfo, raw_email: str, now: float) -> bool:
        cockpit_dir = self.cockpit_quota_db.parent
        acc_db = cockpit_dir / "antigravity_accounts.sqlite"
        accounts_json = cockpit_dir / "accounts.json"
        cockpit_wal = Path(str(self.cockpit_quota_db) + "-wal")
        acc_wal = Path(str(acc_db) + "-wal")
        email_low = (raw_email or "").lower()

        cache_key = (
            email_low,
            self._file_stamp_3(self.cockpit_quota_db),
            self._file_stamp_3(cockpit_wal),
            self._file_stamp_3(acc_db),
            self._file_stamp_3(acc_wal),
            self._file_stamp_3(accounts_json),
        )

        if self._cockpit_weekly_cache_key == cache_key:
            first_rows = self._cockpit_weekly_cache_rows
        else:
            bound_acc_id = ""
            acc_db_err = False
            # 1. Exact email match in Cockpit's read-only antigravity_accounts.sqlite
            if acc_db.is_file():
                try:
                    resolved_adb = acc_db.resolve().as_posix()
                    enc_adb = urllib.parse.quote(resolved_adb, safe="/:")
                    uri_adb = f"file:///{enc_adb}?mode=ro" if not enc_adb.startswith("/") else f"file://{enc_adb}?mode=ro"
                    aconn = sqlite3.connect(uri_adb, uri=True, timeout=0.3)
                    try:
                        row = aconn.execute(
                            "SELECT account_id FROM summaries WHERE LOWER(email) = LOWER(?) LIMIT 1",
                            (raw_email,),
                        ).fetchone()
                        if row and row[0]:
                            bound_acc_id = str(row[0])
                    finally:
                        aconn.close()
                except sqlite3.Error:
                    acc_db_err = True

            # 2. Exact email match in Cockpit accounts.json
            if not bound_acc_id and accounts_json.is_file():
                try:
                    data = json.loads(accounts_json.read_text(encoding="utf-8"))
                    for acc in data.get("accounts") or []:
                        if isinstance(acc, dict) and str(acc.get("email", "")).lower() == email_low:
                            bound_acc_id = str(acc.get("id") or acc.get("account_id") or "")
                            if bound_acc_id:
                                break
                except (OSError, json.JSONDecodeError):
                    pass

            first_rows = {}
            db_ok = not (acc_db_err and not bound_acc_id)
            # Never fall back to unrelated bindAccountId when email doesn't match (prevents cross-account pollution)
            if bound_acc_id:
                try:
                    resolved = self.cockpit_quota_db.resolve().as_posix()
                    encoded = urllib.parse.quote(resolved, safe="/:")
                    uri = f"file:///{encoded}?mode=ro" if not encoded.startswith("/") else f"file://{encoded}?mode=ro"
                    conn = sqlite3.connect(uri, uri=True, timeout=0.3)
                    try:
                        cur = conn.cursor()
                        cols = {str(r[1]).lower() for r in cur.execute("PRAGMA table_info(quota_observations)").fetchall()}
                        has_reset_col = "reset_at" in cols
                        has_pk_prefix = ("platform" in cols) and ("account_created_at" in cols)
                        metrics_4 = ("gemini-weekly", "gemini-5h", "3p-weekly", "3p-5h")
                        reset_expr = "reset_at" if has_reset_col else "NULL"

                        def _safe_obs_float(v: Any) -> float:
                            try:
                                return float(v or 0.0)
                            except (ValueError, TypeError):
                                return 0.0

                        if has_pk_prefix:
                            # Fast PK full-prefix path (WITHOUT ROWID native Cockpit schema: ~15ms vs ~400ms scan)
                            created_rows = [
                                r[0]
                                for r in cur.execute(
                                    "SELECT DISTINCT account_created_at FROM quota_observations "
                                    "WHERE platform = 'antigravity' AND account_id = ?",
                                    (bound_acc_id,),
                                ).fetchall()
                            ]
                            pk_sql = (
                                f"SELECT remaining, observed_at, {reset_expr} FROM quota_observations "
                                "WHERE platform = 'antigravity' AND account_id = ? AND account_created_at = ? AND metric = ? "
                                "ORDER BY observed_at DESC LIMIT 1"
                            )
                            for m_name in metrics_4:
                                best_row: Optional[Tuple[Any, float, Any]] = None
                                for ca in created_rows:
                                    r = cur.execute(pk_sql, (bound_acc_id, ca, m_name)).fetchone()
                                    if r is not None:
                                        obs_f = _safe_obs_float(r[1])
                                        if best_row is None or obs_f > best_row[1]:
                                            best_row = (r[0], obs_f, r[2])
                                if best_row is not None:
                                    first_rows[m_name] = best_row
                        else:
                            created_rows = []
                            # Legacy / simplified test schema fallback (WITHOUT ROWID safe: never reference rowid)
                            sel_sql = (
                                f"SELECT metric, remaining, observed_at, {reset_expr} FROM quota_observations "
                                "WHERE account_id = ? AND metric IN ('gemini-weekly','gemini-5h','3p-weekly','3p-5h') "
                                "ORDER BY observed_at DESC"
                            )
                            for row in cur.execute(sel_sql, (bound_acc_id,)):
                                m_name = str(row[0] or "")
                                if m_name and m_name not in first_rows:
                                    first_rows[m_name] = (row[1], _safe_obs_float(row[2]), row[3])
                                    if len(first_rows) >= 4:
                                        break

                        # Optional read-only velocity ring preheat (zero extra SQLite connections, <=32 rows within 2h)
                        acct_low_ph = (info.short_label or "").strip().lower()
                        if acct_low_ph and acct_low_ph not in ("离线", "离***", "offline", "unknown"):
                            def _ring_span_sec(pn: str) -> float:
                                r_dq = self._quota_sample_rings.get((acct_low_ph, pn))
                                if not r_dq or len(r_dq) < 2:
                                    return 0.0
                                return float(r_dq[-1][0] - r_dq[0][0])

                            need_pools = [pn for pn in ("gemini", "3p") if _ring_span_sec(pn) < 120.0]
                            if need_pools:
                                cutoff_2h = now - 7200.0
                                by_pool_ts: Dict[str, Dict[int, List[Any]]] = {}
                                raw_preheat: List[Tuple[str, Any, float, Any]] = []
                                if has_pk_prefix:
                                    ph_sql = (
                                        f"SELECT remaining, observed_at, {reset_expr} FROM quota_observations "
                                        "WHERE platform = 'antigravity' AND account_id = ? AND account_created_at = ? AND metric = ? "
                                        "ORDER BY observed_at DESC LIMIT 32"
                                    )
                                    for pn in need_pools:
                                        for kind in ("5h", "weekly"):
                                            m_name = f"{pn}-{kind}"
                                            for ca in created_rows:
                                                for pr in cur.execute(ph_sql, (bound_acc_id, ca, m_name)).fetchall():
                                                    raw_preheat.append((m_name, pr[0], _safe_obs_float(pr[1]), pr[2]))
                                else:
                                    ph_sql = (
                                        f"SELECT metric, remaining, observed_at, {reset_expr} FROM quota_observations "
                                        "WHERE account_id = ? AND metric IN ('gemini-weekly','gemini-5h','3p-weekly','3p-5h') "
                                        "ORDER BY observed_at DESC LIMIT 64"
                                    )
                                    for pr in cur.execute(ph_sql, (bound_acc_id,)).fetchall():
                                        raw_preheat.append((str(pr[0] or ""), pr[1], _safe_obs_float(pr[2]), pr[3]))

                                for m_name, rem_raw, obs_raw, rst_raw in raw_preheat:
                                    if rem_raw is None or "-" not in m_name:
                                        continue
                                    pn, kind = m_name.split("-", 1)
                                    if pn not in need_pools or kind not in ("5h", "weekly"):
                                        continue
                                    obs_sec = obs_raw / 1000.0 if obs_raw > 1e11 else obs_raw
                                    if not (cutoff_2h <= obs_sec <= now + 5.0):
                                        continue
                                    try:
                                        pct_f = float(rem_raw)
                                    except (TypeError, ValueError):
                                        continue
                                    if not math.isfinite(pct_f):
                                        continue
                                    pct_f = max(0.0, min(100.0, pct_f))
                                    rst_iso = _normalize_reset_time(rst_raw) or ""
                                    ts_bucket = int(round(obs_sec))
                                    slot_p = by_pool_ts.setdefault(pn, {}).setdefault(
                                        ts_bucket, [obs_sec, None, None, "", ""]
                                    )
                                    if kind == "5h":
                                        # Rows arrive newest-first (ORDER BY observed_at DESC): keep newest per second
                                        if slot_p[1] is None:
                                            slot_p[1] = round(pct_f, 6)
                                            if rst_iso:
                                                slot_p[3] = rst_iso
                                    else:
                                        if slot_p[2] is None:
                                            slot_p[2] = round(pct_f, 6)
                                            if rst_iso:
                                                slot_p[4] = rst_iso

                                for pn, ts_map in by_pool_ts.items():
                                    rkey = (acct_low_ph, pn)
                                    ring = self._quota_sample_rings.get(rkey)
                                    if ring is None:
                                        ring = deque(maxlen=180)
                                        self._quota_sample_rings[rkey] = ring
                                    self._quota_sample_rings.move_to_end(rkey)
                                    while len(self._quota_sample_rings) > 32:
                                        self._quota_sample_rings.popitem(last=False)
                                    existing_first_ts = ring[0][0] if ring else float("inf")
                                    pre_items = [
                                        (float(v[0]), v[1], v[2], str(v[3] or ""), str(v[4] or ""))
                                        for _, v in sorted(ts_map.items(), key=lambda kv: kv[0])
                                        if float(v[0]) < existing_first_ts
                                    ][-32:]
                                    if pre_items:
                                        merged_samples = (pre_items + list(ring))[-180:]
                                        ring.clear()
                                        ring.extend(merged_samples)
                    finally:
                        conn.close()
                except sqlite3.Error:
                    db_ok = False
            if db_ok:
                self._cockpit_weekly_cache_key = cache_key
                self._cockpit_weekly_cache_rows = first_rows

        stale_cutoff_sec = now - 7 * 86400
        got_weekly_cockpit = False
        for pool_name in ("gemini", "3p"):
            for kind in ("weekly", "5h"):
                row = first_rows.get(f"{pool_name}-{kind}")
                if row is None or row[0] is None:
                    continue
                obs_raw = float(row[1] or 0.0)
                obs_sec = obs_raw / 1000.0 if obs_raw > 1e11 else obs_raw
                if obs_sec and obs_sec < stale_cutoff_sec:
                    continue
                raw_pct = max(0.0, min(100.0, float(row[0])))
                val = round(raw_pct, 2)
                frac_hi = round(raw_pct / 100.0, 8)
                reset_iso = _normalize_reset_time(row[2])
                pool = info.pools.setdefault(pool_name, QuotaPoolInfo(name=pool_name))
                if kind == "weekly":
                    pool.weekly_pct = val
                    pool.weekly_fraction = frac_hi
                    got_weekly_cockpit = True
                    if reset_iso:
                        pool.weekly_reset_at = reset_iso
                else:
                    # 5h Cockpit observations expire much faster than weekly: reject expired reset windows
                    # and require fresh observation (<=30m) before overriding a live weekly-clamped 5h value,
                    # while keeping legacy fallback fill when pool.five_hour_pct is None.
                    rst_expired = False
                    if reset_iso:
                        r_ts = parse_iso_timestamp(reset_iso)
                        if r_ts is not None and r_ts <= now:
                            rst_expired = True
                    clamped_5h = _is_five_hour_clamped_by_weekly(
                        pool,
                        now,
                        summary_5h_pct=val,
                        summary_5h_reset=None if rst_expired else reset_iso,
                    )
                    if pool.five_hour_pct is None:
                        pool.five_hour_pct = val
                        pool.five_hour_fraction = frac_hi
                        if reset_iso and not rst_expired and not pool.five_hour_reset_at:
                            pool.five_hour_reset_at = reset_iso
                    elif clamped_5h:
                        if rst_expired or not (obs_sec and 0.0 <= (now - obs_sec) <= 1800.0):
                            continue
                        pool.five_hour_pct = val
                        pool.five_hour_fraction = frac_hi
                        if reset_iso:
                            pool.five_hour_reset_at = reset_iso
                        elif _is_reset_beyond_five_hour_window(pool.five_hour_reset_at, now) or _is_reset_matching_weekly(
                            pool.five_hour_reset_at, pool.weekly_reset_at
                        ):
                            pool.five_hour_reset_at = None
                    elif reset_iso and not rst_expired and not pool.five_hour_reset_at:
                        if obs_sec and (now - obs_sec) > 1800.0:
                            continue
                        pool.five_hour_reset_at = reset_iso
        return got_weekly_cockpit
