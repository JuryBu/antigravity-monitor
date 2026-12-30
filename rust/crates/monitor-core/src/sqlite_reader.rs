//! Read-only SQLite + Protobuf telemetry extractor for Antigravity databases.
//!
//! 1:1 Rust port of `core/sqlite_reader.py` plus summary DB and `state.vscdb` title readers.
//! Strictly read-only: opens via URI `?mode=ro` (NEVER `immutable=1`), disables mmap,
//! bounds SQLite page cache, and NEVER inspects `.db-shm` mtime.

use crate::formatting::compute_clean_step_tps;
use crate::models::{ConversationDbStats, GenMetrics};
use crate::protobuf::{
    decode_base64_relaxed, parse_pb_duration, parse_pb_map, pb_all_bytes, pb_first_bytes,
    pb_first_string, pb_first_varint,
};
use rusqlite::{params, types::ValueRef, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STATS_CACHE_CAP: usize = 96;
const FULL_CACHE_CAP: usize = 8;
const FULL_CACHE_TTL_SEC: f64 = 60.0;
const DEFAULT_TAIL_ROWS: i64 = 32;

#[derive(Debug, Clone, Default)]
pub struct SummaryDbRow {
    pub conversation_id: String,
    pub title: String,
    pub step_count: i64,
    pub last_modified_time: String,
    pub status: String,
    pub agent_name: String,
    pub parent_conversation_id: String,
    pub nesting_depth: i32,
    pub not_fully_idle: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TailRowSig {
    idx: i64,
    len: i64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

#[derive(Debug, Clone)]
struct StatsCacheEntry {
    access_seq: u64,
    combined_key: String,
    stats: ConversationDbStats,
}

#[derive(Debug, Clone)]
struct FullCacheEntry {
    access_seq: u64,
    last_access: Instant,
    combined_key: String,
    db_ino: u128,
    total_row_count: i64,
    min_idx: Option<i64>,
    last_raw_idx: Option<i64>,
    tail_sig: Vec<TailRowSig>,
    gens: Arc<[GenMetrics]>,
}

/// Percent-encode a POSIX path identically to Python `urllib.parse.quote(path, safe="/:")`.
fn percent_encode_sqlite_posix_path(posix_path: &str) -> String {
    let mut out = String::with_capacity(posix_path.len() + 16);
    for b in posix_path.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/' | b':');
        if safe {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Build a SQLite read-only URI `file:///{percent_encoded_posix}?mode=ro` (never `immutable=1`).
fn build_sqlite_ro_uri(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir().unwrap_or_default().join(path)
        }
    });
    let raw = abs.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let posix = stripped.replace('\\', "/");
    let encoded = percent_encode_sqlite_posix_path(&posix);
    if encoded.starts_with('/') {
        format!("file://{encoded}?mode=ro")
    } else {
        format!("file:///{encoded}?mode=ro")
    }
}

/// Open a SQLite database strictly read-only via URI (`?mode=ro`, never `immutable=1`).
pub fn open_sqlite_readonly(path: &Path, timeout_ms: u64) -> rusqlite::Result<Connection> {
    let uri = build_sqlite_ro_uri(path);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&uri, flags)?;
    conn.busy_timeout(Duration::from_millis(timeout_ms))?;
    let _ = conn.execute_batch("PRAGMA mmap_size = 0; PRAGMA cache_size = -512;");
    Ok(conn)
}

/// Extract token counts, TTFT, streaming TPS, retry error, model label, and shard tag
/// Extract token counts, TTFT, streaming TPS, retry error, model label, and shard tag
/// from one `gen_metadata` protobuf blob (1:1 with `core/sqlite_reader.py`, zero-copy borrowed).
pub fn parse_gen_metadata_row(idx: i64, blob: &[u8]) -> Option<GenMetrics> {
    if blob.is_empty() {
        return None;
    }
    let top = parse_pb_map(blob);
    let m1_bytes = pb_first_bytes(&top, 1)?;
    let m1 = parse_pb_map(m1_bytes);

    let usage_b = pb_first_bytes(&m1, 4);
    let ttft_b = pb_first_bytes(&m1, 11);
    let stream_b = pb_first_bytes(&m1, 12);
    let m9_b = pb_first_bytes(&m1, 9);
    let retries = pb_all_bytes(&m1, 17);
    let m20_entries = pb_all_bytes(&m1, 20);
    let m21_s = pb_first_string(&m1, 21);
    let m19_s = pb_first_string(&m1, 19);
    let top21_s = pb_first_string(&top, 21);
    let top19_s = pb_first_string(&top, 19);

    Some(build_gen_metrics_from_fields(
        idx,
        usage_b,
        ttft_b,
        stream_b,
        m9_b,
        &retries,
        &m20_entries,
        m21_s,
        m19_s,
        top21_s,
        top19_s,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_gen_metrics_from_fields(
    idx: i64,
    usage_b: Option<&[u8]>,
    ttft_b: Option<&[u8]>,
    stream_b: Option<&[u8]>,
    m9_b: Option<&[u8]>,
    retries: &[&[u8]],
    m20_entries: &[&[u8]],
    m21_s: Option<String>,
    m19_s: Option<String>,
    top21_s: Option<String>,
    top19_s: Option<String>,
) -> GenMetrics {
    let usage = usage_b.map(parse_pb_map).unwrap_or_default();

    let uncached_in = pb_first_varint(&usage, 2).unwrap_or(0) as i64;
    let total_out = pb_first_varint(&usage, 3).unwrap_or(0) as i64;
    let cached_in = pb_first_varint(&usage, 5).unwrap_or(0) as i64;
    let thinking_tokens = pb_first_varint(&usage, 9).unwrap_or(0) as i64;
    let reply_tokens = pb_first_varint(&usage, 10).unwrap_or(0) as i64;
    let total_in = uncached_in.saturating_add(cached_in);

    let response_id = pb_first_string(&usage, 11).unwrap_or_default();
    let shard_tag = if response_id.chars().count() >= 16 {
        response_id.chars().skip(12).take(4).collect()
    } else {
        String::new()
    };

    let ttft_sec = ttft_b.and_then(parse_pb_duration);
    let streaming_sec = stream_b.and_then(parse_pb_duration);

    let max_context_tokens = m9_b
        .and_then(|b9| {
            let m9 = parse_pb_map(b9);
            pb_first_bytes(&m9, 10).and_then(|b10| {
                let m10 = parse_pb_map(b10);
                pb_first_varint(&m10, 4)
            })
        })
        .unwrap_or(0) as i64;

    let mut retry_error = String::new();
    for retry_item in retries.iter().rev() {
        let retry_map = parse_pb_map(retry_item);
        if let Some(cand_err) = pb_first_string(&retry_map, 3) {
            retry_error = cand_err;
            break;
        }
    }

    // Model label priority: m1[21] -> m1[20]["model_enum"] -> m1[19] -> top[21] -> top[19]
    let mut model_label = m21_s.unwrap_or_default();
    if model_label.is_empty() {
        for entry in m20_entries {
            let em = parse_pb_map(entry);
            if pb_first_bytes(&em, 1) == Some(b"model_enum") {
                if let Some(cand) = pb_first_string(&em, 2) {
                    model_label = cand;
                    break;
                }
            }
        }
    }
    if model_label.is_empty() {
        model_label = m19_s.unwrap_or_default();
    }
    if model_label.is_empty() {
        model_label = top21_s.or(top19_s).unwrap_or_default();
    }

    let tps = compute_clean_step_tps(total_out, streaming_sec, &retry_error, &model_label);

    GenMetrics {
        idx,
        uncached_in,
        cached_in,
        total_in,
        output_tokens: total_out,
        thinking_tokens,
        reply_tokens,
        ttft_sec,
        streaming_sec,
        tps,
        shard_tag,
        max_context_tokens,
        retry_error,
        model_label,
    }
}

/// RAII wrapper over SQLite incremental BLOB I/O (`sqlite3_blob_open`) so multi-10MB `gen_metadata`
/// rows (e.g. inline base64 images / chat dumps) are parsed in ~4 KiB RAM without ever materializing
/// the full BLOB in SQLite or Rust heap!
struct SqliteBlobReader {
    handle: *mut rusqlite::ffi::sqlite3_blob,
    len: usize,
}

impl SqliteBlobReader {
    fn open(conn: &Connection, rowid: i64) -> Option<Self> {
        let mut handle: *mut rusqlite::ffi::sqlite3_blob = std::ptr::null_mut();
        let rc = unsafe {
            rusqlite::ffi::sqlite3_blob_open(
                conn.handle(),
                b"main\0".as_ptr() as *const std::ffi::c_char,
                b"gen_metadata\0".as_ptr() as *const std::ffi::c_char,
                b"data\0".as_ptr() as *const std::ffi::c_char,
                rowid,
                0,
                &mut handle,
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK || handle.is_null() {
            return None;
        }
        let n = unsafe { rusqlite::ffi::sqlite3_blob_bytes(handle) };
        if n <= 0 {
            unsafe {
                rusqlite::ffi::sqlite3_blob_close(handle);
            }
            return None;
        }
        Some(Self {
            handle,
            len: n as usize,
        })
    }

    fn read_exact(&self, offset: usize, dst: &mut [u8]) -> bool {
        if dst.is_empty() {
            return true;
        }
        let Some(end) = offset.checked_add(dst.len()) else {
            return false;
        };
        if end > self.len || offset > i32::MAX as usize || dst.len() > i32::MAX as usize {
            return false;
        }
        let rc = unsafe {
            rusqlite::ffi::sqlite3_blob_read(
                self.handle,
                dst.as_mut_ptr() as *mut std::ffi::c_void,
                dst.len() as std::ffi::c_int,
                offset as std::ffi::c_int,
            )
        };
        rc == rusqlite::ffi::SQLITE_OK
    }

    fn read_varint(&self, pos: usize, limit: usize) -> Option<(u64, usize)> {
        if pos >= limit || limit > self.len {
            return None;
        }
        let n = (limit - pos).min(10);
        let mut buf = [0u8; 10];
        if !self.read_exact(pos, &mut buf[..n]) {
            return None;
        }
        let (v, adv) = crate::protobuf::read_varint(&buf[..n], 0)?;
        Some((v, pos + adv))
    }

    fn read_small_vec(&self, offset: usize, len: usize, cap: usize) -> Option<Vec<u8>> {
        if len > cap || offset.saturating_add(len) > self.len {
            return None;
        }
        let mut v = vec![0u8; len];
        if self.read_exact(offset, &mut v) {
            Some(v)
        } else {
            None
        }
    }
}

impl Drop for SqliteBlobReader {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                rusqlite::ffi::sqlite3_blob_close(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

const STREAM_BLOB_THRESHOLD: i64 = 262_144;

/// Stream-parse a giant (`> 256 KiB`) `gen_metadata` row using `sqlite3_blob_open` so 10–30 MB
/// raw chat payloads (`m1.f1/f2/f3`) are skipped in O(1) offset arithmetic without allocating RAM.
fn parse_gen_metadata_row_streaming_blob(
    conn: &Connection,
    rowid: i64,
    idx: i64,
) -> Option<GenMetrics> {
    let reader = match SqliteBlobReader::open(conn, rowid) {
        Some(r) => r,
        None => {
            // Safe fallback if table lacks standard rowid blob access (e.g. text-typed data)
            let raw: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT data FROM gen_metadata WHERE idx = ?1",
                    params![idx],
                    |r| Ok(r.get_ref(0).ok().and_then(value_ref_to_bytes)),
                )
                .ok()
                .flatten();
            return raw.and_then(|b| parse_gen_metadata_row(idx, &b));
        }
    };

    let mut m1_range: Option<(usize, usize)> = None;
    let mut top21_s: Option<String> = None;
    let mut top19_s: Option<String> = None;

    let mut pos = 0usize;
    let end = reader.len;
    while pos < end {
        let Some((tag, next_p)) = reader.read_varint(pos, end) else {
            break;
        };
        pos = next_p;
        let fn_num = (tag >> 3) as u32;
        let wt = (tag & 0x07) as u8;
        if fn_num == 0 {
            break;
        }
        match wt {
            0 => {
                let Some((_, np)) = reader.read_varint(pos, end) else { break };
                pos = np;
            }
            1 => {
                if pos + 8 > end { break; }
                pos += 8;
            }
            5 => {
                if pos + 4 > end { break; }
                pos += 4;
            }
            2 => {
                let Some((len_u64, np)) = reader.read_varint(pos, end) else { break };
                pos = np;
                let flen = len_u64 as usize;
                let Some(fend) = pos.checked_add(flen) else { break };
                if fend > end { break; }
                if fn_num == 1 && m1_range.is_none() {
                    m1_range = Some((pos, fend));
                } else if fn_num == 21 && top21_s.is_none() {
                    if let Some(b) = reader.read_small_vec(pos, flen, 512) {
                        let s = String::from_utf8_lossy(&b).trim().to_string();
                        if !s.is_empty() { top21_s = Some(s); }
                    }
                } else if fn_num == 19 && top19_s.is_none() {
                    if let Some(b) = reader.read_small_vec(pos, flen, 512) {
                        let s = String::from_utf8_lossy(&b).trim().to_string();
                        if !s.is_empty() { top19_s = Some(s); }
                    }
                }
                pos = fend;
            }
            _ => break,
        }
    }

    let (m1_start, m1_end) = m1_range?;
    let mut usage_b: Option<Vec<u8>> = None;
    let mut ttft_b: Option<Vec<u8>> = None;
    let mut stream_b: Option<Vec<u8>> = None;
    let mut m9_b: Option<Vec<u8>> = None;
    let mut retries_owned: Vec<Vec<u8>> = Vec::new();
    let mut m20_owned: Vec<Vec<u8>> = Vec::new();
    let mut m21_s: Option<String> = None;
    let mut m19_s: Option<String> = None;

    pos = m1_start;
    while pos < m1_end {
        let Some((tag, next_p)) = reader.read_varint(pos, m1_end) else {
            break;
        };
        pos = next_p;
        let fn_num = (tag >> 3) as u32;
        let wt = (tag & 0x07) as u8;
        if fn_num == 0 {
            break;
        }
        match wt {
            0 => {
                let Some((_, np)) = reader.read_varint(pos, m1_end) else { break };
                pos = np;
            }
            1 => {
                if pos + 8 > m1_end { break; }
                pos += 8;
            }
            5 => {
                if pos + 4 > m1_end { break; }
                pos += 4;
            }
            2 => {
                let Some((len_u64, np)) = reader.read_varint(pos, m1_end) else { break };
                pos = np;
                let flen = len_u64 as usize;
                let Some(fend) = pos.checked_add(flen) else { break };
                if fend > m1_end { break; }
                match fn_num {
                    4 if usage_b.is_none() => usage_b = reader.read_small_vec(pos, flen, 65_536),
                    11 if ttft_b.is_none() => ttft_b = reader.read_small_vec(pos, flen, 256),
                    12 if stream_b.is_none() => stream_b = reader.read_small_vec(pos, flen, 256),
                    9 if m9_b.is_none() => m9_b = reader.read_small_vec(pos, flen, 65_536),
                    17 => {
                        if let Some(b) = reader.read_small_vec(pos, flen, 32_768) {
                            if retries_owned.len() < 32 {
                                retries_owned.push(b);
                            }
                        }
                    }
                    20 => {
                        if let Some(b) = reader.read_small_vec(pos, flen, 4096) {
                            if m20_owned.len() < 64 {
                                m20_owned.push(b);
                            }
                        }
                    }
                    21 if m21_s.is_none() => {
                        if let Some(b) = reader.read_small_vec(pos, flen, 512) {
                            let s = String::from_utf8_lossy(&b).trim().to_string();
                            if !s.is_empty() { m21_s = Some(s); }
                        }
                    }
                    19 if m19_s.is_none() => {
                        if let Some(b) = reader.read_small_vec(pos, flen, 512) {
                            let s = String::from_utf8_lossy(&b).trim().to_string();
                            if !s.is_empty() { m19_s = Some(s); }
                        }
                    }
                    _ => {}
                }
                pos = fend;
            }
            _ => break,
        }
    }

    let retry_refs: Vec<&[u8]> = retries_owned.iter().map(|v| v.as_slice()).collect();
    let m20_refs: Vec<&[u8]> = m20_owned.iter().map(|v| v.as_slice()).collect();
    Some(build_gen_metrics_from_fields(
        idx,
        usage_b.as_deref(),
        ttft_b.as_deref(),
        stream_b.as_deref(),
        m9_b.as_deref(),
        &retry_refs,
        &m20_refs,
        m21_s,
        m19_s,
        top21_s,
        top19_s,
    ))
}

fn system_time_to_ns(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

#[cfg(windows)]
fn file_inode(path: &Path) -> u128 {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
    else {
        return 0;
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return 0;
    }
    ((info.dwVolumeSerialNumber as u128) << 64)
        | ((info.nFileIndexHigh as u128) << 32)
        | (info.nFileIndexLow as u128)
}

#[cfg(unix)]
fn file_inode(path: &Path) -> u128 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).map(|m| m.ino() as u128).unwrap_or(0)
}

#[cfg(not(any(windows, unix)))]
fn file_inode(_path: &Path) -> u128 {
    0
}

fn file_stamp(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let size = meta.len();
    if size == 0 {
        return None;
    }
    let mtime_ns = meta.modified().map(system_time_to_ns).unwrap_or(0);
    #[cfg(windows)]
    let ctime = {
        use std::os::windows::fs::MetadataExt;
        meta.creation_time()
    };
    #[cfg(not(windows))]
    let ctime: u64 = 0;
    Some(format!("{ctime}:{size}:{mtime_ns}"))
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn make_raw_row_sig(idx: i64, data: Option<&[u8]>) -> TailRowSig {
    match data {
        None => TailRowSig {
            idx,
            len: -1,
            head: Vec::new(),
            tail: Vec::new(),
        },
        Some(raw) => {
            let head = raw[..raw.len().min(32)].to_vec();
            let tail = raw[raw.len().saturating_sub(32)..].to_vec();
            TailRowSig {
                idx,
                len: raw.len() as i64,
                head,
                tail,
            }
        }
    }
}

fn value_ref_to_bytes(val: ValueRef<'_>) -> Option<Vec<u8>> {
    match val {
        ValueRef::Null => None,
        ValueRef::Blob(b) => Some(b.to_vec()),
        ValueRef::Text(b) => Some(b.to_vec()),
        ValueRef::Integer(i) => Some(i.to_string().into_bytes()),
        ValueRef::Real(f) => Some(f.to_string().into_bytes()),
    }
}

fn value_ref_to_string(val: ValueRef<'_>) -> String {
    match val {
        ValueRef::Null => String::new(),
        ValueRef::Text(b) | ValueRef::Blob(b) => String::from_utf8_lossy(b).trim().to_string(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => {
            if f.is_finite() {
                if (f.fract()).abs() < f64::EPSILON && f.abs() < 1e15 {
                    format!("{}", f as i64)
                } else {
                    format!("{f}")
                }
            } else {
                String::new()
            }
        }
    }
}

fn value_ref_to_i64(val: ValueRef<'_>) -> i64 {
    match val {
        ValueRef::Integer(i) => i,
        ValueRef::Real(f) if f.is_finite() => f as i64,
        ValueRef::Text(b) => String::from_utf8_lossy(b).trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn is_safe_cid(cid: &str) -> bool {
    !cid.is_empty() && !cid.contains('/') && !cid.contains('\\') && !cid.contains("..")
}

fn blob_has_subagent_marker(blob: &[u8]) -> bool {
    blob.windows(8).any(|w| w.eq_ignore_ascii_case(b"subagent"))
        || blob.windows(5).any(|w| w.eq_ignore_ascii_case(b"swarm"))
        || blob.windows(6).any(|w| w.eq_ignore_ascii_case(b"worker"))
}

/// Read `conversation_summaries.db` strictly read-only with dynamic `PRAGMA table_info` schema compat.
pub fn read_summaries_db(path: &Path) -> (bool, HashMap<String, SummaryDbRow>) {
    if !path.is_file() {
        return (false, HashMap::new());
    }
    let Ok(conn) = open_sqlite_readonly(path, 600) else {
        return (false, HashMap::new());
    };
    let mut cols: HashSet<String> = HashSet::new();
    {
        let Ok(mut stmt) = conn.prepare("PRAGMA table_info(conversation_summaries)") else {
            return (false, HashMap::new());
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
            return (false, HashMap::new());
        };
        for col in rows.flatten() {
            cols.insert(col.to_ascii_lowercase());
        }
    }
    if !cols.contains("conversation_id") {
        return (false, HashMap::new());
    }
    let col_expr = |name: &str, default_expr: &str| -> String {
        if cols.contains(name) {
            name.to_string()
        } else {
            default_expr.to_string()
        }
    };
    let sql = format!(
        "SELECT conversation_id, {}, {}, {}, {}, {}, {}, {}, {} FROM conversation_summaries",
        col_expr("title", "''"),
        col_expr("step_count", "0"),
        col_expr("last_modified_time", "''"),
        col_expr("status", "''"),
        col_expr("agent_name", "''"),
        col_expr("parent_conversation_id", "''"),
        col_expr("nesting_depth", "0"),
        col_expr("not_fully_idle", "0"),
    );

    let Ok(mut stmt) = conn.prepare(&sql) else {
        return (false, HashMap::new());
    };
    let Ok(mut rows) = stmt.query([]) else {
        return (false, HashMap::new());
    };
    let mut out = HashMap::new();
    loop {
        match rows.next() {
            Ok(Some(r)) => {
                let cid = r
                    .get_ref(0)
                    .map(value_ref_to_string)
                    .unwrap_or_default();
                if cid.is_empty() {
                    continue;
                }
                let title = r.get_ref(1).map(value_ref_to_string).unwrap_or_default();
                let step_count = r.get_ref(2).map(value_ref_to_i64).unwrap_or(0);
                let last_modified_time = r.get_ref(3).map(value_ref_to_string).unwrap_or_default();
                let status = r.get_ref(4).map(value_ref_to_string).unwrap_or_default();
                let agent_name = r.get_ref(5).map(value_ref_to_string).unwrap_or_default();
                let parent_conversation_id =
                    r.get_ref(6).map(value_ref_to_string).unwrap_or_default();
                let nesting_depth = r.get_ref(7).map(value_ref_to_i64).unwrap_or(0) as i32;
                let not_fully_idle = r.get_ref(8).map(value_ref_to_i64).unwrap_or(0) as i32;
                out.insert(
                    cid.clone(),
                    SummaryDbRow {
                        conversation_id: cid,
                        title,
                        step_count,
                        last_modified_time,
                        status,
                        agent_name,
                        parent_conversation_id,
                        nesting_depth,
                        not_fully_idle,
                    },
                );
            }
            Ok(None) => break,
            Err(_) => return (false, HashMap::new()),
        }
    }
    out.shrink_to_fit();
    (true, out)
}

/// Read offline conversation titles from Antigravity `state.vscdb` (`ItemTable`).
pub fn read_vscdb_titles(path: &Path) -> HashMap<String, String> {
    read_vscdb_titles_for(path, None)
}

/// Selective/low-peak offline title reader from Antigravity `state.vscdb` (`ItemTable`).
/// When `needed_cids` is `Some`, extracts only those conversation IDs and drops the 30MB blob immediately.
pub fn read_vscdb_titles_for(
    path: &Path,
    needed_cids: Option<&HashSet<String>>,
) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    if let Some(need) = needed_cids {
        if need.is_empty() {
            return titles;
        }
    }
    if !path.is_file() {
        return titles;
    }
    let Ok(conn) = open_sqlite_readonly(path, 300) else {
        return titles;
    };
    let keys = [
        "antigravityUnifiedStateSync.trajectorySummaries",
        "unifiedStateSync.trajectorySummaries",
    ];
    for key in keys {
        let raw_opt: Option<Vec<u8>> = conn
            .query_row(
                "SELECT value FROM ItemTable WHERE key = ?1 LIMIT 1",
                params![key],
                |r| {
                    let s = r.get_ref(0).map(value_ref_to_string).unwrap_or_default();
                    Ok(if s.is_empty() {
                        None
                    } else {
                        decode_base64_relaxed(&s)
                    })
                },
            )
            .ok()
            .flatten();
        let Some(raw) = raw_opt else { continue };
        let top = parse_pb_map(&raw);
        for item in pb_all_bytes(&top, 1) {
            let em = parse_pb_map(item);
            let Some(cid) = pb_first_string(&em, 1) else {
                continue;
            };
            if let Some(need) = needed_cids {
                if !need.contains(&cid) {
                    continue;
                }
            }
            if titles.contains_key(&cid) {
                continue;
            }
            let Some(inner_b) = pb_first_bytes(&em, 2) else {
                continue;
            };
            let im = parse_pb_map(inner_b);
            let Some(b64_b) = pb_first_bytes(&im, 1) else {
                continue;
            };
            let b64_s = String::from_utf8_lossy(b64_b);
            let Some(sub_raw) = decode_base64_relaxed(&b64_s) else {
                continue;
            };
            let sub = parse_pb_map(&sub_raw);
            if let Some(title) = pb_first_string(&sub, 1) {
                titles.insert(cid, title);
                if let Some(need) = needed_cids {
                    if titles.len() >= need.len() {
                        return titles;
                    }
                }
            }
        }
    }
    titles
}

struct TailExCacheEntry {
    combined_key: String,
    eff_limit: usize,
    gens: Vec<GenMetrics>,
    access_seq: u64,
    last_access: Instant,
}

/// Bounded LRU reader over Antigravity `conversations/<id>.db` files.
pub struct ConversationDbReader {
    conversations_dir: PathBuf,
    stats_cache: HashMap<String, StatsCacheEntry>,
    full_cache: HashMap<String, FullCacheEntry>,
    tail_ex_cache: HashMap<String, TailExCacheEntry>,
    access_seq: u64,
}

impl ConversationDbReader {
    pub fn new(conversations_dir: PathBuf) -> Self {
        Self {
            conversations_dir,
            stats_cache: HashMap::new(),
            full_cache: HashMap::new(),
            tail_ex_cache: HashMap::new(),
            access_seq: 0,
        }
    }

    pub fn clear_full_cache(&mut self) {
        self.full_cache.clear();
        self.full_cache.shrink_to_fit();
        self.tail_ex_cache.clear();
        self.tail_ex_cache.shrink_to_fit();
    }

    /// Evict full-history DB entries idle longer than `FULL_CACHE_TTL_SEC` (60s) to bound steady RAM.
    pub fn prune_idle_full_cache(&mut self) {
        let now = Instant::now();
        if !self.full_cache.is_empty() {
            let before = self.full_cache.len();
            self.full_cache
                .retain(|_, v| now.duration_since(v.last_access).as_secs_f64() < FULL_CACHE_TTL_SEC);
            if self.full_cache.len() < before {
                self.full_cache.shrink_to_fit();
            }
        }
        if !self.tail_ex_cache.is_empty() {
            let before = self.tail_ex_cache.len();
            self.tail_ex_cache
                .retain(|_, v| now.duration_since(v.last_access).as_secs_f64() < FULL_CACHE_TTL_SEC);
            if self.tail_ex_cache.len() < before {
                self.tail_ex_cache.shrink_to_fit();
            }
        }
    }

    pub fn evict_cid(&mut self, cid: &str) {
        self.stats_cache.remove(cid);
        self.full_cache.remove(cid);
        self.tail_ex_cache.remove(cid);
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    fn evict_stats_if_needed(&mut self) {
        while self.stats_cache.len() > STATS_CACHE_CAP {
            if let Some(oldest) = self
                .stats_cache
                .iter()
                .min_by_key(|(_, v)| v.access_seq)
                .map(|(k, _)| k.clone())
            {
                self.stats_cache.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn evict_full_if_needed(&mut self) {
        while self.full_cache.len() > FULL_CACHE_CAP {
            if let Some(oldest) = self
                .full_cache
                .iter()
                .min_by_key(|(_, v)| v.access_seq)
                .map(|(k, _)| k.clone())
            {
                self.full_cache.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// Read tail stats for one conversation with WAL-aware stamp LRU cache (<= 96, never touches `.db-shm`).
    pub fn read_stats(&mut self, cid: &str) -> Option<ConversationDbStats> {
        self.read_stats_ex(cid, true)
    }

    pub fn read_stats_ex(&mut self, cid: &str, retain_cache: bool) -> Option<ConversationDbStats> {
        if !is_safe_cid(cid) {
            return None;
        }
        let db_path = self.conversations_dir.join(format!("{cid}.db"));
        let Some(db_stamp) = file_stamp(&db_path) else {
            self.stats_cache.remove(cid);
            return None;
        };
        let wal_stamp = file_stamp(&wal_path_for(&db_path)).unwrap_or_else(|| "no-wal".to_string());
        let combined_key = format!("{db_stamp}|{wal_stamp}");

        if let Some(hit) = self.stats_cache.get(cid) {
            if hit.combined_key == combined_key {
                let res = hit.stats.clone();
                let seq = self.next_seq();
                if let Some(e) = self.stats_cache.get_mut(cid) {
                    e.access_seq = seq;
                }
                return Some(res);
            }
        }

        match self.read_stats_from_disk(&db_path) {
            Ok(stats) => {
                if retain_cache {
                    let seq = self.next_seq();
                    self.stats_cache.insert(
                        cid.to_string(),
                        StatsCacheEntry {
                            access_seq: seq,
                            combined_key,
                            stats: stats.clone(),
                        },
                    );
                    self.evict_stats_if_needed();
                }
                Some(stats)
            }
            Err(_) => self.stats_cache.get(cid).map(|e| e.stats.clone()),
        }
    }

    fn read_stats_from_disk(&self, db_path: &Path) -> rusqlite::Result<ConversationDbStats> {
        let conn = open_sqlite_readonly(db_path, 350)?;
        // Fetch DEFAULT_TAIL_ROWS + 1 rows to detect `has_more` without running a full-table COUNT(*) on 1GB+ DBs.
        let (parsed, has_more) = query_tail_gen_rows_streaming(&conn, DEFAULT_TAIL_ROWS)?;
        let total_gen_rows: usize = if has_more {
            parsed.len().saturating_add(1)
        } else {
            parsed.len()
        };

        let last_step_epoch_ms: Option<i64> = conn
            .query_row(
                "SELECT metadata FROM steps ORDER BY idx DESC LIMIT 1",
                [],
                |r| Ok(r.get_ref(0).ok().and_then(value_ref_to_bytes)),
            )
            .ok()
            .flatten()
            .and_then(|meta_blob| {
                let sm = parse_pb_map(&meta_blob);
                let ts_b = pb_first_bytes(&sm, 1)?;
                let ts_map = parse_pb_map(ts_b);
                let sec = pb_first_varint(&ts_map, 1)?;
                if sec > 0 {
                    Some((sec as i64).saturating_mul(1000))
                } else {
                    None
                }
            });

        let is_subagent_hint: bool = conn
            .query_row(
                "SELECT length(data), CASE WHEN length(data) > 16384 THEN substr(data, 1, 262144) ELSE NULL END FROM trajectory_metadata_blob LIMIT 1",
                [],
                |r| {
                    let len = r.get_ref(0).map(value_ref_to_i64).unwrap_or(0);
                    let data = r.get_ref(1).ok().and_then(value_ref_to_bytes);
                    Ok((len, data))
                },
            )
            .ok()
            .and_then(|(len, data)| {
                if len > 16_384 {
                    data.map(|b| blob_has_subagent_marker(&b))
                } else {
                    Some(false)
                }
            })
            .unwrap_or(false);

        let latest_gen = parsed
            .iter()
            .rev()
            .find(|item| item.total_in > 0 || item.output_tokens > 0)
            .cloned()
            .or_else(|| parsed.last().cloned());

        Ok(ConversationDbStats {
            latest_gen,
            recent_gens: parsed,
            last_step_epoch_ms,
            is_subagent_hint,
            total_gen_rows,
        })
    }

    /// Bounded tail history reader (`ORDER BY idx DESC LIMIT max_rows`, returned in ascending `idx` order)
    /// with streaming BLOB guard so 30m tail-gap repairs never full-scan 1GB+ `gen_metadata` tables.
    pub fn read_tail_history_ex(&mut self, cid: &str, max_rows: usize) -> Vec<GenMetrics> {
        if max_rows == 0 || !is_safe_cid(cid) {
            return Vec::new();
        }
        let eff_limit = max_rows.min(2048);
        let db_path = self.conversations_dir.join(format!("{cid}.db"));
        let Some(db_stamp) = file_stamp(&db_path) else {
            return Vec::new();
        };
        let wal_stamp = file_stamp(&wal_path_for(&db_path)).unwrap_or_else(|| "no-wal".to_string());
        let combined_key = format!("{db_stamp}|{wal_stamp}");

        if let Some(hit) = self.full_cache.get_mut(cid) {
            if hit.combined_key == combined_key {
                hit.access_seq = self.access_seq.wrapping_add(1);
                self.access_seq = hit.access_seq;
                hit.last_access = Instant::now();
                let start = hit.gens.len().saturating_sub(eff_limit);
                return hit.gens[start..].to_vec();
            }
        }
        if eff_limit <= DEFAULT_TAIL_ROWS as usize {
            if let Some(hit) = self.stats_cache.get_mut(cid) {
                if hit.combined_key == combined_key {
                    hit.access_seq = self.access_seq.wrapping_add(1);
                    self.access_seq = hit.access_seq;
                    let start = hit.stats.recent_gens.len().saturating_sub(eff_limit);
                    return hit.stats.recent_gens[start..].to_vec();
                }
            }
        }

        if let Some(hit) = self.tail_ex_cache.get_mut(cid) {
            if hit.combined_key == combined_key && hit.eff_limit >= eff_limit {
                hit.access_seq = self.access_seq.wrapping_add(1);
                self.access_seq = hit.access_seq;
                hit.last_access = Instant::now();
                let start = hit.gens.len().saturating_sub(eff_limit);
                return hit.gens[start..].to_vec();
            }
        }

        let Ok(conn) = open_sqlite_readonly(&db_path, 350) else {
            return Vec::new();
        };
        let rows = query_tail_gen_rows_streaming(&conn, eff_limit as i64)
            .map(|(rows, _)| rows)
            .unwrap_or_default();
        let seq = self.next_seq();
        self.tail_ex_cache.insert(
            cid.to_string(),
            TailExCacheEntry {
                combined_key,
                eff_limit,
                gens: rows.clone(),
                access_seq: seq,
                last_access: Instant::now(),
            },
        );
        while self.tail_ex_cache.len() > FULL_CACHE_CAP {
            if let Some(oldest) = self
                .tail_ex_cache
                .iter()
                .min_by_key(|(_, v)| v.access_seq)
                .map(|(k, _)| k.clone())
            {
                self.tail_ex_cache.remove(&oldest);
            } else {
                break;
            }
        }
        rows
    }

    /// Lightweight read-only subagent hint lookup without displacing the stats LRU.
    pub fn check_subagent_hint(&self, cid: &str) -> bool {
        if !is_safe_cid(cid) {
            return false;
        }
        if let Some(hit) = self.stats_cache.get(cid) {
            return hit.stats.is_subagent_hint;
        }
        let db_path = self.conversations_dir.join(format!("{cid}.db"));
        if !db_path.is_file() {
            return false;
        }
        let Ok(conn) = open_sqlite_readonly(&db_path, 250) else {
            return false;
        };
        conn.query_row(
            "SELECT length(data), CASE WHEN length(data) > 16384 THEN substr(data, 1, 262144) ELSE NULL END FROM trajectory_metadata_blob LIMIT 1",
            [],
            |r| {
                let len = r.get_ref(0).map(value_ref_to_i64).unwrap_or(0);
                let data = r.get_ref(1).ok().and_then(value_ref_to_bytes);
                Ok((len, data))
            },
        )
        .ok()
        .and_then(|(len, data)| {
            if len > 16_384 {
                data.map(|b| blob_has_subagent_marker(&b))
            } else {
                Some(false)
            }
        })
        .unwrap_or(false)
    }

    /// Bounded (db+wal) stamp-cached incremental read of all `gen_metadata` rows in ascending `idx` order.
    /// Implements WAL-aware Case 1 / Case 2a / Case 2b / Case 2c + streaming BLOB guard (LRU <= 8, 60s TTL).
    pub fn read_full_history(&mut self, cid: &str) -> Vec<GenMetrics> {
        self.read_full_history_arc(cid, true).to_vec()
    }

    pub fn read_full_history_ex(&mut self, cid: &str, retain_cache: bool) -> Vec<GenMetrics> {
        self.read_full_history_arc(cid, retain_cache).to_vec()
    }

    /// Zero-copy `Arc<[GenMetrics]>` variant for steady-state polling and detail loaders.
    pub fn read_full_history_arc(&mut self, cid: &str, retain_cache: bool) -> Arc<[GenMetrics]> {
        self.prune_idle_full_cache();
        if !is_safe_cid(cid) {
            return Arc::from(Vec::<GenMetrics>::new());
        }
        let db_path = self.conversations_dir.join(format!("{cid}.db"));
        let Some(db_stamp) = file_stamp(&db_path) else {
            self.full_cache.remove(cid);
            return Arc::from(Vec::<GenMetrics>::new());
        };
        let wal_stamp = file_stamp(&wal_path_for(&db_path)).unwrap_or_else(|| "no-wal".to_string());
        let combined_key = format!("{db_stamp}|{wal_stamp}");

        if let Some(hit) = self.full_cache.get(cid) {
            if hit.combined_key == combined_key {
                let res = Arc::clone(&hit.gens);
                let seq = self.next_seq();
                if let Some(e) = self.full_cache.get_mut(cid) {
                    e.access_seq = seq;
                    e.last_access = Instant::now();
                }
                return res;
            }
        }

        let db_ino = file_inode(&db_path);
        let cached_opt = self.full_cache.get(cid).cloned();

        let Ok(conn) = open_sqlite_readonly(&db_path, 500) else {
            return cached_opt
                .map(|c| c.gens)
                .unwrap_or_else(|| Arc::from(Vec::<GenMetrics>::new()));
        };

        // Safe incremental path when db inode is unchanged and we have a prior cached snapshot.
        if let Some(ref cached) = cached_opt {
            if db_ino > 0 && cached.db_ino == db_ino {
                if let Ok((cnt, mn, mx)) = conn.query_row(
                    "SELECT COUNT(*), MIN(idx), MAX(idx) FROM gen_metadata",
                    [],
                    |r| {
                        let c = r.get_ref(0).map(value_ref_to_i64).unwrap_or(0);
                        let mn_v = match r.get_ref(1)? {
                            ValueRef::Null => None,
                            v => Some(value_ref_to_i64(v)),
                        };
                        let mx_v = match r.get_ref(2)? {
                            ValueRef::Null => None,
                            v => Some(value_ref_to_i64(v)),
                        };
                        Ok((c, mn_v, mx_v))
                    },
                ) {
                    // Case 1: Empty table remained empty
                    if cnt == 0 && cached.total_row_count == 0 && cached.last_raw_idx.is_none() {
                        let seq = self.next_seq();
                        let res = Arc::clone(&cached.gens);
                        self.full_cache.insert(
                            cid.to_string(),
                            FullCacheEntry {
                                access_seq: seq,
                                last_access: Instant::now(),
                                combined_key,
                                db_ino: cached.db_ino,
                                total_row_count: 0,
                                min_idx: None,
                                last_raw_idx: None,
                                tail_sig: Vec::new(),
                                gens: Arc::clone(&res),
                            },
                        );
                        return res;
                    }

                    // Case 2: Non-empty prior snapshot -> verify last 2 raw rows at idx <= c_last
                    if let (Some(c_last), Some(mx_val)) = (cached.last_raw_idx, mx) {
                        if cached.total_row_count > 0
                            && mn == cached.min_idx
                            && cnt >= cached.total_row_count
                            && mx_val >= c_last
                        {
                            if let Ok(cur_tail_sig) = query_tail_sig(&conn, c_last) {
                                // Case 2a: WAL heartbeat / checkpoint flush without row mutation -> 0 deserialization!
                                if cnt == cached.total_row_count
                                    && mx_val == c_last
                                    && cur_tail_sig == cached.tail_sig
                                {
                                    let seq = self.next_seq();
                                    let res = Arc::clone(&cached.gens);
                                    self.full_cache.insert(
                                        cid.to_string(),
                                        FullCacheEntry {
                                            access_seq: seq,
                                            last_access: Instant::now(),
                                            combined_key,
                                            db_ino: cached.db_ino,
                                            total_row_count: cached.total_row_count,
                                            min_idx: cached.min_idx,
                                            last_raw_idx: cached.last_raw_idx,
                                            tail_sig: cached.tail_sig.clone(),
                                            gens: Arc::clone(&res),
                                        },
                                    );
                                    return res;
                                }

                                // Case 2b: Pure tail append -> stream-deserialize ONLY rows with idx > c_last
                                if cnt > cached.total_row_count
                                    && mx_val > c_last
                                    && cur_tail_sig == cached.tail_sig
                                {
                                    if let Ok(inc) = query_gen_rows_range_streaming(&conn, false, c_last) {
                                        let expected_cnt =
                                            (cnt - cached.total_row_count) as usize;
                                        if inc.raw_count == expected_cnt
                                            && inc.raw_count > 0
                                            && inc.last_idx == Some(mx_val)
                                        {
                                            let mut new_gens = cached.gens.to_vec();
                                            new_gens.extend(inc.parsed);
                                            let new_arc: Arc<[GenMetrics]> = Arc::from(new_gens);
                                            let new_tail_sig = if inc.last_two_sigs.len() >= 2 {
                                                inc.last_two_sigs
                                            } else if let (Some(last1), Some(prev_top)) =
                                                (inc.last_two_sigs.into_iter().next(), cached.tail_sig.first())
                                            {
                                                vec![last1, prev_top.clone()]
                                            } else {
                                                Vec::new()
                                            };
                                            let seq = self.next_seq();
                                            self.full_cache.insert(
                                                cid.to_string(),
                                                FullCacheEntry {
                                                    access_seq: seq,
                                                    last_access: Instant::now(),
                                                    combined_key,
                                                    db_ino: cached.db_ino,
                                                    total_row_count: cnt,
                                                    min_idx: mn,
                                                    last_raw_idx: Some(mx_val),
                                                    tail_sig: new_tail_sig,
                                                    gens: Arc::clone(&new_arc),
                                                },
                                            );
                                            self.evict_full_if_needed();
                                            return new_arc;
                                        }
                                    }
                                }

                                // Case 2c: Previous c_last was a 0-token placeholder row (not in c_gens)
                                // updated in-place (optionally with newer rows appended), penultimate intact.
                                let last_was_placeholder = cached
                                    .gens
                                    .last()
                                    .map_or(true, |g| g.idx < c_last);
                                let penultimate_ok = cached.tail_sig.len() < 2
                                    || (cur_tail_sig.len() >= 2
                                        && cur_tail_sig[1] == cached.tail_sig[1]);
                                if last_was_placeholder
                                    && penultimate_ok
                                    && cur_tail_sig.first().map(|s| s.idx) == Some(c_last)
                                {
                                    if let Ok(inc) = query_gen_rows_range_streaming(&conn, true, c_last) {
                                        let expected_len =
                                            ((cnt - cached.total_row_count) + 1) as usize;
                                        if inc.raw_count == expected_len
                                            && inc.raw_count > 0
                                            && inc.first_idx == Some(c_last)
                                            && inc.last_idx == Some(mx_val)
                                        {
                                            let mut new_gens = cached.gens.to_vec();
                                            new_gens.extend(inc.parsed);
                                            let new_arc: Arc<[GenMetrics]> = Arc::from(new_gens);
                                            let new_tail_sig = if inc.last_two_sigs.len() >= 2 {
                                                inc.last_two_sigs
                                            } else if let (Some(last1), Some(prev2)) =
                                                (inc.last_two_sigs.into_iter().next(), cached.tail_sig.get(1))
                                            {
                                                vec![last1, prev2.clone()]
                                            } else {
                                                Vec::new()
                                            };
                                            let seq = self.next_seq();
                                            self.full_cache.insert(
                                                cid.to_string(),
                                                FullCacheEntry {
                                                    access_seq: seq,
                                                    last_access: Instant::now(),
                                                    combined_key,
                                                    db_ino: cached.db_ino,
                                                    total_row_count: cnt,
                                                    min_idx: mn,
                                                    last_raw_idx: Some(mx_val),
                                                    tail_sig: new_tail_sig,
                                                    gens: Arc::clone(&new_arc),
                                                },
                                            );
                                            self.evict_full_if_needed();
                                            return new_arc;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Safe streaming full re-read fallback (parses each protobuf row on the fly and drops BLOB immediately).
        let (parsed, total_cnt, f_min, f_last, f_tail_sig) =
            match query_gen_rows_all_streaming(&conn, retain_cache) {
                Ok(r) => r,
                Err(_) => {
                    return cached_opt
                        .map(|c| c.gens)
                        .unwrap_or_else(|| Arc::from(Vec::<GenMetrics>::new()));
                }
            };
        let parsed_arc: Arc<[GenMetrics]> = Arc::from(parsed);
        if retain_cache {
            let seq = self.next_seq();
            self.full_cache.insert(
                cid.to_string(),
                FullCacheEntry {
                    access_seq: seq,
                    last_access: Instant::now(),
                    combined_key,
                    db_ino,
                    total_row_count: total_cnt,
                    min_idx: f_min,
                    last_raw_idx: f_last,
                    tail_sig: f_tail_sig,
                    gens: Arc::clone(&parsed_arc),
                },
            );
            self.evict_full_if_needed();
        }
        parsed_arc
    }

    pub fn read_summaries_db(path: &Path) -> (bool, HashMap<String, SummaryDbRow>) {
        read_summaries_db(path)
    }

    pub fn read_vscdb_titles(path: &Path) -> HashMap<String, String> {
        read_vscdb_titles(path)
    }
}

fn query_tail_gen_rows_streaming(
    conn: &Connection,
    max_rows: i64,
) -> rusqlite::Result<(Vec<GenMetrics>, bool)> {
    let fetch_cap = max_rows.saturating_add(1);
    let mut parsed: Vec<GenMetrics> = Vec::with_capacity(max_rows.max(0) as usize);
    let mut large_rows: Vec<(usize, i64, i64)> = Vec::new();
    let mut has_more = false;
    {
        let mut stmt = conn.prepare(
            "SELECT rowid, idx, length(data), CASE WHEN length(data) <= ?2 THEN data ELSE NULL END \
             FROM gen_metadata ORDER BY idx DESC LIMIT ?1",
        )?;
        let mut rows = stmt.query(params![fetch_cap, STREAM_BLOB_THRESHOLD])?;
        let mut seen: i64 = 0;
        while let Some(r) = rows.next()? {
            if seen >= max_rows {
                has_more = true;
                break;
            }
            seen += 1;
            let rowid = r.get_ref(0).map(value_ref_to_i64).unwrap_or(0);
            let idx = r.get_ref(1).map(value_ref_to_i64).unwrap_or(0);
            let blob_len = r.get_ref(2).map(value_ref_to_i64).unwrap_or(0);
            if blob_len > STREAM_BLOB_THRESHOLD {
                large_rows.push((parsed.len(), rowid, idx));
                parsed.push(GenMetrics::default());
            } else {
                let blob_opt: Option<&[u8]> = match r.get_ref(3).ok() {
                    Some(ValueRef::Blob(b)) => Some(b),
                    Some(ValueRef::Text(t)) => Some(t),
                    _ => None,
                };
                if let Some(b) = blob_opt {
                    if let Some(item) = parse_gen_metadata_row(idx, b) {
                        parsed.push(item);
                    }
                }
            }
        }
    }
    if !large_rows.is_empty() {
        let mut drop_slots = Vec::new();
        for (slot_i, rowid, idx) in large_rows {
            if let Some(item) = parse_gen_metadata_row_streaming_blob(conn, rowid, idx) {
                parsed[slot_i] = item;
            } else {
                drop_slots.push(slot_i);
            }
        }
        for slot_i in drop_slots.into_iter().rev() {
            parsed.remove(slot_i);
        }
    }
    parsed.reverse();
    Ok((parsed, has_more))
}

fn query_tail_sig(conn: &Connection, c_last: i64) -> rusqlite::Result<Vec<TailRowSig>> {
    let mut stmt = conn.prepare(
        "SELECT rowid, idx, length(data), \
         CASE WHEN length(data) <= ?2 THEN substr(data, 1, 32) ELSE NULL END, \
         CASE WHEN length(data) <= ?2 THEN substr(data, -32) ELSE NULL END \
         FROM gen_metadata WHERE idx <= ?1 ORDER BY idx DESC LIMIT 2",
    )?;
    let mut rows = stmt.query(params![c_last, STREAM_BLOB_THRESHOLD])?;
    let mut out = Vec::with_capacity(2);
    let mut large_sigs: Vec<(usize, i64, i64, i64)> = Vec::new();
    while let Some(r) = rows.next()? {
        let rowid = r.get_ref(0).map(value_ref_to_i64).unwrap_or(0);
        let idx = r.get_ref(1).map(value_ref_to_i64).unwrap_or(0);
        let len_ref = r.get_ref(2)?;
        if matches!(len_ref, ValueRef::Null) {
            out.push(TailRowSig {
                idx,
                len: -1,
                head: Vec::new(),
                tail: Vec::new(),
            });
        } else {
            let len = value_ref_to_i64(len_ref);
            if len > STREAM_BLOB_THRESHOLD {
                large_sigs.push((out.len(), rowid, idx, len));
                out.push(TailRowSig {
                    idx,
                    len,
                    head: Vec::new(),
                    tail: Vec::new(),
                });
            } else {
                let head = r
                    .get_ref(3)
                    .ok()
                    .and_then(value_ref_to_bytes)
                    .unwrap_or_default();
                let tail = r
                    .get_ref(4)
                    .ok()
                    .and_then(value_ref_to_bytes)
                    .unwrap_or_default();
                out.push(TailRowSig {
                    idx,
                    len,
                    head,
                    tail,
                });
            }
        }
    }
    drop(rows);
    drop(stmt);
    for (slot_i, rowid, _idx, _len) in large_sigs {
        if let Some(reader) = SqliteBlobReader::open(conn, rowid) {
            let hlen = reader.len.min(32);
            let mut head = vec![0u8; hlen];
            let mut tail = vec![0u8; hlen];
            if reader.read_exact(0, &mut head) {
                out[slot_i].head = head;
            }
            if reader.read_exact(reader.len.saturating_sub(hlen), &mut tail) {
                out[slot_i].tail = tail;
            }
        }
    }
    Ok(out)
}

fn query_gen_rows_all_streaming(
    conn: &Connection,
    need_tail_sig: bool,
) -> rusqlite::Result<(
    Vec<GenMetrics>,
    i64,
    Option<i64>,
    Option<i64>,
    Vec<TailRowSig>,
)> {
    let mut parsed: Vec<GenMetrics> = Vec::new();
    let mut large_rows: Vec<(usize, i64, i64)> = Vec::new();
    let mut total_cnt: i64 = 0;
    let mut first_idx: Option<i64> = None;
    let mut last_idx: Option<i64> = None;
    {
        // Never call substr(data, -32) in SQL on giant (>256 KiB) BLOBs — SQLite would materialize the full 10-30MB BLOB!
        let mut stmt = conn.prepare(
            "SELECT rowid, idx, length(data), CASE WHEN length(data) <= ?1 THEN data ELSE NULL END \
             FROM gen_metadata ORDER BY idx ASC",
        )?;
        let mut rows = stmt.query(params![STREAM_BLOB_THRESHOLD])?;
        while let Some(r) = rows.next()? {
            let rowid = r.get_ref(0).map(value_ref_to_i64).unwrap_or(0);
            let idx = r.get_ref(1).map(value_ref_to_i64).unwrap_or(0);
            let len_ref = r.get_ref(2)?;
            let is_null = matches!(len_ref, ValueRef::Null);
            let blob_len = if is_null { -1 } else { value_ref_to_i64(len_ref) };
            if blob_len > STREAM_BLOB_THRESHOLD {
                large_rows.push((parsed.len(), rowid, idx));
                parsed.push(GenMetrics::default());
            } else if blob_len > 0 {
                let blob_opt: Option<&[u8]> = match r.get_ref(3).ok() {
                    Some(ValueRef::Blob(b)) => Some(b),
                    Some(ValueRef::Text(t)) => Some(t),
                    _ => None,
                };
                if let Some(blob) = blob_opt {
                    if let Some(item) = parse_gen_metadata_row(idx, blob) {
                        if item.total_in > 0 || item.output_tokens > 0 {
                            parsed.push(item);
                        }
                    }
                }
            }
            total_cnt += 1;
            if first_idx.is_none() {
                first_idx = Some(idx);
            }
            last_idx = Some(idx);
        }
    }
    if !large_rows.is_empty() {
        let mut drop_slots = Vec::new();
        for (slot_i, rowid, idx) in large_rows {
            if let Some(item) = parse_gen_metadata_row_streaming_blob(conn, rowid, idx) {
                if item.total_in > 0 || item.output_tokens > 0 {
                    parsed[slot_i] = item;
                } else {
                    drop_slots.push(slot_i);
                }
            } else {
                drop_slots.push(slot_i);
            }
        }
        for slot_i in drop_slots.into_iter().rev() {
            parsed.remove(slot_i);
        }
    }
    parsed.shrink_to_fit();
    let tail_sig = if need_tail_sig {
        if let Some(li) = last_idx {
            query_tail_sig(conn, li).unwrap_or_default()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    Ok((parsed, total_cnt, first_idx, last_idx, tail_sig))
}

struct IncRangeResult {
    parsed: Vec<GenMetrics>,
    raw_count: usize,
    first_idx: Option<i64>,
    last_idx: Option<i64>,
    /// Up to 2 newest raw row signatures ordered `[newest, penultimate]`.
    last_two_sigs: Vec<TailRowSig>,
}

/// Incremental range query strictly guarded by `STREAM_BLOB_THRESHOLD` (256 KiB):
/// giant BLOB rows are NEVER materialized in full inside SQLite or Rust heap.
fn query_gen_rows_range_streaming(
    conn: &Connection,
    inclusive: bool,
    c_last: i64,
) -> rusqlite::Result<IncRangeResult> {
    let sql = if inclusive {
        "SELECT rowid, idx, length(data), CASE WHEN length(data) <= ?2 THEN data ELSE NULL END \
         FROM gen_metadata WHERE idx >= ?1 ORDER BY idx ASC"
    } else {
        "SELECT rowid, idx, length(data), CASE WHEN length(data) <= ?2 THEN data ELSE NULL END \
         FROM gen_metadata WHERE idx > ?1 ORDER BY idx ASC"
    };
    let mut parsed: Vec<GenMetrics> = Vec::new();
    let mut large_rows: Vec<(usize, i64, i64)> = Vec::new();
    let mut raw_count: usize = 0;
    let mut first_idx: Option<i64> = None;
    let mut last_idx: Option<i64> = None;
    let mut last_two_sigs: Vec<TailRowSig> = Vec::with_capacity(2);
    let mut large_sig_refs: Vec<(usize, i64)> = Vec::new();

    {
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query(params![c_last, STREAM_BLOB_THRESHOLD])?;
        while let Some(r) = rows.next()? {
            let rowid = r.get_ref(0).map(value_ref_to_i64).unwrap_or(0);
            let idx = r.get_ref(1).map(value_ref_to_i64).unwrap_or(0);
            let len_ref = r.get_ref(2)?;
            let is_null = matches!(len_ref, ValueRef::Null);
            let blob_len = if is_null { -1 } else { value_ref_to_i64(len_ref) };
            let sig_for_row: TailRowSig;
            let mut pending_large_sig = false;

            if blob_len > STREAM_BLOB_THRESHOLD {
                large_rows.push((parsed.len(), rowid, idx));
                parsed.push(GenMetrics::default());
                sig_for_row = TailRowSig {
                    idx,
                    len: blob_len,
                    head: Vec::new(),
                    tail: Vec::new(),
                };
                pending_large_sig = true;
            } else if blob_len > 0 {
                let blob_opt: Option<&[u8]> = match r.get_ref(3).ok() {
                    Some(ValueRef::Blob(b)) => Some(b),
                    Some(ValueRef::Text(t)) => Some(t),
                    _ => None,
                };
                sig_for_row = make_raw_row_sig(idx, blob_opt);
                if let Some(blob) = blob_opt {
                    if let Some(item) = parse_gen_metadata_row(idx, blob) {
                        if item.total_in > 0 || item.output_tokens > 0 {
                            parsed.push(item);
                        }
                    }
                }
            } else {
                sig_for_row = make_raw_row_sig(idx, if is_null { None } else { Some(&[]) });
            }

            raw_count += 1;
            if first_idx.is_none() {
                first_idx = Some(idx);
            }
            last_idx = Some(idx);

            // Track newest two raw rows as `[newest, penultimate]`
            if last_two_sigs.len() == 2 {
                last_two_sigs.swap(0, 1);
                last_two_sigs[0] = sig_for_row;
                large_sig_refs.retain(|(slot, _)| *slot == 0);
                for (slot, _) in &mut large_sig_refs {
                    *slot = 1;
                }
                if pending_large_sig {
                    large_sig_refs.push((0, rowid));
                }
            } else if last_two_sigs.len() == 1 {
                let prev = last_two_sigs.pop().unwrap();
                last_two_sigs.push(sig_for_row);
                last_two_sigs.push(prev);
                for (slot, _) in &mut large_sig_refs {
                    *slot = 1;
                }
                if pending_large_sig {
                    large_sig_refs.push((0, rowid));
                }
            } else {
                last_two_sigs.push(sig_for_row);
                if pending_large_sig {
                    large_sig_refs.push((0, rowid));
                }
            }
        }
    }

    if !large_rows.is_empty() {
        let mut drop_slots = Vec::new();
        for (slot_i, rowid, idx) in large_rows {
            if let Some(item) = parse_gen_metadata_row_streaming_blob(conn, rowid, idx) {
                if item.total_in > 0 || item.output_tokens > 0 {
                    parsed[slot_i] = item;
                } else {
                    drop_slots.push(slot_i);
                }
            } else {
                drop_slots.push(slot_i);
            }
        }
        for slot_i in drop_slots.into_iter().rev() {
            parsed.remove(slot_i);
        }
    }
    for (slot_i, rowid) in large_sig_refs {
        if let Some(sig) = last_two_sigs.get_mut(slot_i) {
            if let Some(reader) = SqliteBlobReader::open(conn, rowid) {
                let hlen = reader.len.min(32);
                let mut head = vec![0u8; hlen];
                let mut tail = vec![0u8; hlen];
                if reader.read_exact(0, &mut head) {
                    sig.head = head;
                }
                if reader.read_exact(reader.len.saturating_sub(hlen), &mut tail) {
                    sig.tail = tail;
                }
            }
        }
    }

    Ok(IncRangeResult {
        parsed,
        raw_count,
        first_idx,
        last_idx,
        last_two_sigs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc_varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                out.push(b | 0x80);
            } else {
                out.push(b);
                break;
            }
        }
        out
    }

    fn pb_varint(field: u32, val: u64) -> Vec<u8> {
        let mut out = enc_varint(((field as u64) << 3) | 0);
        out.extend(enc_varint(val));
        out
    }

    fn pb_bytes(field: u32, data: &[u8]) -> Vec<u8> {
        let mut out = enc_varint(((field as u64) << 3) | 2);
        out.extend(enc_varint(data.len() as u64));
        out.extend_from_slice(data);
        out
    }

    fn build_gen_blob(
        uncached: u64,
        cached: u64,
        output: u64,
        ttft_s: u64,
        strm_s: u64,
        max_ctx: u64,
        model_enum: &str,
        retry_err: &str,
    ) -> Vec<u8> {
        let mut usage = Vec::new();
        if uncached > 0 {
            usage.extend(pb_varint(2, uncached));
        }
        if output > 0 {
            usage.extend(pb_varint(3, output));
        }
        if cached > 0 {
            usage.extend(pb_varint(5, cached));
        }
        usage.extend(pb_varint(9, 120));
        usage.extend(pb_varint(10, 80));
        usage.extend(pb_bytes(11, b"0123456789abSHRD9999"));

        let mut dur_ttft = Vec::new();
        dur_ttft.extend(pb_varint(1, ttft_s));
        dur_ttft.extend(pb_varint(2, 500_000_000));

        let mut dur_strm = Vec::new();
        dur_strm.extend(pb_varint(1, strm_s));

        let m10 = pb_varint(4, max_ctx);
        let m9 = pb_bytes(10, &m10);

        let mut m1 = Vec::new();
        m1.extend(pb_bytes(4, &usage));
        m1.extend(pb_bytes(9, &m9));
        m1.extend(pb_bytes(11, &dur_ttft));
        m1.extend(pb_bytes(12, &dur_strm));
        if !retry_err.is_empty() {
            let r = pb_bytes(3, retry_err.as_bytes());
            m1.extend(pb_bytes(17, &r));
        }
        if !model_enum.is_empty() {
            let mut kv = Vec::new();
            kv.extend(pb_bytes(1, b"model_enum"));
            kv.extend(pb_bytes(2, model_enum.as_bytes()));
            m1.extend(pb_bytes(20, &kv));
        }
        pb_bytes(1, &m1)
    }

    #[test]
    fn protobuf_gen_metadata_decoding_and_tps_guards() {
        let blob = build_gen_blob(
            12_000,
            88_000,
            600,
            3,
            6,
            512_000,
            "MODEL_PLACEHOLDER_M535",
            "",
        );
        let m = parse_gen_metadata_row(7, &blob).expect("should parse gen row");
        assert_eq!(m.idx, 7);
        assert_eq!(m.uncached_in, 12_000);
        assert_eq!(m.cached_in, 88_000);
        assert_eq!(m.total_in, 100_000);
        assert_eq!(m.output_tokens, 600);
        assert_eq!(m.thinking_tokens, 120);
        assert_eq!(m.reply_tokens, 80);
        assert_eq!(m.shard_tag, "SHRD");
        assert_eq!(m.max_context_tokens, 512_000);
        assert_eq!(m.model_label, "MODEL_PLACEHOLDER_M535");
        assert!((m.ttft_sec.unwrap() - 3.5).abs() < 1e-6);
        assert!((m.streaming_sec.unwrap() - 6.0).abs() < 1e-6);
        assert!((m.tps.unwrap() - 100.0).abs() < 1e-6);

        // Retry error drops TPS
        let blob_err = build_gen_blob(1000, 0, 500, 2, 5, 512_000, "Neon", "EOF");
        let m_err = parse_gen_metadata_row(8, &blob_err).unwrap();
        assert_eq!(m_err.retry_error, "EOF");
        assert!(m_err.tps.is_none());
    }

    #[test]
    fn incremental_full_history_case_2a_2b_2c_and_ro_uri() {
        let td = env::temp_dir().join(format!(
            "agy_sqlite_test_{}_{}",
            std::process::id(),
            crate::formatting::now_epoch_f64() as u64
        ));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        let cid = "conv_inc_001";
        let db_path = td.join(format!("{cid}.db"));
        let uri = build_sqlite_ro_uri(&db_path);
        assert!(uri.contains("?mode=ro"));
        assert!(!uri.contains("immutable=1"));

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE trajectory_metadata_blob (data BLOB);",
        )
        .unwrap();

        let b1 = build_gen_blob(5000, 40000, 300, 2, 3, 512_000, "Neon", "");
        let b2_placeholder = build_gen_blob(0, 0, 0, 0, 0, 0, "", "");
        conn.execute("INSERT INTO gen_metadata(idx, data) VALUES (1, ?1)", params![b1])
            .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata(idx, data) VALUES (2, ?1)",
            params![b2_placeholder],
        )
        .unwrap();

        let mut reader = ConversationDbReader::new(td.clone());
        let h1 = reader.read_full_history(cid);
        assert_eq!(h1.len(), 1);
        assert_eq!(h1[0].idx, 1);

        // Case 2c: placeholder row idx=2 updated in-place + new row idx=3 appended
        let b2_real = build_gen_blob(2000, 45000, 200, 1, 2, 512_000, "Neon", "");
        let b3 = build_gen_blob(1000, 47000, 240, 1, 2, 512_000, "Neon", "");
        conn.execute(
            "UPDATE gen_metadata SET data = ?1 WHERE idx = 2",
            params![b2_real],
        )
        .unwrap();
        conn.execute("INSERT INTO gen_metadata(idx, data) VALUES (3, ?1)", params![b3])
            .unwrap();

        let h2 = reader.read_full_history(cid);
        assert_eq!(h2.len(), 3);
        assert_eq!(h2.iter().map(|g| g.idx).collect::<Vec<_>>(), vec![1, 2, 3]);

        // Case 2b: pure tail append idx=4
        let b4 = build_gen_blob(800, 48000, 180, 1, 2, 512_000, "Neon", "");
        conn.execute("INSERT INTO gen_metadata(idx, data) VALUES (4, ?1)", params![b4])
            .unwrap();
        let h3 = reader.read_full_history(cid);
        assert_eq!(h3.len(), 4);
        assert_eq!(h3[3].idx, 4);

        let stats = reader.read_stats(cid).unwrap();
        assert_eq!(stats.total_gen_rows, 4);
        assert_eq!(stats.latest_gen.unwrap().idx, 4);

        drop(conn);
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn summaries_db_dynamic_schema_compat() {
        let td = env::temp_dir().join(format!(
            "agy_sum_test_{}_{}",
            std::process::id(),
            crate::formatting::now_epoch_f64() as u64
        ));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        let sum_path = td.join("conversation_summaries.db");
        let conn = Connection::open(&sum_path).unwrap();
        // Deliberately omit optional columns `not_fully_idle` and `agent_name`
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                step_count INTEGER,
                last_modified_time TEXT,
                status TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER
             );
             INSERT INTO conversation_summaries VALUES
                ('main1', 'My Main Chat', 42, '2026-12-08T10:00:00Z', 'CASCADE_RUN_STATUS_IDLE', '', 0),
                ('sub1', '', 5, '2026-12-08T08:00:00Z', 'CASCADE_RUN_STATUS_IDLE', 'main1', 1);",
        )
        .unwrap();
        drop(conn);

        let (ok, map) = ConversationDbReader::read_summaries_db(&sum_path);
        assert!(ok);
        assert_eq!(map.len(), 2);
        assert_eq!(map["main1"].title, "My Main Chat");
        assert_eq!(map["sub1"].nesting_depth, 1);
        assert_eq!(map["sub1"].not_fully_idle, 0);

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn incremental_giant_blob_streaming_cap_and_helium_tps() {
        let td = env::temp_dir().join(format!(
            "agy_sqlite_stream_cap_{}_{}",
            std::process::id(),
            crate::formatting::now_epoch_f64() as u64
        ));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        let cid = "conv_giant_blob";
        let db_path = td.join(format!("{cid}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE trajectory_metadata_blob (data BLOB);",
        )
        .unwrap();
        let b1 = build_gen_blob(5000, 40000, 300, 2, 3, 512_000, "Neon", "");
        conn.execute("INSERT INTO gen_metadata(idx, data) VALUES (1, ?1)", params![b1])
            .unwrap();

        let mut reader = ConversationDbReader::new(td.clone());
        assert_eq!(reader.read_full_history_arc(cid, true).len(), 1);

        // Append a giant >300 KiB row containing helium model @ 500 t/s (1500 tok / 3s)
        let mut usage = Vec::new();
        usage.extend(pb_varint(2, 2000));
        usage.extend(pb_varint(3, 1500));
        usage.extend(pb_varint(5, 50_000));
        let dur_t = pb_varint(1, 2);
        let dur_s = pb_varint(1, 3);
        let mut m1 = Vec::new();
        m1.extend(pb_bytes(1, &vec![b'X'; 320 * 1024])); // giant payload skipped via sqlite3_blob_open
        m1.extend(pb_bytes(4, &usage));
        m1.extend(pb_bytes(11, &dur_t));
        m1.extend(pb_bytes(12, &dur_s));
        let mut kv = Vec::new();
        kv.extend(pb_bytes(1, b"model_enum"));
        kv.extend(pb_bytes(2, b"gemini-helium-xhigh"));
        m1.extend(pb_bytes(20, &kv));
        let b_giant = pb_bytes(1, &m1);
        assert!(b_giant.len() as i64 > STREAM_BLOB_THRESHOLD);

        conn.execute(
            "INSERT INTO gen_metadata(idx, data) VALUES (2, ?1)",
            params![b_giant],
        )
        .unwrap();
        let h2 = reader.read_full_history_arc(cid, true);
        assert_eq!(h2.len(), 2);
        assert_eq!(h2[1].idx, 2);
        assert_eq!(h2[1].output_tokens, 1500);
        assert!((h2[1].tps.expect("helium 500 tps must be accepted") - 500.0).abs() < 1e-6);

        // Verify FULL_CACHE_CAP == 8 eviction bound
        for i in 0..12usize {
            reader.full_cache.insert(
                format!("cap_{i}"),
                FullCacheEntry {
                    access_seq: i as u64,
                    last_access: Instant::now(),
                    combined_key: String::new(),
                    db_ino: 0,
                    total_row_count: 0,
                    min_idx: None,
                    last_raw_idx: None,
                    tail_sig: Vec::new(),
                    gens: Arc::from(Vec::<GenMetrics>::new()),
                },
            );
        }
        reader.evict_full_if_needed();
        assert!(reader.full_cache.len() <= FULL_CACHE_CAP);
        assert!(reader.full_cache.contains_key("cap_11"));

        drop(conn);
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn tail_history_skips_count_and_handles_has_more_with_giant_blob() {
        let td = env::temp_dir().join(format!(
            "agy_sqlite_tail_more_{}_{}",
            std::process::id(),
            crate::formatting::now_epoch_f64() as u64
        ));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        let cid = "conv_tail_more";
        let db_path = td.join(format!("{cid}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE trajectory_metadata_blob (data BLOB);",
        )
        .unwrap();
        for i in 1..=39_i64 {
            let b = build_gen_blob(1000, 40_000, 200, 1, 2, 512_000, "Neon", "");
            conn.execute(
                "INSERT INTO gen_metadata(idx, data) VALUES (?1, ?2)",
                params![i, b],
            )
            .unwrap();
        }
        // Row 40: giant BLOB > 256 KiB
        let mut usage = Vec::new();
        usage.extend(pb_varint(2, 1500));
        usage.extend(pb_varint(3, 600));
        usage.extend(pb_varint(5, 48_000));
        let dur_t = pb_varint(1, 2);
        let dur_s = pb_varint(1, 3);
        let mut m1 = Vec::new();
        m1.extend(pb_bytes(1, &vec![b'Z'; 300 * 1024]));
        m1.extend(pb_bytes(4, &usage));
        m1.extend(pb_bytes(11, &dur_t));
        m1.extend(pb_bytes(12, &dur_s));
        let b40 = pb_bytes(1, &m1);
        conn.execute(
            "INSERT INTO gen_metadata(idx, data) VALUES (40, ?1)",
            params![b40],
        )
        .unwrap();

        let mut reader = ConversationDbReader::new(td.clone());
        let st = reader.read_stats_ex(cid, true).unwrap();
        assert_eq!(st.recent_gens.len(), DEFAULT_TAIL_ROWS as usize);
        assert!(st.total_gen_rows > st.recent_gens.len());
        assert_eq!(st.recent_gens.first().unwrap().idx, 9);
        assert_eq!(st.recent_gens.last().unwrap().idx, 40);
        assert_eq!(st.recent_gens.last().unwrap().output_tokens, 600);

        let tail36 = reader.read_tail_history_ex(cid, 36);
        assert_eq!(tail36.len(), 36);
        assert_eq!(tail36.first().unwrap().idx, 5);
        assert_eq!(tail36.last().unwrap().idx, 40);

        let tail10_cached = reader.read_tail_history_ex(cid, 10);
        assert_eq!(tail10_cached.len(), 10);
        assert_eq!(tail10_cached.first().unwrap().idx, 31);
        assert_eq!(tail10_cached.last().unwrap().idx, 40);

        drop(conn);
        let _ = fs::remove_dir_all(&td);
    }
}
