//! Read-only local conversation slot inventory monitor & 6-guard safe subagent cleaner.
//!
//! 1:1 Rust port of `core/slot_manager.py`:
//! - Strictly read-only inventory scanning (NEVER inspects `.db-shm` mtime; skips symlinks/reparse points).
//! - Conservative timestamp parsing on `conversation_summaries.db`.
//! - Permanent main conversation immunity + hard 30-minute protection age floor.
//! - 6-layer safety guards + Win32 named mutex (`Local\AntigravityMonitorSlotCleanupMutex_v1`).
//! - Recycle Bin path safety (`reparse`, `<248` char MAX_PATH tree check, registry `NukeOnDelete`,
//!   `SHQueryRecycleBinW`, `SHFileOperationW` double-null `pFrom`).
//! - Zero-dependency 512-byte POSIX ustar archive + pure-Rust FIPS 180-4 SHA-256 independent re-read verification.
//! - JSONL cleanup journal written ONLY when `read_only == false` and `dry_run == false`.

use crate::constants::{LEGACY_SLOT_CAP, MIN_PROTECT_AGE_MIN, SLOT_CLEANUP_MUTEX_NAME};
use crate::formatting::{epoch_to_iso_local, now_epoch_f64, parse_pbtxt_title, round_n};
use crate::models::{SlotCleanupResult, SlotConversationItem, SlotInventorySnapshot};
use crate::sqlite_reader::{read_summaries_db, SummaryDbRow};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const HASH_BUF_BYTES: usize = 64 * 1024;
const CACHE_TTL_SEC: f64 = 15.0;
const DIR_SIZE_CACHE_TTL_SEC: f64 = 300.0;
const ACTIVE_DIR_SIZE_CACHE_TTL_SEC: f64 = 8.0;
const MAX_DIR_TREE_FILES: usize = 4000;

const RECYCLE_UNAVAILABLE_MARKERS: &[&str] = &[
    "recycle_bin_disabled_on_volume",
    "recycle_bin_unavailable_on_volume",
    "path_exceeds_max_path_for_recycle",
    "recycle_unsupported_non_windows",
];

static IN_PROC_CLEAN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn iso_ts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i-u)^(\d{4}-\d{2}-\d{2})[T ](\d{2}:\d{2}:\d{2})(?:\.(\d+))?(Z|[+-]\d{2}:?\d{2})?$",
        )
        .unwrap()
    })
}

fn pure_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?-u)^\d+(?:\.\d+)?$").unwrap())
}

fn system_time_to_ns(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

fn system_time_to_sec(t: SystemTime) -> f64 {
    (system_time_to_ns(t) as f64) / 1_000_000_000.0
}

fn is_safe_cid(cid: &str) -> bool {
    !cid.is_empty() && !cid.contains('/') && !cid.contains('\\') && !cid.contains("..")
}

fn short_id(cid: &str) -> String {
    cid.chars().take(6).collect()
}

/// Detect POSIX/Windows symlinks as well as NTFS directory junctions / reparse points.
pub fn is_reparse_or_symlink(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn normalize_numeric_epoch(mut val: f64) -> Option<f64> {
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    if val >= 1e17 {
        val /= 1e9; // nanoseconds
    } else if val >= 1e14 {
        val /= 1e6; // microseconds
    } else if val >= 1e11 {
        val /= 1e3; // milliseconds
    }
    if val > 1e8 { Some(val) } else { None }
}

/// Parse `conversation_summaries.last_modified_time` conservatively (never underestimate recency).
pub fn parse_summary_timestamp_conservative(raw: &str, now_ts: f64) -> Option<f64> {
    let text = raw.trim();
    if text.is_empty()
        || text.eq_ignore_ascii_case("true")
        || text.eq_ignore_ascii_case("false")
    {
        return None;
    }
    if pure_num_re().is_match(text) {
        let val = text.parse::<f64>().ok()?;
        return normalize_numeric_epoch(val);
    }

    let caps = iso_ts_re().captures(text)?;
    let date_part = &caps[1];
    let time_part = &caps[2];
    let frac_part = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    let tz_part = caps.get(4).map(|m| m.as_str()).unwrap_or("");

    let frac_norm = if frac_part.is_empty() {
        String::new()
    } else {
        let take = frac_part.len().min(9);
        let mut s = String::with_capacity(10);
        s.push('.');
        s.push_str(&frac_part[..take]);
        while s.len() < 10 {
            s.push('0');
        }
        s
    };

    if !tz_part.is_empty() {
        let tz_u = tz_part.to_ascii_uppercase();
        let tz_norm = if tz_u == "Z" {
            "+00:00".to_string()
        } else if tz_u.len() == 5 && (tz_u.starts_with('+') || tz_u.starts_with('-')) {
            format!("{}:{}", &tz_u[..3], &tz_u[3..])
        } else {
            tz_u
        };
        let iso_full = format!("{date_part}T{time_part}{frac_norm}{tz_norm}");
        let dt = DateTime::parse_from_rfc3339(&iso_full).ok()?;
        return Some((dt.timestamp() as f64) + (dt.timestamp_subsec_nanos() as f64) / 1e9);
    }

    let naive_str = format!("{date_part}T{time_part}{frac_norm}");
    let ndt = NaiveDateTime::parse_from_str(&naive_str, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(&naive_str, "%Y-%m-%dT%H:%M:%S"))
        .ok()?;
    let dt_utc = Utc.from_utc_datetime(&ndt);
    let ts_utc = (dt_utc.timestamp() as f64) + (dt_utc.timestamp_subsec_nanos() as f64) / 1e9;
    let ts_local = Local
        .from_local_datetime(&ndt)
        .earliest()
        .map(|d| (d.timestamp() as f64) + (d.timestamp_subsec_nanos() as f64) / 1e9)
        .unwrap_or(ts_utc);

    let mut cands = Vec::with_capacity(2);
    if ts_utc <= now_ts + 120.0 {
        cands.push(ts_utc);
    }
    if ts_local <= now_ts + 120.0 {
        cands.push(ts_local);
    }
    if !cands.is_empty() {
        cands.into_iter().reduce(f64::max)
    } else {
        Some(ts_utc.min(ts_local))
    }
}

fn dir_tree_bytes(root_dir: &Path, max_files: usize) -> u64 {
    let Ok(root_meta) = fs::symlink_metadata(root_dir) else {
        return 0;
    };
    if !root_meta.is_dir() || is_reparse_or_symlink(root_dir) {
        return 0;
    }
    let mut total: u64 = 0;
    let mut seen: usize = 0;
    let mut stack = vec![root_dir.to_path_buf()];
    while let Some(cur_dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur_dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(meta) = ent.metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    continue;
                }
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                seen += 1;
                if seen > max_files {
                    return total;
                }
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn shm_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-shm");
    PathBuf::from(os)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LightStamp {
    conv_mt: i128,
    sum_mt: i128,
    sum_sz: u64,
    wal_mt: i128,
    wal_sz: u64,
    protect_age_min: i32,
    slot_cap: i32,
    warn_threshold: i32,
    alert_threshold: i32,
}

#[derive(Debug, Clone)]
struct DirSizeEntry {
    access_seq: u64,
    cached_at: Instant,
    dir_mtime_ns: i128,
    transcript_mtime_ns: i128,
    total_bytes: u64,
    transcript_size: u64,
}

/// Strictly read-only scanner for Antigravity's local conversation pool.
pub struct SlotInventoryScanner {
    conversations_dir: PathBuf,
    brain_dir: PathBuf,
    summaries_db_path: PathBuf,
    cached_snap: Option<SlotInventorySnapshot>,
    cached_key: Option<LightStamp>,
    cached_at: f64,
    dir_size_cache: HashMap<String, DirSizeEntry>,
    dir_size_cache_max: usize,
    access_seq: u64,
}

impl SlotInventoryScanner {
    pub fn new(conversations_dir: PathBuf, brain_dir: PathBuf, summaries_db_path: PathBuf) -> Self {
        Self {
            conversations_dir,
            brain_dir,
            summaries_db_path,
            cached_snap: None,
            cached_key: None,
            cached_at: 0.0,
            dir_size_cache: HashMap::new(),
            dir_size_cache_max: (LEGACY_SLOT_CAP as usize) + 128,
            access_seq: 0,
        }
    }

    pub fn invalidate_cache(&mut self) {
        self.cached_snap = None;
        self.cached_key = None;
        self.cached_at = 0.0;
        self.dir_size_cache.clear();
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    fn compute_light_stamp(
        &self,
        protect_age_min: i32,
        slot_cap: i32,
        warn_threshold: i32,
        alert_threshold: i32,
    ) -> LightStamp {
        let conv_mt = fs::metadata(&self.conversations_dir)
            .and_then(|m| m.modified())
            .map(system_time_to_ns)
            .unwrap_or(0);
        let (sum_mt, sum_sz) = fs::metadata(&self.summaries_db_path)
            .map(|m| {
                let mt = m.modified().map(system_time_to_ns).unwrap_or(0);
                (mt, m.len())
            })
            .unwrap_or((0, 0));
        let (wal_mt, wal_sz) = fs::metadata(wal_path_for(&self.summaries_db_path))
            .map(|m| {
                let mt = m.modified().map(system_time_to_ns).unwrap_or(0);
                (mt, m.len())
            })
            .unwrap_or((0, 0));
        LightStamp {
            conv_mt,
            sum_mt,
            sum_sz,
            wal_mt,
            wal_sz,
            protect_age_min,
            slot_cap,
            warn_threshold,
            alert_threshold,
        }
    }

    fn get_brain_dir_bytes(
        &mut self,
        cid: &str,
        brain_path: &Path,
        disk_age_min: f64,
        transcript_mtime_ns: i128,
        transcript_size: u64,
        force: bool,
    ) -> u64 {
        let Ok(dir_meta) = fs::symlink_metadata(brain_path) else {
            self.dir_size_cache.remove(cid);
            return 0;
        };
        if !dir_meta.is_dir() || is_reparse_or_symlink(brain_path) {
            self.dir_size_cache.remove(cid);
            return 0;
        }
        let is_active = disk_age_min < (MIN_PROTECT_AGE_MIN as f64);
        let ttl = if is_active {
            ACTIVE_DIR_SIZE_CACHE_TTL_SEC
        } else {
            DIR_SIZE_CACHE_TTL_SEC
        };
        let bypass_short_cache = force && is_active;
        let dir_mt_ns = dir_meta.modified().map(system_time_to_ns).unwrap_or(0);
        let now_inst = Instant::now();

        if !bypass_short_cache {
            if let Some(hit) = self.dir_size_cache.get(cid) {
                if now_inst.duration_since(hit.cached_at).as_secs_f64() < ttl {
                    if is_active {
                        let est = (hit.total_bytes as i128)
                            + ((transcript_size as i128) - (hit.transcript_size as i128));
                        let ret = est.max(0) as u64;
                        let seq = self.next_seq();
                        if let Some(e) = self.dir_size_cache.get_mut(cid) {
                            e.access_seq = seq;
                        }
                        return ret;
                    }
                    if hit.dir_mtime_ns == dir_mt_ns
                        && hit.transcript_mtime_ns == transcript_mtime_ns
                    {
                        let ret = hit.total_bytes;
                        let seq = self.next_seq();
                        if let Some(e) = self.dir_size_cache.get_mut(cid) {
                            e.access_seq = seq;
                        }
                        return ret;
                    }
                }
            }
        }

        let total = dir_tree_bytes(brain_path, MAX_DIR_TREE_FILES);
        let seq = self.next_seq();
        self.dir_size_cache.insert(
            cid.to_string(),
            DirSizeEntry {
                access_seq: seq,
                cached_at: Instant::now(),
                dir_mtime_ns: dir_mt_ns,
                transcript_mtime_ns,
                total_bytes: total,
                transcript_size,
            },
        );
        while self.dir_size_cache.len() > self.dir_size_cache_max {
            if let Some(oldest) = self
                .dir_size_cache
                .iter()
                .min_by_key(|(_, v)| v.access_seq)
                .map(|(k, _)| k.clone())
            {
                self.dir_size_cache.remove(&oldest);
            } else {
                break;
            }
        }
        total
    }

    #[allow(clippy::too_many_arguments)]
    pub fn scan(
        &mut self,
        now_ts: f64,
        protect_age_min: i32,
        slot_cap: i32,
        warn_threshold: i32,
        alert_threshold: i32,
        include_items: bool,
        force: bool,
    ) -> SlotInventorySnapshot {
        self.scan_ex(
            now_ts,
            protect_age_min,
            slot_cap,
            warn_threshold,
            alert_threshold,
            include_items,
            force,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn scan_ex(
        &mut self,
        now_ts: f64,
        protect_age_min: i32,
        slot_cap: i32,
        warn_threshold: i32,
        alert_threshold: i32,
        include_items: bool,
        force: bool,
        only_cleanable_dir_sizes: bool,
        preloaded_summaries: Option<(bool, &HashMap<String, SummaryDbRow>)>,
    ) -> SlotInventorySnapshot {
        let now = if now_ts > 0.0 && now_ts.is_finite() {
            now_ts
        } else {
            now_epoch_f64()
        };
        let eff_protect = protect_age_min.max(MIN_PROTECT_AGE_MIN);
        let cap = if slot_cap <= 0 { 0 } else { slot_cap.max(50) };
        let (warn_th, alert_th) = if cap > 0 {
            let wt = warn_threshold.min(cap - 5).max(10);
            let at = alert_threshold.min(cap).max(wt + 1);
            (wt, at)
        } else {
            (0, 0)
        };

        let stamp = self.compute_light_stamp(eff_protect, cap, warn_th, alert_th);
        if !include_items && !force {
            if let (Some(ref snap), Some(ref key)) = (&self.cached_snap, &self.cached_key) {
                if *key == stamp && (now - self.cached_at) < CACHE_TTL_SEC {
                    return snap.clone();
                }
            }
        }

        let mut db_entries: Vec<(String, PathBuf, u64, i128, f64)> = Vec::new();
        let mut wal_map: HashMap<String, (u64, i128, f64)> = HashMap::new();
        if self.conversations_dir.is_dir() {
            if let Ok(rd) = fs::read_dir(&self.conversations_dir) {
                for ent in rd.flatten() {
                    let Ok(meta) = ent.metadata() else {
                        continue;
                    };
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        continue;
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            continue;
                        }
                    }
                    let name = ent.file_name().to_string_lossy().into_owned();
                    let sz = meta.len();
                    let mt_opt = meta.modified().ok();
                    let mt_ns = mt_opt.map(system_time_to_ns).unwrap_or(0);
                    let mt_sec = mt_opt.map(system_time_to_sec).unwrap_or(0.0);
                    if let Some(cid) = name.strip_suffix(".db") {
                        if !cid.is_empty() {
                            db_entries.push((cid.to_string(), ent.path(), sz, mt_ns, mt_sec));
                        }
                    } else if let Some(cid) = name.strip_suffix(".db-wal") {
                        if !cid.is_empty() {
                            wal_map.insert(cid.to_string(), (sz, mt_ns, mt_sec));
                        }
                    }
                }
            }
        }

        let base_cap = if cap > 0 { cap } else { LEGACY_SLOT_CAP } as usize;
        self.dir_size_cache_max = db_entries
            .len()
            .max(base_cap)
            .saturating_add(64)
            .clamp(256, 512);

        let owned_summaries: Option<(bool, HashMap<String, SummaryDbRow>)> = if preloaded_summaries.is_none() {
            Some(read_summaries_db(&self.summaries_db_path))
        } else {
            None
        };
        let (summary_ok, sum_map): (bool, &HashMap<String, SummaryDbRow>) = match preloaded_summaries {
            Some((ok, m)) => (ok, m),
            None => {
                let (ok, ref m) = owned_summaries.as_ref().unwrap();
                (*ok, m)
            }
        };

        let mut main_cnt: usize = 0;
        let mut prot_sub_cnt: usize = 0;
        let mut clean_cnt: usize = 0;
        let mut clean_bytes: u64 = 0;
        let mut clean30_cnt: usize = 0;
        let mut clean30_bytes: u64 = 0;
        let mut unknown_cnt: usize = 0;
        let mut total_bytes: u64 = 0;
        let mut items_out: Vec<SlotConversationItem> = Vec::new();

        for (cid, _db_path, db_sz, db_mt_ns, db_mt_sec) in &db_entries {
            let db_sz = *db_sz;
            let db_mt_ns = *db_mt_ns;
            let mut real_mt = *db_mt_sec;

            // NEVER inspect .db-shm mtime (read-only scans / LS mmap refreshes touch .db-shm on hundreds of old DBs!)
            let (wal_sz, wal_mt_ns) = if let Some(&(wsz, wns, wsec)) = wal_map.get(cid) {
                if wsz > 0 && wsec > real_mt {
                    real_mt = wsec;
                }
                (wsz, wns)
            } else {
                (0, 0)
            };

            let tr_path = self
                .brain_dir
                .join(cid)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            let mut tr_sz: u64 = 0;
            let mut tr_mt_ns: i128 = 0;
            if let Ok(tmeta) = fs::symlink_metadata(&tr_path) {
                tr_sz = tmeta.len();
                tr_mt_ns = tmeta.modified().map(system_time_to_ns).unwrap_or(0);
                let t_mt = tmeta.modified().map(system_time_to_sec).unwrap_or(0.0);
                if t_mt > real_mt {
                    real_mt = t_mt;
                }
            }

            let disk_age_min = ((now - real_mt) / 60.0).max(0.0);
            let mut est_bytes = db_sz.saturating_add(wal_sz).saturating_add(tr_sz);
            if include_items && !only_cleanable_dir_sizes {
                let bp = self.brain_dir.join(cid);
                let brain_bytes =
                    self.get_brain_dir_bytes(cid, &bp, disk_age_min, tr_mt_ns, tr_sz, force);
                est_bytes = db_sz.saturating_add(wal_sz).saturating_add(brain_bytes);
            }

            let info: Option<&SummaryDbRow> = if summary_ok { sum_map.get(cid) } else { None };
            let Some(info) = info else {
                unknown_cnt += 1;
                total_bytes = total_bytes.saturating_add(est_bytes);
            if include_items {
                    items_out.push(SlotConversationItem {
                        conversation_id: cid.clone(),
                        short_id: short_id(cid),
                        category: "unknown".to_string(),
                        title: String::new(),
                        agent_name: String::new(),
                        parent_conversation_id: String::new(),
                        step_count: 0,
                        status: String::new(),
                        not_fully_idle: 0,
                        disk_bytes: est_bytes,
                        last_active_ts: real_mt,
                        age_min: round_n(disk_age_min, 1),
                        cleanable_at_30m: false,
                        protect_reason: if summary_ok {
                            "摘要库无登记（保守保护）".to_string()
                        } else {
                            "摘要库暂不可读（保守保护）".to_string()
                        },
                        db_size: db_sz,
                        db_mtime_ns: db_mt_ns,
                        wal_size: wal_sz,
                        wal_mtime_ns: wal_mt_ns,
                        transcript_size: tr_sz,
                        transcript_mtime_ns: tr_mt_ns,
                    });
                }
                continue;
            };

            let is_sub = !info.agent_name.is_empty()
                || !info.parent_conversation_id.is_empty()
                || info.nesting_depth > 0;
            let sum_ts = parse_summary_timestamp_conservative(&info.last_modified_time, now);
            let eff_ts = sum_ts.map_or(real_mt, |st| real_mt.max(st));
            let eff_age_min = ((now - eff_ts) / 60.0).max(0.0);
            let sum_age_min = sum_ts.map_or(0.0, |st| ((now - st) / 60.0).max(0.0));
            // Require BOTH disk real activity age and summary last_modified_time age to exceed threshold
            let min_age_min = if sum_ts.is_some() {
                disk_age_min.min(sum_age_min)
            } else {
                0.0
            };

            let (cat, c30, reason) = if !is_sub {
                main_cnt += 1;
                ("main", false, "主对话（永久保护）".to_string())
            } else {
                let idle_ok =
                    info.status == "CASCADE_RUN_STATUS_IDLE" && info.not_fully_idle == 0;
                let untitled_ok = info.title.is_empty();
                let c30_val =
                    idle_ok && untitled_ok && min_age_min >= (MIN_PROTECT_AGE_MIN as f64);
                if c30_val {
                    clean30_cnt += 1;
                    clean30_bytes = clean30_bytes.saturating_add(est_bytes);
                }
                if c30_val && min_age_min >= (eff_protect as f64) {
                    if include_items && only_cleanable_dir_sizes {
                        let bp = self.brain_dir.join(cid);
                        let brain_bytes = self.get_brain_dir_bytes(
                            cid,
                            &bp,
                            disk_age_min,
                            tr_mt_ns,
                            tr_sz,
                            force,
                        );
                        est_bytes = db_sz.saturating_add(wal_sz).saturating_add(brain_bytes);
                    }
                    clean_cnt += 1;
                    clean_bytes = clean_bytes.saturating_add(est_bytes);
                    (
                        "cleanable_sub",
                        c30_val,
                        format!("已结束闲置 · {}分钟前", min_age_min as i64),
                    )
                } else {
                    prot_sub_cnt += 1;
                    let r = if !idle_ok {
                        let st_lbl = if info.status.is_empty() {
                            "ACTIVE"
                        } else {
                            &info.status
                        };
                        format!("运行中/未完全空闲 ({st_lbl})")
                    } else if !untitled_ok {
                        "具名对话（保守保护）".to_string()
                    } else if min_age_min < (MIN_PROTECT_AGE_MIN as f64) {
                        format!("30m 硬下限保护中 ({}分钟前)", min_age_min as i64)
                    } else {
                        format!("{eff_protect}m 保护期内 ({}分钟前)", min_age_min as i64)
                    };
                    ("protected_sub", c30_val, r)
                }
            };

            total_bytes = total_bytes.saturating_add(est_bytes);
            if include_items {
                items_out.push(SlotConversationItem {
                    conversation_id: cid.clone(),
                    short_id: short_id(cid),
                    category: cat.to_string(),
                    title: info.title.clone(),
                    agent_name: info.agent_name.clone(),
                    parent_conversation_id: info.parent_conversation_id.clone(),
                    step_count: info.step_count,
                    status: info.status.clone(),
                    not_fully_idle: info.not_fully_idle,
                    disk_bytes: est_bytes,
                    last_active_ts: eff_ts,
                    age_min: round_n(eff_age_min, 1),
                    cleanable_at_30m: c30,
                    protect_reason: reason,
                    db_size: db_sz,
                    db_mtime_ns: db_mt_ns,
                    wal_size: wal_sz,
                    wal_mtime_ns: wal_mt_ns,
                    transcript_size: tr_sz,
                    transcript_mtime_ns: tr_mt_ns,
                });
            }
        }

        let total_db = db_entries.len();
        let pinned_floor = total_db.saturating_sub(clean30_cnt);
        let (remaining, main_at_risk, status, risk_msg) = if cap <= 0 {
            (0i32, false, "ok".to_string(), String::new())
        } else {
            let cap_usize = cap as usize;
            let warn_usize = warn_th as usize;
            let alert_usize = alert_th as usize;
            let remaining = (cap - (total_db as i32)).max(0);
            let pinned_30m_sub = pinned_floor
                .saturating_sub(main_cnt)
                .saturating_sub(unknown_cnt);
            let cap_floor_margin = (((cap as f64) * 0.06).round() as usize).clamp(5, 30);
            let near_cap_margin = (((cap as f64) * 0.03).round() as usize).clamp(3, 15);
            let mar = summary_ok
                && ((total_db >= alert_usize && pinned_floor >= alert_usize)
                    || (total_db >= cap_usize.saturating_sub(near_cap_margin) && clean30_cnt == 0)
                    || (pinned_floor >= cap_usize.saturating_sub(cap_floor_margin)));
            if !summary_ok {
                let st = if total_db >= warn_usize { "warn" } else { "ok" };
                let msg = if total_db >= warn_usize {
                    format!(
                        "本机槽位 {total_db}/{cap}，但 conversation_summaries.db 暂不可读，已保守暂停自动识别清理"
                    )
                } else {
                    String::new()
                };
                (remaining, false, st.to_string(), msg)
            } else if mar {
                let mut parts = vec![format!("主对话 {main_cnt}")];
                if pinned_30m_sub > 0 {
                    parts.push(format!("30m内保护子代理 {pinned_30m_sub}"));
                }
                if unknown_cnt > 0 {
                    parts.push(format!("未知 {unknown_cnt}"));
                }
                let msg = format!(
                    "已撞 30m 保护下限！不可清基底 {pinned_floor}/{cap}（{}），重启 Antigravity 可能裁删老主对话，请先备份或归档主对话",
                    parts.join(" / ")
                );
                (remaining, true, "main_at_risk".to_string(), msg)
            } else if total_db >= alert_usize {
                (
                    remaining,
                    false,
                    "danger".to_string(),
                    format!(
                        "本机槽位已达 {total_db}/{cap}，建议尽快让位 {clean_cnt} 条历史子代理防重启裁剪"
                    ),
                )
            } else if total_db >= warn_usize {
                (
                    remaining,
                    false,
                    "warn".to_string(),
                    format!(
                        "本机槽位 {total_db}/{cap} 偏高，当前有 {clean_cnt} 条超过 {eff_protect} 分钟的子代理可安全让位"
                    ),
                )
            } else {
                (remaining, false, "ok".to_string(), String::new())
            }
        };

        if include_items {
            items_out.sort_by(|a, b| b.last_active_ts.total_cmp(&a.last_active_ts));
        }

        let snap = SlotInventorySnapshot {
            observed_at: now,
            cap,
            total_db,
            remaining_slots: remaining,
            main_count: main_cnt,
            protected_sub_count: prot_sub_cnt,
            cleanable_sub_count: clean_cnt,
            cleanable_bytes: clean_bytes,
            cleanable_30m_count: clean30_cnt,
            cleanable_30m_bytes: clean30_bytes,
            unknown_count: unknown_cnt,
            pinned_floor_count: pinned_floor,
            protect_age_min: eff_protect,
            status,
            main_at_risk,
            risk_message: risk_msg,
            summary_db_ok: summary_ok,
            summary_db_error: if summary_ok {
                String::new()
            } else {
                "conversation_summaries.db 缺失或暂不可读".to_string()
            },
            total_bytes,
            items: items_out,
            last_auto_clean_summary: String::new(),
        };

        if !include_items {
            self.cached_snap = Some(snap.clone());
            self.cached_key = Some(stamp);
            self.cached_at = now;
        }
        snap
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 (zero external crate dependencies)
// ---------------------------------------------------------------------------

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c,
        0x1f83_d9ab, 0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1,
        0x923f_82a4, 0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
        0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786,
        0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147,
        0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
        0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
        0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a,
        0x5b9c_ca4f, 0x682e_6ff3, 0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
        0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for word in self.state {
            for b in word.to_be_bytes() {
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
        out
    }
}

fn sha256_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut fh = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_BUF_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = fh.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hasher.finalize_hex(), total))
}

// ---------------------------------------------------------------------------
// Zero-dependency 512-byte POSIX ustar writer + PAX long-path fallback + verifier
// ---------------------------------------------------------------------------

fn split_ustar_path(arcname: &str) -> Option<(&str, &str)> {
    let bytes = arcname.as_bytes();
    if bytes.len() <= 100 {
        return Some(("", arcname));
    }
    if bytes.len() > 255 {
        return None;
    }
    for (idx, &b) in bytes.iter().enumerate().rev() {
        if b == b'/' && idx > 0 && idx <= 155 && (bytes.len() - idx - 1) <= 100 {
            return Some((&arcname[..idx], &arcname[idx + 1..]));
        }
    }
    None
}

const MAX_USTAR_FILE_SIZE: u64 = 0o77_777_777_777;
const MAX_PAX_HEADER_BYTES: u64 = 64 * 1024;

fn build_ustar_header(
    prefix: &str,
    name: &str,
    size: u64,
    mtime: u64,
    typeflag: u8,
) -> std::io::Result<[u8; 512]> {
    if size > MAX_USTAR_FILE_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file_too_large_for_ustar",
        ));
    }
    let mut hdr = [0u8; 512];
    let nb = name.as_bytes();
    let nlen = nb.len().min(100);
    hdr[..nlen].copy_from_slice(&nb[..nlen]);

    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");

    let size_oct = format!("{size:011o}\0");
    hdr[124..136].copy_from_slice(&size_oct.as_bytes()[..12]);

    let mtime_clamped = mtime.min(MAX_USTAR_FILE_SIZE);
    let mtime_oct = format!("{mtime_clamped:011o}\0");
    hdr[136..148].copy_from_slice(&mtime_oct.as_bytes()[..12]);

    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;

    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let pb = prefix.as_bytes();
    let plen = pb.len().min(155);
    hdr[345..345 + plen].copy_from_slice(&pb[..plen]);

    let chksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let chk_str = format!("{chksum:06o}\0 ");
    hdr[148..156].copy_from_slice(&chk_str.as_bytes()[..8]);
    Ok(hdr)
}

fn encode_pax_path_record(path: &str) -> Vec<u8> {
    let tail = format!(" path={path}\n");
    let mut total_len = tail.len() + 1;
    loop {
        let candidate = format!("{total_len}{tail}");
        if candidate.len() == total_len {
            return candidate.into_bytes();
        }
        total_len = candidate.len();
    }
}

fn write_tar_padded_bytes<W: Write>(w: &mut W, payload: &[u8]) -> std::io::Result<()> {
    w.write_all(payload)?;
    let rem = payload.len() % 512;
    if rem != 0 {
        let pad = [0u8; 512];
        w.write_all(&pad[..512 - rem])?;
    }
    Ok(())
}

fn write_tar_file_entry<W: Write>(
    w: &mut W,
    src_path: &Path,
    arcname: &str,
    expected_size: u64,
    mtime: u64,
) -> std::io::Result<()> {
    let (prefix, name) = match split_ustar_path(arcname) {
        Some((p, n)) => (p.to_string(), n.to_string()),
        None => {
            let pax_payload = encode_pax_path_record(arcname);
            let pax_hdr = build_ustar_header("", "PaxHeader", pax_payload.len() as u64, mtime, b'x')?;
            w.write_all(&pax_hdr)?;
            write_tar_padded_bytes(w, &pax_payload)?;
            let tail_ascii: String = arcname
                .bytes()
                .rev()
                .take(80)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(|b| if b.is_ascii_graphic() { b as char } else { '_' })
                .collect();
            (String::new(), format!("pax_{tail_ascii}"))
        }
    };

    let hdr = build_ustar_header(&prefix, &name, expected_size, mtime, b'0')?;
    w.write_all(&hdr)?;

    let mut fh = File::open(src_path)?;
    let mut buf = vec![0u8; HASH_BUF_BYTES];
    let mut written: u64 = 0;
    loop {
        let n = fh.read(&mut buf)?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])?;
        written = written.saturating_add(n as u64);
    }
    if written != expected_size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("source_size_changed:{arcname}"),
        ));
    }
    let rem = (written % 512) as usize;
    if rem != 0 {
        let pad = [0u8; 512];
        w.write_all(&pad[..512 - rem])?;
    }
    Ok(())
}

fn parse_octal_field(field: &[u8]) -> Result<u64, String> {
    let s = String::from_utf8_lossy(field);
    let trimmed = s.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).map_err(|_| format!("invalid_octal:{trimmed}"))
}

fn read_cstr_field(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn parse_pax_path_override(payload: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(payload);
    for line in text.lines() {
        if let Some((_, rest)) = line.split_once(' ') {
            if let Some(p) = rest.strip_prefix("path=") {
                return Some(p.to_string());
            }
        }
    }
    None
}

fn verify_ustar_archive(
    tar_path: &Path,
    expected: &HashMap<String, (String, u64)>,
) -> Result<(), String> {
    let file = File::open(tar_path).map_err(|e| format!("tar_open_failed:{e}"))?;
    let mut r = BufReader::new(file);
    let mut hdr = [0u8; 512];
    let mut seen: HashSet<String> = HashSet::new();
    let mut pax_path_override: Option<String> = None;
    let mut buf = vec![0u8; HASH_BUF_BYTES];

    loop {
        match r.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("tar_read_hdr_failed:{e}")),
        }
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let stored_chk = parse_octal_field(&hdr[148..156])?;
        let mut calc_chk: u64 = 0;
        for (i, &b) in hdr.iter().enumerate() {
            if (148..156).contains(&i) {
                calc_chk += b' ' as u64;
            } else {
                calc_chk += b as u64;
            }
        }
        if stored_chk != calc_chk {
            return Err("tar_header_checksum_mismatch".to_string());
        }

        let size = parse_octal_field(&hdr[124..136])?;
        let typeflag = hdr[156];
        let name = read_cstr_field(&hdr[0..100]);
        let prefix = read_cstr_field(&hdr[345..500]);
        let pad_bytes = ((512 - (size % 512)) % 512) as i64;

        if typeflag == b'x' {
            if size > MAX_PAX_HEADER_BYTES {
                return Err("tar_pax_header_too_large".to_string());
            }
            let mut pax_buf = vec![0u8; size as usize];
            r.read_exact(&mut pax_buf)
                .map_err(|e| format!("tar_read_pax_failed:{e}"))?;
            if pad_bytes > 0 {
                r.seek(SeekFrom::Current(pad_bytes))
                    .map_err(|e| format!("tar_seek_pad_failed:{e}"))?;
            }
            pax_path_override = parse_pax_path_override(&pax_buf);
            continue;
        }

        if typeflag == b'0' || typeflag == 0 {
            let arcname = pax_path_override.take().unwrap_or_else(|| {
                if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                }
            });
            let Some((exp_hex, exp_sz)) = expected.get(&arcname) else {
                return Err(format!("tar_unexpected_member:{arcname}"));
            };
            let mut hasher = Sha256::new();
            let mut remaining = size;
            while remaining > 0 {
                let to_read = (remaining as usize).min(buf.len());
                r.read_exact(&mut buf[..to_read])
                    .map_err(|e| format!("tar_read_body_failed:{arcname}:{e}"))?;
                hasher.update(&buf[..to_read]);
                remaining -= to_read as u64;
            }
            if pad_bytes > 0 {
                r.seek(SeekFrom::Current(pad_bytes))
                    .map_err(|e| format!("tar_seek_pad_failed:{e}"))?;
            }
            let got_hex = hasher.finalize_hex();
            if size != *exp_sz || got_hex != *exp_hex {
                return Err(format!("tar_sha256_mismatch:{arcname}"));
            }
            seen.insert(arcname);
        } else {
            pax_path_override = None;
            let skip = (size as i64) + pad_bytes;
            if skip > 0 {
                r.seek(SeekFrom::Current(skip))
                    .map_err(|e| format!("tar_skip_failed:{e}"))?;
            }
        }
    }

    if seen.len() != expected.len() {
        return Err(format!(
            "tar_missing_members:{}",
            expected.len().saturating_sub(seen.len())
        ));
    }
    Ok(())
}

fn collect_brain_files_safe(
    root: &Path,
    brain_dir: &Path,
    out: &mut Vec<(PathBuf, String)>,
) -> bool {
    let Ok(rd) = fs::read_dir(root) else {
        return false;
    };
    let mut subdirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if is_reparse_or_symlink(&p) {
            return false;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            return false;
        };
        if meta.is_dir() {
            subdirs.push(p);
        } else if meta.is_file() {
            files.push(p);
        }
    }
    subdirs.sort();
    files.sort();
    for fp in files {
        let Ok(rel) = fp.strip_prefix(brain_dir) else {
            return false;
        };
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        out.push((fp, format!("brain/{rel_posix}")));
    }
    for d in subdirs {
        if !collect_brain_files_safe(&d, brain_dir, out) {
            return false;
        }
    }
    true
}

fn archive_candidates_to_tar(
    tar_path: &Path,
    conv_dir: &Path,
    brain_dir: &Path,
    candidates: &[SlotConversationItem],
) -> (bool, String, Vec<SlotConversationItem>) {
    if let Some(parent) = tar_path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return (false, format!("tar_archive_failed:{}", crate::formatting::sanitize_local_paths(&e.to_string())), Vec::new());
        }
    }
    let uniq = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        "{}.tmp.{}.{:06x}",
        tar_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("archive.tar"),
        std::process::id(),
        uniq & 0xFF_FFFF
    );
    let tmp_tar = tar_path.with_file_name(tmp_name);
    let mut expected: HashMap<String, (String, u64)> = HashMap::new();
    let mut packed_items: Vec<SlotConversationItem> = Vec::new();

    let pack_res: Result<(), String> = (|| {
        let fh = File::create(&tmp_tar).map_err(|e| format!("{e}"))?;
        let mut w = BufWriter::new(fh);

        for item in candidates {
            let cid = &item.conversation_id;
            if !is_safe_cid(cid) {
                continue;
            }
            let db_src = conv_dir.join(format!("{cid}.db"));
            let wal_src = conv_dir.join(format!("{cid}.db-wal"));
            let bp = brain_dir.join(cid);
            if is_reparse_or_symlink(&db_src)
                || is_reparse_or_symlink(&wal_src)
                || is_reparse_or_symlink(&bp)
            {
                continue;
            }
            let mut item_files: Vec<(PathBuf, String)> = Vec::new();
            let mut bad_item = false;

            for (src, arc) in [
                (&db_src, format!("conversations/{cid}.db")),
                (&wal_src, format!("conversations/{cid}.db-wal")),
            ] {
                if src.exists() {
                    if is_reparse_or_symlink(src) || !src.is_file() {
                        bad_item = true;
                        break;
                    }
                    item_files.push((src.clone(), arc));
                }
            }
            if !bad_item && bp.exists() {
                if is_reparse_or_symlink(&bp) || !bp.is_dir() {
                    bad_item = true;
                } else if !collect_brain_files_safe(&bp, brain_dir, &mut item_files) {
                    bad_item = true;
                }
            }
            if bad_item || item_files.is_empty() {
                continue;
            }

            let mut item_hashes: Vec<(PathBuf, String, String, u64, u64)> = Vec::new();
            let mut hash_ok = true;
            for (fp, arc) in item_files {
                let mtime = fs::symlink_metadata(&fp)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                match sha256_file(&fp) {
                    Ok((digest, sz)) => item_hashes.push((fp, arc, digest, sz, mtime)),
                    Err(_) => {
                        hash_ok = false;
                        break;
                    }
                }
            }
            if !hash_ok {
                continue;
            }

            for (fp, arc, digest, sz, mtime) in item_hashes {
                write_tar_file_entry(&mut w, &fp, &arc, sz, mtime).map_err(|e| format!("{e}"))?;
                expected.insert(arc, (digest, sz));
            }
            packed_items.push(item.clone());
        }

        // Write two 512-byte zero blocks (POSIX ustar EOF marker)
        let eof_blocks = [0u8; 1024];
        w.write_all(&eof_blocks).map_err(|e| format!("{e}"))?;
        w.flush().map_err(|e| format!("{e}"))?;
        let inner = w.into_inner().map_err(|e| format!("{e}"))?;
        let _ = inner.sync_all();
        Ok(())
    })();

    if let Err(e) = pack_res {
        let _ = fs::remove_file(&tmp_tar);
        return (false, format!("tar_archive_failed:{e}"), Vec::new());
    }
    if packed_items.is_empty() {
        let _ = fs::remove_file(&tmp_tar);
        return (true, String::new(), Vec::new());
    }

    if let Err(e) = verify_ustar_archive(&tmp_tar, &expected) {
        let _ = fs::remove_file(&tmp_tar);
        return (false, format!("tar_archive_failed:{e}"), Vec::new());
    }

    if let Err(e) = fs::rename(&tmp_tar, tar_path) {
        let _ = fs::remove_file(&tmp_tar);
        return (false, format!("tar_archive_failed:{e}"), Vec::new());
    }
    (true, String::new(), packed_items)
}

// ---------------------------------------------------------------------------
// Win32 cross-process named mutex + Recycle Bin safety chain
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn normalize_win32_abs_path(target: &Path) -> String {
    let abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        env::current_dir().unwrap_or_default().join(target)
    };
    let s = abs.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    }
}

fn extract_windows_drive(abs_path: &str) -> Option<String> {
    let b = abs_path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        Some(abs_path[..2].to_string())
    } else {
        None
    }
}

fn has_nested_reparse_or_symlink(target: &Path) -> bool {
    if is_reparse_or_symlink(target) {
        return true;
    }
    let Ok(meta) = fs::symlink_metadata(target) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let mut stack = vec![target.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            return true;
        };
        for ent_res in rd {
            let Ok(ent) = ent_res else {
                return true;
            };
            let p = ent.path();
            if is_reparse_or_symlink(&p) {
                return true;
            }
            let Ok(m) = fs::symlink_metadata(&p) else {
                return true;
            };
            if m.is_dir() {
                stack.push(p);
            }
        }
    }
    false
}

fn max_tree_path_len(abs_path: &str) -> usize {
    let mut max_len = abs_path.encode_utf16().count();
    let root = Path::new(abs_path);
    if !root.is_dir() {
        return max_len;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let dir_len = dir.to_string_lossy().encode_utf16().count();
        if dir_len > max_len {
            max_len = dir_len;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            return usize::MAX;
        };
        for ent_res in rd {
            let Ok(ent) = ent_res else {
                return usize::MAX;
            };
            let p = ent.path();
            let plen = p.to_string_lossy().encode_utf16().count();
            if plen > max_len {
                max_len = plen;
            }
            if !is_reparse_or_symlink(&p) {
                match fs::symlink_metadata(&p) {
                    Ok(m) if m.is_dir() => stack.push(p),
                    Ok(_) => {}
                    Err(_) => return usize::MAX,
                }
            }
        }
    }
    max_len
}

#[cfg(windows)]
fn is_volume_recycle_bin_nuke_enabled(abs_path: &str) -> bool {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeNameForVolumeMountPointW;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_VALUE_TYPE,
    };

    let Some(drive) = extract_windows_drive(abs_path) else {
        return false;
    };
    let mount_w = to_wide_null(&format!("{drive}\\"));
    let mut vol_buf = [0u16; 128];
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(
            mount_w.as_ptr(),
            vol_buf.as_mut_ptr(),
            vol_buf.len() as u32,
        )
    };
    if ok == 0 {
        return false;
    }
    let nul_pos = vol_buf.iter().position(|&c| c == 0).unwrap_or(vol_buf.len());
    let vol_str = String::from_utf16_lossy(&vol_buf[..nul_pos]);
    let trimmed = vol_str.trim_matches('\\');
    let Some(vol_guid) = trimmed.rsplit("Volume").next() else {
        return false;
    };
    if !vol_guid.starts_with('{') {
        return false;
    }
    let subkey = format!(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{vol_guid}"
    );
    let subkey_w = to_wide_null(&subkey);
    let val_w = to_wide_null("NukeOnDelete");

    let mut hkey: HKEY = std::ptr::null_mut();
    let rc_open = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if rc_open != ERROR_SUCCESS || hkey.is_null() {
        return false;
    }
    let mut reg_type: REG_VALUE_TYPE = 0;
    let mut data = [0u8; 4];
    let mut data_len: u32 = 4;
    let rc_query = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null(),
            &mut reg_type,
            data.as_mut_ptr(),
            &mut data_len,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if rc_query == ERROR_SUCCESS && reg_type == REG_DWORD && data_len == 4 {
        u32::from_le_bytes(data) != 0
    } else {
        false
    }
}

#[cfg(windows)]
fn win32_recycle_path(target: &Path) -> (bool, String) {
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, SHQueryRecycleBinW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI,
        FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW, SHQUERYRBINFO,
    };

    if has_nested_reparse_or_symlink(target) {
        return (false, "refuse_reparse_or_symlink".to_string());
    }
    let abs_str = normalize_win32_abs_path(target);
    if !Path::new(&abs_str).exists() {
        return (true, String::new());
    }
    if max_tree_path_len(&abs_str) >= 248 {
        return (false, "path_exceeds_max_path_for_recycle".to_string());
    }
    if is_volume_recycle_bin_nuke_enabled(&abs_str) {
        return (false, "recycle_bin_disabled_on_volume".to_string());
    }

    if let Some(drive) = extract_windows_drive(&abs_str) {
        let root_w = to_wide_null(&format!("{drive}\\"));
        let mut rb_info = SHQUERYRBINFO {
            cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
            i64Size: 0,
            i64NumItems: 0,
        };
        let hr = unsafe { SHQueryRecycleBinW(root_w.as_ptr(), &mut rb_info) };
        if hr != 0 {
            return (false, "recycle_bin_unavailable_on_volume".to_string());
        }
    }

    // pFrom MUST be double-null terminated for SHFileOperationW
    let p_from: Vec<u16> = abs_str.encode_utf16().chain([0u16, 0u16]).collect();
    let mut op = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: p_from.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 || op.fAnyOperationsAborted != 0 {
        return (
            false,
            format!(
                "SHFileOperationW rc={rc} aborted={}",
                op.fAnyOperationsAborted != 0
            ),
        );
    }
    if Path::new(&abs_str).exists() {
        return (false, "still_exists_after_recycle".to_string());
    }
    (true, String::new())
}

#[cfg(not(windows))]
fn win32_recycle_path(_target: &Path) -> (bool, String) {
    (false, "recycle_unsupported_non_windows".to_string())
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(
        lpMutexAttributes: *const std::ffi::c_void,
        bInitialOwner: i32,
        lpName: *const u16,
    ) -> windows_sys::Win32::Foundation::HANDLE;
}

#[cfg(windows)]
struct CrossProcCleanupMutex {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl CrossProcCleanupMutex {
    fn try_acquire() -> Result<Option<Self>, ()> {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        let name_w = to_wide_null(SLOT_CLEANUP_MUTEX_NAME);
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name_w.as_ptr()) };
        if handle.is_null() {
            // Fail-closed: if CreateMutexW fails (e.g. ERROR_ACCESS_DENIED across privilege boundary), never delete without lock!
            return Err(());
        }
        let res = unsafe { WaitForSingleObject(handle, 0) };
        if res == WAIT_OBJECT_0 || res == WAIT_ABANDONED {
            Ok(Some(Self { handle }))
        } else {
            unsafe {
                CloseHandle(handle);
            }
            Err(())
        }
    }
}

#[cfg(windows)]
impl Drop for CrossProcCleanupMutex {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::ReleaseMutex;
        if !self.handle.is_null() {
            unsafe {
                ReleaseMutex(self.handle);
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(not(windows))]
struct CrossProcCleanupMutex;

#[cfg(not(windows))]
impl CrossProcCleanupMutex {
    fn try_acquire() -> Result<Option<Self>, ()> {
        Ok(Some(Self))
    }
}

// ---------------------------------------------------------------------------
// 6-guard safe cleanup engine
// ---------------------------------------------------------------------------

fn has_local_user_or_title_guard(conv_dir: &Path, brain_dir: &Path, cid: &str) -> bool {
    if let Some(parent) = conv_dir.parent() {
        let ann_path = parent.join("annotations").join(format!("{cid}.pbtxt"));
        if ann_path.is_file() {
            if is_reparse_or_symlink(&ann_path) {
                return true;
            }
            let mut buf = Vec::new();
            match File::open(&ann_path).and_then(|f| f.take(4096).read_to_end(&mut buf)) {
                Ok(_) => {
                    if !parse_pbtxt_title(&buf).is_empty() {
                        return true;
                    }
                }
                Err(_) => {
                    // Fail-closed: file exists on disk but unreadable right now -> protect from deletion!
                    return true;
                }
            }
        }
    }
    let tr_path = brain_dir
        .join(cid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    if tr_path.is_file() {
        if is_reparse_or_symlink(&tr_path) {
            return true;
        }
        let mut head = Vec::new();
        match File::open(&tr_path).and_then(|f| f.take(65_536).read_to_end(&mut head)) {
            Ok(_) => {
                if head.windows(15).any(|w| w == b"\"USER_EXPLICIT\"") {
                    return true;
                }
            }
            Err(_) => {
                // Fail-closed: transcript exists but locked/unreadable -> protect from deletion!
                return true;
            }
        }
    }
    false
}

fn remove_single_path(target: &Path, mode: &str) -> (bool, String) {
    if has_nested_reparse_or_symlink(target) {
        return (false, "refuse_reparse_or_symlink".to_string());
    }
    if !target.exists() {
        return (true, String::new());
    }
    if mode == "recycle" {
        return win32_recycle_path(target);
    }
    let res = if target.is_dir() {
        fs::remove_dir_all(target)
    } else {
        fs::remove_file(target)
    };
    match res {
        Ok(()) => (true, String::new()),
        Err(e) => (false, e.to_string()),
    }
}

fn append_journal(journal_path: &Path, entry: &serde_json::Value) {
    if journal_path.as_os_str().is_empty() {
        return;
    }
    if let Some(parent) = journal_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut fh) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(journal_path)
    {
        if let Ok(line) = serde_json::to_string(entry) {
            let _ = writeln!(fh, "{line}");
        }
    }
}

/// Clean completed old subagents under 6-layer safety guards.
///
/// - Enforces hard 30-minute protection floor (`protect_age_min.max(30)`).
/// - Permanent immunity for main conversations, active/non-idle subagents, named items,
///   items missing from `conversation_summaries.db`, or items with local title / `USER_EXPLICIT`.
/// - Acquires in-process lock and cross-process Win32 named mutex (`Local\AntigravityMonitorSlotCleanupMutex_v1`).
/// - Writes JSONL audit journal ONLY when `read_only == false` and `dry_run == false`.
#[allow(clippy::too_many_arguments)]
pub fn clean_old_subagents(
    conversations_dir: &Path,
    brain_dir: &Path,
    summaries_db_path: &Path,
    journal_path: &Path,
    protect_age_min: i32,
    mode: &str,
    archive_dir: &str,
    trigger: &str,
    dry_run: bool,
    read_only: bool,
) -> SlotCleanupResult {
    let started = now_epoch_f64();
    let eff_protect = protect_age_min.max(MIN_PROTECT_AGE_MIN);
    let clean_mode = match mode {
        "recycle" | "archive" | "delete" => mode,
        _ => "recycle",
    };

    if read_only && !dry_run {
        return SlotCleanupResult {
            started_at: started,
            finished_at: now_epoch_f64(),
            trigger: trigger.to_string(),
            mode: clean_mode.to_string(),
            protect_age_min: eff_protect,
            dry_run,
            error: "read_only_mode".to_string(),
            ..SlotCleanupResult::default()
        };
    }

    #[cfg(not(windows))]
    if clean_mode == "recycle" {
        return SlotCleanupResult {
            started_at: started,
            finished_at: now_epoch_f64(),
            trigger: trigger.to_string(),
            mode: clean_mode.to_string(),
            protect_age_min: eff_protect,
            dry_run,
            error: "recycle_unsupported_on_this_os".to_string(),
            ..SlotCleanupResult::default()
        };
    }

    let lock = IN_PROC_CLEAN_LOCK.get_or_init(|| Mutex::new(()));
    let Ok(_in_proc_guard) = lock.try_lock() else {
        return SlotCleanupResult {
            started_at: started,
            finished_at: now_epoch_f64(),
            trigger: trigger.to_string(),
            mode: clean_mode.to_string(),
            protect_age_min: eff_protect,
            dry_run,
            error: "cleanup_already_running".to_string(),
            ..SlotCleanupResult::default()
        };
    };

    let _cross_guard = if !dry_run && !read_only {
        match CrossProcCleanupMutex::try_acquire() {
            Ok(g) => g,
            Err(()) => {
                return SlotCleanupResult {
                    started_at: started,
                    finished_at: now_epoch_f64(),
                    trigger: trigger.to_string(),
                    mode: clean_mode.to_string(),
                    protect_age_min: eff_protect,
                    dry_run,
                    error: "cleanup_already_running_other_process".to_string(),
                    ..SlotCleanupResult::default()
                };
            }
        }
    } else {
        None
    };

    // Guard 1: Authoritative read-only scan via conversation_summaries.db
    let mut scanner = SlotInventoryScanner::new(
        conversations_dir.to_path_buf(),
        brain_dir.to_path_buf(),
        summaries_db_path.to_path_buf(),
    );
    let inv = scanner.scan_ex(started, eff_protect, 0, 380, 450, true, true, true, None);
    if !inv.summary_db_ok {
        return SlotCleanupResult {
            started_at: started,
            finished_at: now_epoch_f64(),
            trigger: trigger.to_string(),
            mode: clean_mode.to_string(),
            protect_age_min: eff_protect,
            dry_run,
            remaining_db_count: inv.total_db,
            error: "conversation_summaries_db_unavailable".to_string(),
            ..SlotCleanupResult::default()
        };
    }

    // Guard 2: Only completed, untitled subagents strictly older than eff_protect (>= 30m), oldest first
    let mut candidates: Vec<SlotConversationItem> = inv
        .items
        .into_iter()
        .filter(|it| it.category == "cleanable_sub")
        .collect();
    candidates.sort_by(|a, b| a.last_active_ts.total_cmp(&b.last_active_ts));

    let mut res = SlotCleanupResult {
        started_at: started,
        finished_at: started,
        trigger: trigger.to_string(),
        mode: clean_mode.to_string(),
        protect_age_min: eff_protect,
        dry_run,
        candidate_count: candidates.len(),
        remaining_db_count: inv.total_db,
        ..SlotCleanupResult::default()
    };

    let conv_dir = fs::canonicalize(conversations_dir)
        .unwrap_or_else(|_| conversations_dir.to_path_buf());
    let brain_root = fs::canonicalize(brain_dir).unwrap_or_else(|_| brain_dir.to_path_buf());

    // Guard 3: Local annotations/<cid>.pbtxt title + transcript USER_EXPLICIT defense (applied before dry_run too!)
    let mut safe_candidates = Vec::with_capacity(candidates.len());
    for item in candidates {
        if has_local_user_or_title_guard(&conv_dir, &brain_root, &item.conversation_id) {
            res.skipped_changed_count += 1;
            continue;
        }
        safe_candidates.push(item);
    }
    let mut candidates = safe_candidates;
    res.candidate_count = candidates.len();

    if candidates.is_empty() || dry_run {
        if dry_run {
            res.freed_bytes = candidates.iter().map(|it| it.disk_bytes).sum();
        }
        res.finished_at = now_epoch_f64();
        return res;
    }

    // Guard 4: Archive mode atomically packs 512B ustar + SHA-256 independent re-read verification
    let mut archive_tar_str = String::new();
    if clean_mode == "archive" {
        let arch_trimmed = archive_dir.trim();
        if arch_trimmed.is_empty() {
            res.error = "archive_dir_not_configured".to_string();
            res.finished_at = now_epoch_f64();
            return res;
        }
        let arch_root = PathBuf::from(arch_trimmed);
        if let Some(drive) = extract_windows_drive(arch_trimmed) {
            let root_probe = PathBuf::from(format!("{drive}\\"));
            if !root_probe.exists() {
                res.error = format!("archive_drive_missing:{drive}");
                res.finished_at = now_epoch_f64();
                return res;
            }
        }
        let stamp_s = Local
            .timestamp_opt(started.floor() as i64, 0)
            .single()
            .map(|dt| dt.format("%Y%m%d_%H%M%S").to_string())
            .unwrap_or_else(|| "00000000_000000".to_string());
        let uniq = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed) & 0xFF_FFFF;
        let tar_path = arch_root.join(format!(
            "subagents_archive_{stamp_s}_{eff_protect}m_{}items_{uniq:06x}.tar",
            candidates.len()
        ));
        let (ok_tar, tar_err, packed_items) =
            archive_candidates_to_tar(&tar_path, &conv_dir, &brain_root, &candidates);
        if !ok_tar {
            res.error = tar_err;
            res.finished_at = now_epoch_f64();
            return res;
        }
        if packed_items.is_empty() {
            res.skipped_locked_count += candidates.len();
            res.finished_at = now_epoch_f64();
            return res;
        }
        let skipped_during_tar = candidates.len().saturating_sub(packed_items.len());
        res.skipped_locked_count += skipped_during_tar;
        candidates = packed_items;
        archive_tar_str = tar_path.to_string_lossy().into_owned();
        res.archive_path = archive_tar_str.clone();
    }

    // Guard 5: Second live re-verification pass immediately prior to removal
    let (ok_live, live_sum) = read_summaries_db(summaries_db_path);
    if !ok_live {
        res.error = "live_summary_recheck_failed".to_string();
        res.finished_at = now_epoch_f64();
        return res;
    }

    let remove_mode = if clean_mode == "archive" {
        "delete"
    } else {
        clean_mode
    };
    let check_now = now_epoch_f64();
    let mut brain_fail_count: usize = 0;

    for item in candidates {
        let cid = &item.conversation_id;
        if !is_safe_cid(cid) {
            res.skipped_changed_count += 1;
            continue;
        }
        let Some(live_info) = live_sum.get(cid) else {
            res.skipped_changed_count += 1;
            continue;
        };
        let is_sub = !live_info.agent_name.is_empty()
            || !live_info.parent_conversation_id.is_empty()
            || live_info.nesting_depth > 0;
        if !is_sub
            || !live_info.title.is_empty()
            || live_info.status != "CASCADE_RUN_STATUS_IDLE"
            || live_info.not_fully_idle != 0
        {
            res.skipped_changed_count += 1;
            continue;
        }
        let live_sum_ts =
            parse_summary_timestamp_conservative(&live_info.last_modified_time, check_now);
        if live_sum_ts
            .map(|ts| ((check_now - ts) / 60.0).max(0.0) < (eff_protect as f64))
            .unwrap_or(true)
        {
            res.skipped_changed_count += 1;
            continue;
        }

        // Unresolved child paths checked for boundary containment & reparse/symlink safety
        let db_path = conv_dir.join(format!("{cid}.db"));
        let wal_path = wal_path_for(&db_path);
        let shm_path = shm_path_for(&db_path);
        let bp_path = brain_root.join(cid);
        if db_path.parent() != Some(conv_dir.as_path())
            || wal_path.parent() != Some(conv_dir.as_path())
            || shm_path.parent() != Some(conv_dir.as_path())
            || bp_path.parent() != Some(brain_root.as_path())
            || is_reparse_or_symlink(&db_path)
            || is_reparse_or_symlink(&wal_path)
            || is_reparse_or_symlink(&shm_path)
            || is_reparse_or_symlink(&bp_path)
        {
            res.skipped_changed_count += 1;
            continue;
        }

        // Verify source files did not mutate or vanish since planning
        match fs::symlink_metadata(&db_path) {
            Ok(cur_db) => {
                let mt = cur_db.modified().map(system_time_to_ns).unwrap_or(0);
                if cur_db.len() != item.db_size || mt != item.db_mtime_ns {
                    res.skipped_changed_count += 1;
                    continue;
                }
            }
            Err(_) => {
                res.skipped_changed_count += 1;
                continue;
            }
        }

        if wal_path.exists() {
            match fs::symlink_metadata(&wal_path) {
                Ok(cur_wal) => {
                    let mt = cur_wal.modified().map(system_time_to_ns).unwrap_or(0);
                    if cur_wal.len() != item.wal_size
                        || (cur_wal.len() > 0 && mt != item.wal_mtime_ns)
                    {
                        res.skipped_changed_count += 1;
                        continue;
                    }
                }
                Err(_) => {
                    res.skipped_changed_count += 1;
                    continue;
                }
            }
        } else if item.wal_size > 0 {
            res.skipped_changed_count += 1;
            continue;
        }

        let tr_path = bp_path
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if tr_path.exists() {
            if is_reparse_or_symlink(&tr_path) {
                res.skipped_changed_count += 1;
                continue;
            }
            match fs::symlink_metadata(&tr_path) {
                Ok(cur_tr) => {
                    let mt = cur_tr.modified().map(system_time_to_ns).unwrap_or(0);
                    if cur_tr.len() != item.transcript_size || mt != item.transcript_mtime_ns {
                        res.skipped_changed_count += 1;
                        continue;
                    }
                }
                Err(_) => {
                    res.skipped_changed_count += 1;
                    continue;
                }
            }
        } else if item.transcript_size > 0 {
            res.skipped_changed_count += 1;
            continue;
        }

        // Guard 6: Remove/recycle `.db` FIRST to probe active Windows file handle locks cleanly
        let (ok_db, err_db) = remove_single_path(&db_path, remove_mode);
        if !ok_db {
            if !err_db.is_empty() {
                res.last_skip_reason = err_db.clone();
            }
            if RECYCLE_UNAVAILABLE_MARKERS
                .iter()
                .any(|m| err_db.contains(m))
            {
                res.skipped_recycle_unavailable_count += 1;
            } else {
                res.skipped_locked_count += 1;
            }
            continue;
        }

        // Best-effort remove/recycle .db-wal, .db-shm and brain/<cid>/
        let mut freed_this = item.db_size;
        for (aux, aux_sz) in [(&wal_path, item.wal_size), (&shm_path, 0u64)] {
            if aux.exists() && !is_reparse_or_symlink(aux) {
                let (ok_aux, _) = remove_single_path(aux, remove_mode);
                if ok_aux {
                    freed_this = freed_this.saturating_add(aux_sz);
                }
            }
        }
        let brain_expected = item
            .disk_bytes
            .saturating_sub(item.db_size)
            .saturating_sub(item.wal_size);
        if bp_path.exists() && bp_path.is_dir() && !is_reparse_or_symlink(&bp_path) {
            let (ok_bp, _) = remove_single_path(&bp_path, remove_mode);
            if ok_bp {
                freed_this = freed_this.saturating_add(brain_expected);
            } else {
                brain_fail_count += 1;
            }
        } else {
            freed_this = freed_this.saturating_add(brain_expected);
        }

        res.removed_count += 1;
        res.freed_bytes = res.freed_bytes.saturating_add(freed_this);
        res.removed_cids.push(cid.clone());
    }

    let post_cnt = if conv_dir.is_dir() {
        fs::read_dir(&conv_dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| {
                        let p = e.path();
                        !is_reparse_or_symlink(&p)
                            && fs::symlink_metadata(&p)
                                .map(|m| m.is_file())
                                .unwrap_or(false)
                            && e.file_name().to_string_lossy().ends_with(".db")
                    })
                    .count()
            })
            .unwrap_or_else(|_| inv.total_db.saturating_sub(res.removed_count))
    } else {
        0
    };
    res.remaining_db_count = post_cnt;
    res.finished_at = now_epoch_f64();

    if !read_only {
        let entry = serde_json::json!({
            "at": epoch_to_iso_local(res.finished_at),
            "trigger": trigger,
            "mode": clean_mode,
            "protect_age_min": eff_protect,
            "candidates": res.candidate_count,
            "removed": res.removed_count,
            "freed_bytes": res.freed_bytes,
            "skipped_locked": res.skipped_locked_count,
            "skipped_recycle_unavailable": res.skipped_recycle_unavailable_count,
            "skipped_changed": res.skipped_changed_count,
            "last_skip_reason": res.last_skip_reason,
            "brain_remove_failed": brain_fail_count,
            "remaining_db": res.remaining_db_count,
            "archive_path": crate::formatting::sanitize_local_paths(&archive_tar_str),
        });
        append_journal(journal_path, &entry);
    }

    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formatting::epoch_to_iso_utc;
    use rusqlite::{params, Connection};

    #[test]
    fn sha256_nist_vectors() {
        let h_empty = Sha256::new().finalize_hex();
        assert_eq!(
            h_empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h_abc = Sha256::new();
        h_abc.update(b"abc");
        assert_eq!(
            h_abc.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn ustar_archive_pack_and_sha256_verify() {
        let td = env::temp_dir().join(format!("agy_ustar_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        let conv_dir = td.join("conversations");
        let brain_dir = td.join("brain");
        let arch_dir = td.join("archives");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::create_dir_all(brain_dir.join("sub_tar_1").join(".system_generated").join("logs"))
            .unwrap();
        fs::create_dir_all(&arch_dir).unwrap();

        fs::write(conv_dir.join("sub_tar_1.db"), b"sqlite-fake-payload-1234567890").unwrap();
        fs::write(
            brain_dir
                .join("sub_tar_1")
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl"),
            b"{\"type\":\"PLANNER_RESPONSE\"}\n",
        )
        .unwrap();

        let item = SlotConversationItem {
            conversation_id: "sub_tar_1".to_string(),
            category: "cleanable_sub".to_string(),
            ..SlotConversationItem::default()
        };
        let tar_path = arch_dir.join("test.tar");
        let (ok, err, packed) = archive_candidates_to_tar(&tar_path, &conv_dir, &brain_dir, &[item]);
        assert!(ok, "archive failed: {err}");
        assert_eq!(packed.len(), 1);
        assert!(tar_path.is_file());
        // Verify ustar magic at offset 257..263
        let raw = fs::read(&tar_path).unwrap();
        assert!(raw.len() >= 1536);
        assert_eq!(&raw[257..263], b"ustar\0");

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn six_guards_30m_hard_floor_and_read_only_journal() {
        let td = env::temp_dir().join(format!("agy_slot_guards_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        let conv_dir = td.join("conversations");
        let brain_dir = td.join("brain");
        let ann_dir = td.join("annotations");
        let sum_db = td.join("conversation_summaries.db");
        let journal = td.join("logs").join("journal.jsonl");
        let arch_dir = td.join("archives");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::create_dir_all(&brain_dir).unwrap();
        fs::create_dir_all(&ann_dir).unwrap();
        fs::create_dir_all(&arch_dir).unwrap();

        let now = now_epoch_f64();
        let scan_now = now + 10_800.0; // +3h so freshly created test files have disk_age = 180m
        let old_ts_iso = epoch_to_iso_utc(scan_now - 7200.0); // 120m before scan_now
        let fresh_ts_iso = epoch_to_iso_utc(scan_now - 600.0); // 10m before scan_now (<30m floor)

        let conn = Connection::open(&sum_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                step_count INTEGER,
                last_modified_time TEXT,
                status TEXT,
                agent_name TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER,
                not_fully_idle INTEGER
            );",
        )
        .unwrap();
        // 1. Main conversation -> permanent immunity
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, '', 10, ?2, 'CASCADE_RUN_STATUS_IDLE', '', '', 0, 0)",
            params!["main_old", old_ts_iso],
        ).unwrap();
        // 2. Subagent active -> protected
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, '', 5, ?2, 'CASCADE_RUN_STATUS_RUNNING', 'research', 'main_old', 1, 1)",
            params!["sub_running", old_ts_iso],
        ).unwrap();
        // 3. Subagent 10m old -> protected by 30m hard floor even when protect_age_min=1!
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, '', 5, ?2, 'CASCADE_RUN_STATUS_IDLE', 'research', 'main_old', 1, 0)",
            params!["sub_fresh", fresh_ts_iso],
        ).unwrap();
        // 4. Subagent with local pbtxt title -> protected by Guard 3
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, '', 5, ?2, 'CASCADE_RUN_STATUS_IDLE', 'research', 'main_old', 1, 0)",
            params!["sub_titled_ann", old_ts_iso],
        ).unwrap();
        // 5. Subagent with USER_EXPLICIT in transcript -> protected by Guard 3
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, '', 5, ?2, 'CASCADE_RUN_STATUS_IDLE', 'research', 'main_old', 1, 0)",
            params!["sub_user_exp", old_ts_iso],
        ).unwrap();
        drop(conn);

        for cid in ["main_old", "sub_running", "sub_fresh", "sub_titled_ann", "sub_user_exp"] {
            fs::write(conv_dir.join(format!("{cid}.db")), b"dbcontent").unwrap();
        }
        fs::write(ann_dir.join("sub_titled_ann.pbtxt"), b"title: \"Keep Me\"").unwrap();
        let uexp_logs = brain_dir
            .join("sub_user_exp")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&uexp_logs).unwrap();
        fs::write(
            uexp_logs.join("transcript.jsonl"),
            b"{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\"}\n",
        )
        .unwrap();

        // Scan with protect_age_min=1 -> clamped to 30m hard floor!
        let mut scanner =
            SlotInventoryScanner::new(conv_dir.clone(), brain_dir.clone(), sum_db.clone());
        let inv = scanner.scan(scan_now, 1, 500, 380, 450, true, true);
        assert_eq!(inv.protect_age_min, 30);
        assert_eq!(inv.main_count, 1);
        assert!(inv.items.iter().any(|i| i.conversation_id == "main_old" && i.category == "main"));
        assert!(inv.items.iter().any(|i| i.conversation_id == "sub_running" && i.category == "protected_sub"));
        assert!(inv.items.iter().any(|i| {
            i.conversation_id == "sub_fresh"
                && i.category == "protected_sub"
                && i.protect_reason.contains("30m")
        }));
        assert!(has_local_user_or_title_guard(&conv_dir, &brain_dir, "sub_titled_ann"));
        assert!(has_local_user_or_title_guard(&conv_dir, &brain_dir, "sub_user_exp"));
        assert!(!has_local_user_or_title_guard(&conv_dir, &brain_dir, "sub_fresh"));

        // Verify read_only=true blocks execution and never writes journal
        let ro_res = clean_old_subagents(
            &conv_dir,
            &brain_dir,
            &sum_db,
            &journal,
            5,
            "delete",
            "",
            "test",
            false,
            true,
        );
        assert_eq!(ro_res.protect_age_min, 30);
        assert_eq!(ro_res.error, "read_only_mode");
        assert!(!journal.exists());

        // Verify conservative timestamp rejects bad/boolean/date-only strings
        assert!(parse_summary_timestamp_conservative("true", now).is_none());
        assert!(parse_summary_timestamp_conservative("2026-12-08", now).is_none());
        assert!(parse_summary_timestamp_conservative("2026-12-08T10:00:00.123456789Z", now).is_some());
        assert!(parse_summary_timestamp_conservative("1795210000123", now).is_some());

        let _ = fs::remove_dir_all(&td);
    }
}
