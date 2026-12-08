//! Incremental `transcript.jsonl` scanner & 4-tier conversation title resolver.
//!
//! 1:1 Rust port of the transcript & title subsystem in `core/monitor/engine_transcripts.py`:
//! - Hot conversations scanned in full + older conversations sorted by mtime desc capped to `max_older`.
//! - Bounded cache (<= 320) evicted strictly by oldest file `mtime_ns` (prevents descending-scan LRU inversion).
//! - 64-byte tail signature incremental guard; NEVER consumes unterminated half-lines.
//! - 640-byte scalar fast-path for media-free `PLANNER_RESPONSE` lines (skips 98%+ large JSON blobs).
//! - Full tracking of `CHECKPOINT` / `USER_INPUT` reverts, local media allowlist sizes,
//!   last-16 `ERROR_MESSAGE` events, 30s error-retry markers, and `USER_EXPLICIT` / subagent flags.

use crate::formatting::{parse_iso_timestamp, parse_pbtxt_title};
use crate::models::RawStepSlot;
use crate::sqlite_reader::SummaryDbRow;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const TRANSCRIPT_CACHE_CAP: usize = 320;
const MEDIA_SIZE_CACHE_CAP: usize = 512;
const ANNOTATION_TITLE_CACHE_CAP: usize = 512;
const MAX_TAIL_EVENTS: usize = 16;
const MAX_ACTIVE_MEDIA_ENTRIES: usize = 256;
const TAIL_SIG_LEN: usize = 64;
const MAX_FULL_LINE_BYTES: usize = 16 * 1024;
const MAX_USER_INPUT_LINE_BYTES: usize = 64 * 1024;
const MAX_ERROR_LINE_BYTES: usize = 32 * 1024;
const LONG_LINE_KEEP_HEAD: usize = 1024;
const LONG_LINE_KEEP_TAIL: usize = 1024;
const LONG_USER_KEEP_TAIL: usize = 8192;

#[cfg(windows)]
fn open_file_sequential(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
        .open(path)
}

#[cfg(not(windows))]
fn open_file_sequential(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

#[inline]
fn line_cap_for_head(head: &[u8]) -> (usize, usize) {
    let scan = &head[..head.len().min(512)];
    if contains_bytes(scan, b"\"USER_INPUT\"") {
        (MAX_USER_INPUT_LINE_BYTES, LONG_USER_KEEP_TAIL)
    } else if contains_bytes(scan, b"\"ERROR_MESSAGE\"") {
        (MAX_ERROR_LINE_BYTES, LONG_LINE_KEEP_TAIL)
    } else if contains_bytes(scan, b"\"media\"") {
        (MAX_FULL_LINE_BYTES, LONG_LINE_KEEP_TAIL)
    } else {
        // PLANNER_RESPONSE / CHECKPOINT / TOOL_RESULT without media: all scalar fields live in first 640B or last 1024B!
        (LONG_LINE_KEEP_HEAD, LONG_LINE_KEEP_TAIL)
    }
}

/// Stream one JSONL line from `reader` with zero per-line heap allocation and strict bounded memory:
/// - `USER_INPUT` lines keep up to 64 KiB intact (or 1 KiB head + 8 KiB tail when >64 KiB so trailing `media` arrays stay intact).
/// - `ERROR_MESSAGE` lines keep up to 32 KiB intact.
/// - Non-media `PLANNER_RESPONSE`/`CHECKPOINT`/`TOOL_RESULT` keep 1 KiB head + 1 KiB tail directly without copying 16 KiB middle blobs.
/// - Only commits updated `tail_ring` when `track_tail && ended_nl` so unterminated half-lines NEVER poison
///   the 64-byte incremental tail signature and one-shot CLI skips all tail-ring work!
fn read_bounded_jsonl_line(
    reader: &mut BufReader<File>,
    out_buf: &mut Vec<u8>,
    tail_ring: &mut Vec<u8>,
    long_tail: &mut Vec<u8>,
    track_tail: bool,
) -> (u64, bool, bool) {
    out_buf.clear();
    long_tail.clear();
    let mut total_bytes: u64 = 0;
    let mut ended_nl = false;
    let mut truncated = false;
    let mut line_tail_buf = [0u8; TAIL_SIG_LEN];
    let mut line_tail_len: usize = 0;
    let mut line_limits: Option<(usize, usize)> = None;

    loop {
        let chunk = match reader.fill_buf() {
            Ok(b) if b.is_empty() => break,
            Ok(b) => b,
            Err(_) => break,
        };
        let (take, found_nl) = match memchr::memchr(b'\n', chunk) {
            Some(pos) => (pos + 1, true),
            None => (chunk.len(), false),
        };
        let slice = &chunk[..take];
        total_bytes = total_bytes.saturating_add(take as u64);

        // Stack-only rolling 64-byte tail tracker for THIS line (skipped in one-shot read_only mode!)
        if track_tail {
            if take >= TAIL_SIG_LEN {
                line_tail_buf.copy_from_slice(&slice[take - TAIL_SIG_LEN..]);
                line_tail_len = TAIL_SIG_LEN;
            } else if line_tail_len + take <= TAIL_SIG_LEN {
                line_tail_buf[line_tail_len..line_tail_len + take].copy_from_slice(slice);
                line_tail_len += take;
            } else {
                let keep = TAIL_SIG_LEN - take;
                line_tail_buf.copy_within(line_tail_len - keep..line_tail_len, 0);
                line_tail_buf[keep..TAIL_SIG_LEN].copy_from_slice(slice);
                line_tail_len = TAIL_SIG_LEN;
            }
        }

        let (eff_cap, keep_tail) = match line_limits {
            Some(l) => l,
            None => {
                if out_buf.len() + take >= 512 || found_nl {
                    let lim = if !out_buf.is_empty() {
                        let mut probe = [0u8; 512];
                        let a = out_buf.len().min(512);
                        probe[..a].copy_from_slice(&out_buf[..a]);
                        let b = (512 - a).min(take);
                        probe[a..a + b].copy_from_slice(&slice[..b]);
                        line_cap_for_head(&probe[..a + b])
                    } else {
                        line_cap_for_head(slice)
                    };
                    line_limits = Some(lim);
                    lim
                } else {
                    (MAX_FULL_LINE_BYTES, LONG_LINE_KEEP_TAIL)
                }
            }
        };

        if !truncated {
            if out_buf.len() + take <= eff_cap {
                out_buf.extend_from_slice(slice);
            } else {
                let need_head = LONG_LINE_KEEP_HEAD.saturating_sub(out_buf.len());
                if need_head > 0 {
                    out_buf.extend_from_slice(&slice[..need_head.min(take)]);
                } else if out_buf.len() > LONG_LINE_KEEP_HEAD {
                    out_buf.truncate(LONG_LINE_KEEP_HEAD);
                }
                truncated = true;
                if take >= keep_tail {
                    long_tail.clear();
                    long_tail.extend_from_slice(&slice[take - keep_tail..]);
                } else {
                    long_tail.extend_from_slice(slice);
                }
            }
        } else if take >= keep_tail {
            long_tail.clear();
            long_tail.extend_from_slice(&slice[take - keep_tail..]);
        } else {
            long_tail.extend_from_slice(slice);
            if long_tail.len() > keep_tail {
                let drop = long_tail.len() - keep_tail;
                long_tail.drain(..drop);
            }
        }

        reader.consume(take);
        if found_nl {
            ended_nl = true;
            break;
        }
    }

    if track_tail && ended_nl {
        let lt = &line_tail_buf[..line_tail_len];
        if line_tail_len >= TAIL_SIG_LEN {
            tail_ring.clear();
            tail_ring.extend_from_slice(lt);
        } else {
            tail_ring.extend_from_slice(lt);
            if tail_ring.len() > TAIL_SIG_LEN {
                let drop = tail_ring.len() - TAIL_SIG_LEN;
                tail_ring.drain(..drop);
            }
        }
    }

    if truncated && !long_tail.is_empty() {
        out_buf.extend_from_slice(long_tail);
    }
    (total_bytes, ended_nl, truncated)
}

/// Ultra-fast head+tail JSONL line reader (keeps first `max_head` + last `max_tail` bytes,
/// skipping multi-hundred-KB middle blobs directly in `BufReader` without copying).
fn read_head_tail_jsonl_line(
    reader: &mut BufReader<File>,
    out_buf: &mut Vec<u8>,
    tail_buf: &mut Vec<u8>,
    max_head: usize,
    max_tail: usize,
) -> (u64, bool) {
    out_buf.clear();
    tail_buf.clear();
    let mut total: u64 = 0;
    let mut truncated = false;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(b) if b.is_empty() => break,
            Ok(b) => b,
            Err(_) => break,
        };
        let (take, found_nl) = match memchr::memchr(b'\n', chunk) {
            Some(pos) => (pos + 1, true),
            None => (chunk.len(), false),
        };
        let slice = &chunk[..take];
        if !truncated {
            if out_buf.len() + take <= max_head {
                out_buf.extend_from_slice(slice);
            } else {
                let need = max_head.saturating_sub(out_buf.len());
                if need > 0 {
                    out_buf.extend_from_slice(&slice[..need.min(take)]);
                }
                truncated = true;
                if take >= max_tail {
                    tail_buf.clear();
                    tail_buf.extend_from_slice(&slice[take - max_tail..]);
                } else {
                    tail_buf.extend_from_slice(slice);
                }
            }
        } else if take >= max_tail {
            tail_buf.clear();
            tail_buf.extend_from_slice(&slice[take - max_tail..]);
        } else {
            tail_buf.extend_from_slice(slice);
            if tail_buf.len() > max_tail {
                let drop = tail_buf.len() - max_tail;
                tail_buf.drain(..drop);
            }
        }
        total = total.saturating_add(take as u64);
        reader.consume(take);
        if found_nl {
            return (total, true);
        }
    }
    (total, false)
}

/// Zero-DOM extractor for `"uri":"..."` entries inside a `"media":[...]` slice.
fn extract_media_uris_fast<'a>(buf: &'a [u8]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let start = find_bytes(buf, b"\"media\":[")
        .or_else(|| find_bytes(buf, b"\"media\": ["));
    let Some(mut pos) = start else {
        return out;
    };
    let mut slice = &buf[pos..];
    // Stop at closing ']' of the media array (ignoring escaped quotes)
    if let Some(arr_start) = slice.iter().position(|&b| b == b'[') {
        slice = &slice[arr_start + 1..];
        let mut depth = 1usize;
        let mut in_str = false;
        let mut esc = false;
        let mut end = slice.len();
        for (i, &b) in slice.iter().enumerate() {
            if in_str {
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == b'"' {
                    in_str = false;
                }
            } else if b == b'"' {
                in_str = true;
            } else if b == b'[' {
                depth += 1;
            } else if b == b']' {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
        }
        slice = &slice[..end];
    }
    pos = 0;
    while pos < slice.len() {
        let Some(rel) = find_bytes(&slice[pos..], b"\"uri\"") else {
            break;
        };
        let mut i = pos + rel + 5;
        while i < slice.len() && matches!(slice[i], b' ' | b'\t') {
            i += 1;
        }
        if i < slice.len() && slice[i] == b':' {
            i += 1;
            while i < slice.len() && matches!(slice[i], b' ' | b'\t') {
                i += 1;
            }
            if i < slice.len() && slice[i] == b'"' {
                i += 1;
                let s_start = i;
                while i < slice.len() && slice[i] != b'"' && slice[i] != b'\\' {
                    i += 1;
                }
                if i < slice.len() && slice[i] == b'"' {
                    if let Ok(u) = std::str::from_utf8(&slice[s_start..i]) {
                        let u_tr = u.trim();
                        if !u_tr.is_empty() {
                            out.push(u_tr);
                        }
                    }
                    pos = i + 1;
                    continue;
                }
            }
        }
        pos = pos + rel + 5;
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct TranscriptErrorSnap {
    pub timestamp: f64,
    pub text_lower: String,
    pub media_count: i32,
    pub media_bytes: u64,
    pub context_tokens: i64,
}

#[derive(Debug, Clone, Default)]
pub struct TranscriptUserSnap {
    pub timestamp: f64,
    pub media_count: i32,
    pub media_bytes: u64,
    pub context_tokens: i64,
}

#[derive(Debug, Clone, Default)]
pub struct TranscriptCacheEntry {
    pub cid: String,
    pub mtime_ns: i128,
    pub size: u64,
    pub offset: u64,
    pub tail_sig: Vec<u8>,
    pub raw_steps: Vec<RawStepSlot>,
    pub has_user_explicit: bool,
    pub has_subagent_marker: bool,
    pub subagent_role: String,
    pub error_events: Vec<TranscriptErrorSnap>,
    pub user_input_snaps: Vec<TranscriptUserSnap>,
    pub last_ctx: i64,
    pub active_media: HashMap<(i64, String), u64>,
    pub pending_checkpoint: bool,
    pub pending_revert: bool,
    pub seen_max_planner_step: i64,
}

#[derive(Debug, Clone, Default)]
struct IncParseMeta {
    pending_cp_si: Option<i64>,
    seen_planner_idx: Option<i64>,
    min_step_ts: f64,
    max_step_ts: f64,
    last_error_ts: f64,
    last_user_si: Option<i64>,
    active_media_bytes: u64,
}

#[derive(Debug, Clone)]
struct CachedTranscript {
    entry: Arc<TranscriptCacheEntry>,
    inc: IncParseMeta,
}

#[inline]
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::find(haystack, needle)
}

#[inline]
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    find_bytes(haystack, needle).is_some()
}

fn head_before_blobs_bytes(line: &[u8]) -> &[u8] {
    let mut cut = line.len().min(640);
    for marker in [
        &b"\"content\""[..],
        &b"\"thinking\""[..],
        &b"\"tool_calls\""[..],
        &b"\"media\""[..],
    ] {
        if let Some(pos) = find_bytes(&line[..cut], marker) {
            if pos < cut {
                cut = pos;
            }
        }
    }
    &line[..cut]
}

fn extract_json_i64_fast(buf: &[u8], key_quoted: &[u8]) -> Option<i64> {
    let pos = find_bytes(buf, key_quoted)?;
    let mut i = pos + key_quoted.len();
    while i < buf.len() && matches!(buf[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= buf.len() || buf[i] != b':' {
        return None;
    }
    i += 1;
    while i < buf.len() && matches!(buf[i], b' ' | b'\t') {
        i += 1;
    }
    let start = i;
    if i < buf.len() && buf[i] == b'-' {
        i += 1;
    }
    let digit_start = i;
    while i < buf.len() && buf[i].is_ascii_digit() {
        i += 1;
    }
    if i == digit_start {
        return None;
    }
    std::str::from_utf8(&buf[start..i]).ok()?.parse::<i64>().ok()
}

fn extract_json_str_fast<'a>(buf: &'a [u8], key_quoted: &[u8]) -> Option<&'a str> {
    let pos = find_bytes(buf, key_quoted)?;
    let mut i = pos + key_quoted.len();
    while i < buf.len() && matches!(buf[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= buf.len() || buf[i] != b':' {
        return None;
    }
    i += 1;
    while i < buf.len() && matches!(buf[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= buf.len() || buf[i] != b'"' {
        return None;
    }
    i += 1;
    let start = i;
    while i < buf.len() && buf[i] != b'"' && buf[i] != b'\\' {
        i += 1;
    }
    if i >= buf.len() || buf[i] != b'"' {
        return None;
    }
    std::str::from_utf8(&buf[start..i]).ok()
}

fn system_time_to_ns(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

fn transcript_path_for(brain_dir: &Path, cid: &str) -> PathBuf {
    brain_dir
        .join(cid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl")
}

fn percent_decode_bytes(raw: &str) -> Vec<u8> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Strictly validate local Windows drive-letter path or `file://` URI (blocks UNC/null/devices/remote hosts).
fn resolve_safe_local_media_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
    {
        return None;
    }

    let cand: String = if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("file:") {
        let after_scheme = &trimmed[5..];
        let without_qf = after_scheme
            .split(&['?', '#'][..])
            .next()
            .unwrap_or(after_scheme);
        let raw_path = if let Some(rest) = without_qf.strip_prefix("//") {
            let slash_pos = rest.find('/')?;
            let host = rest[..slash_pos].trim();
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            &rest[slash_pos..]
        } else {
            without_qf
        };
        let decoded = percent_decode_bytes(raw_path);
        if decoded.contains(&0) {
            return None;
        }
        let mut p = String::from_utf8_lossy(&decoded).into_owned();
        let pb = p.as_bytes();
        if pb.len() >= 3 && pb[0] == b'/' && pb[2] == b':' {
            p = p[1..].to_string();
        }
        p
    } else {
        trimmed.to_string()
    };

    let cb = cand.as_bytes();
    if !cand.contains('\0')
        && cb.len() >= 3
        && cb[0].is_ascii_alphabetic()
        && cb[1] == b':'
        && (cb[2] == b'/' || cb[2] == b'\\')
    {
        Some(cand)
    } else {
        None
    }
}

fn json_val_to_i64(v: Option<&serde_json::Value>) -> Option<i64> {
    match v? {
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)),
        _ => None,
    }
}

fn trim_tail_vec<T>(v: &mut Vec<T>, max_len: usize) {
    if v.len() > max_len {
        let drop_n = v.len() - max_len;
        v.drain(..drop_n);
    }
}

fn is_safe_cid(cid: &str) -> bool {
    !cid.is_empty() && !cid.contains('/') && !cid.contains('\\') && !cid.contains("..")
}

/// Incremental transcript scanner and 4-tier title resolver.
pub struct TranscriptScanner {
    brain_dir: PathBuf,
    annotations_dir: PathBuf,
    cache: HashMap<String, CachedTranscript>,
    media_size_cache: HashMap<String, (u64, u64)>,
    annotation_title_cache: HashMap<String, (u64, (i128, u64), String)>,
    access_seq: u64,
}

impl TranscriptScanner {
    pub fn new(brain_dir: PathBuf, annotations_dir: PathBuf) -> Self {
        Self {
            brain_dir,
            annotations_dir,
            cache: HashMap::new(),
            media_size_cache: HashMap::new(),
            annotation_title_cache: HashMap::new(),
            access_seq: 0,
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    fn get_local_media_size_cached(&mut self, uri: &str) -> u64 {
        let raw = uri.trim();
        if raw.is_empty() {
            return 0;
        }
        if let Some(&(_, sz)) = self.media_size_cache.get(raw) {
            let seq = self.next_seq();
            if let Some(e) = self.media_size_cache.get_mut(raw) {
                e.0 = seq;
            }
            return sz;
        }
        let size_bytes = resolve_safe_local_media_path(raw)
            .and_then(|p| fs::metadata(p).ok())
            .filter(|m| m.is_file() && m.len() > 0)
            .map(|m| m.len())
            .unwrap_or(0);

        let seq = self.next_seq();
        self.media_size_cache
            .insert(raw.to_string(), (seq, size_bytes));
        while self.media_size_cache.len() > MEDIA_SIZE_CACHE_CAP {
            if let Some(oldest) = self
                .media_size_cache
                .iter()
                .min_by_key(|(_, v)| v.0)
                .map(|(k, _)| k.clone())
            {
                self.media_size_cache.remove(&oldest);
            } else {
                break;
            }
        }
        size_bytes
    }

    fn evict_transcript_cache_if_needed(&mut self) {
        while self.cache.len() > TRANSCRIPT_CACHE_CAP {
            // Evict strictly by oldest file `mtime_ns` (prevents descending-scan LRU inversion).
            if let Some(oldest) = self
                .cache
                .iter()
                .min_by_key(|(_, v)| v.entry.mtime_ns)
                .map(|(k, _)| k.clone())
            {
                self.cache.remove(&oldest);
            } else {
                break;
            }
        }
    }

/// Standalone cold-read parser for parallel worker threads (sequential 256 KiB reader, zero shared mutable state).
fn parse_transcript_cold_standalone(
    cid: &str,
    tp: &Path,
    mtime_ns: i128,
    size: u64,
    retain_cache: bool,
) -> Option<CachedTranscript> {
    let fh = open_file_sequential(tp).ok()?;
    let fallback_mtime = (mtime_ns as f64) / 1_000_000_000.0;
    let mut reader = BufReader::with_capacity(256 * 1024, fh);
    let mut full_entry = TranscriptCacheEntry {
        cid: cid.to_string(),
        mtime_ns,
        size,
        offset: 0,
        tail_sig: Vec::new(),
        ..TranscriptCacheEntry::default()
    };
    let mut full_inc = IncParseMeta::default();
    let mut local_media_cache: HashMap<String, u64> = HashMap::new();
    let mut line_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut long_tail_buf: Vec<u8> = Vec::with_capacity(LONG_USER_KEEP_TAIL);
    let mut consumed_offset: u64 = 0;
    let mut tail_ring: Vec<u8> = Vec::with_capacity(if retain_cache { TAIL_SIG_LEN * 2 } else { 0 });

    loop {
        let (n, ended_nl, _trunc) = read_bounded_jsonl_line(
            &mut reader,
            &mut line_buf,
            &mut tail_ring,
            &mut long_tail_buf,
            retain_cache,
        );
        if n == 0 {
            break;
        }
        if ended_nl {
            consumed_offset = consumed_offset.saturating_add(n);
            let mut end = line_buf.len();
            if end > 0 && line_buf[end - 1] == b'\n' {
                end -= 1;
            }
            if end > 0 && line_buf[end - 1] == b'\r' {
                end -= 1;
            }
            Self::parse_line_with_media_lookup(
                &line_buf[..end],
                &mut full_entry,
                &mut full_inc,
                fallback_mtime,
                &mut |uri| {
                    let raw = uri.trim();
                    if raw.is_empty() {
                        return 0;
                    }
                    if let Some(&sz) = local_media_cache.get(raw) {
                        return sz;
                    }
                    let sz = resolve_safe_local_media_path(raw)
                        .and_then(|p| fs::metadata(p).ok())
                        .filter(|m| m.is_file() && m.len() > 0)
                        .map(|m| m.len())
                        .unwrap_or(0);
                    if local_media_cache.len() < 256 {
                        local_media_cache.insert(raw.to_string(), sz);
                    }
                    sz
                },
            );
        } else {
            let tr_strip = trim_ascii_whitespace(&line_buf);
            if tr_strip.starts_with(b"{") && tr_strip.ends_with(b"}") {
                Self::parse_line_with_media_lookup(
                    tr_strip,
                    &mut full_entry,
                    &mut full_inc,
                    fallback_mtime,
                    &mut |uri| {
                        let raw = uri.trim();
                        if raw.is_empty() {
                            return 0;
                        }
                        if let Some(&sz) = local_media_cache.get(raw) {
                            return sz;
                        }
                        let sz = resolve_safe_local_media_path(raw)
                            .and_then(|p| fs::metadata(p).ok())
                            .filter(|m| m.is_file() && m.len() > 0)
                            .map(|m| m.len())
                            .unwrap_or(0);
                        if local_media_cache.len() < 256 {
                            local_media_cache.insert(raw.to_string(), sz);
                        }
                        sz
                    },
                );
                consumed_offset = 0;
                tail_ring.clear();
            }
        }
    }

    full_entry.raw_steps.shrink_to_fit();
    if retain_cache {
        full_entry.offset = consumed_offset;
        full_entry.tail_sig = tail_ring;
    } else {
        full_entry.active_media = HashMap::new();
    }
    trim_tail_vec(&mut full_entry.error_events, MAX_TAIL_EVENTS);
    trim_tail_vec(&mut full_entry.user_input_snaps, MAX_TAIL_EVENTS);
    Some(CachedTranscript {
        entry: Arc::new(full_entry),
        inc: full_inc,
    })
}

fn append_media_items_with_lookup(
    step_idx: i64,
    media_val: Option<&serde_json::Value>,
    active_media: &mut HashMap<(i64, String), u64>,
    active_media_bytes: &mut u64,
    lookup_media_size: &mut dyn FnMut(&str) -> u64,
) {
    let Some(arr) = media_val.and_then(|v| v.as_array()) else {
        return;
    };
    for m_item in arr {
        let Some(uri) = m_item
            .get("uri")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let key = (step_idx, uri.to_string());
        if active_media.contains_key(&key) {
            continue;
        }
        let sz = lookup_media_size(uri);
        active_media.insert(key, sz);
        *active_media_bytes = active_media_bytes.saturating_add(sz);
        while active_media.len() > MAX_ACTIVE_MEDIA_ENTRIES {
            if let Some(oldest_k) = active_media
                .keys()
                .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
                .cloned()
            {
                if let Some(old_sz) = active_media.remove(&oldest_k) {
                    *active_media_bytes = active_media_bytes.saturating_sub(old_sz);
                }
            } else {
                break;
            }
        }
    }
}

/// Core single-line JSONL parser decoupled from `TranscriptScanner` so cold reads can run in parallel.
fn parse_line_with_media_lookup(
    raw_line: &[u8],
    entry: &mut TranscriptCacheEntry,
    inc: &mut IncParseMeta,
    fallback_mtime: f64,
    lookup_media_size: &mut dyn FnMut(&str) -> u64,
) -> bool {
        let mut did_revert = false;
        if raw_line.is_empty() {
            return false;
        }
        let prefix_len = raw_line.len().min(640);
        let head_slice = &raw_line[..prefix_len];
        let head_bytes = head_before_blobs_bytes(head_slice);

        // Single-pass type dispatch avoids 8-10 redundant byte scans on every TOOL_RESULT/VIEW_FILE line
        let line_type = extract_json_str_fast(head_bytes, b"\"type\"");

        if !entry.has_user_explicit && line_type == Some("USER_INPUT") && contains_bytes(head_bytes, b"\"USER_EXPLICIT\"") {
            entry.has_user_explicit = true;
        }
        if !entry.has_subagent_marker {
            if matches!(line_type, Some("USER_INPUT") | Some("SYSTEM_MESSAGE") | None) {
                if contains_bytes(head_bytes, b"\"SUBAGENT\"")
                    || contains_bytes(head_bytes, b"\"SWARM\"")
                    || contains_bytes(head_slice, b"[swarm]")
                    || contains_bytes(head_bytes, b"\"source\":\"AGENT\"")
                    || contains_bytes(head_bytes, b"\"source\": \"AGENT\"")
                    || (line_type == Some("SYSTEM_MESSAGE")
                        && contains_bytes(head_slice, b"[Message] timestamp="))
                {
                    entry.has_subagent_marker = true;
                }
            }
        }

        let has_pr = match line_type {
            Some("PLANNER_RESPONSE") => true,
            Some(_) => false,
            None => contains_bytes(head_bytes, b"\"PLANNER_RESPONSE\""),
        };

        // ERROR_MESSAGE handling (fast zero-DOM scalar path first; serde_json fallback only if escaped/unusual)
        if !has_pr && (line_type == Some("ERROR_MESSAGE") || (line_type.is_none() && contains_bytes(head_bytes, b"\"ERROR_MESSAGE\""))) {
            let fast_created = extract_json_str_fast(head_bytes, b"\"created_at\"");
            let fast_ets = fast_created.and_then(parse_iso_timestamp);
            if line_type == Some("ERROR_MESSAGE") && fast_created.is_some() {
                if let Some(ets) = fast_ets {
                    let content_snip = extract_json_str_fast(&raw_line[..raw_line.len().min(2048)], b"\"content\"")
                        .map(|s| s.chars().take(160).collect::<String>().to_lowercase())
                        .unwrap_or_else(|| {
                            serde_json::from_slice::<serde_json::Value>(raw_line)
                                .ok()
                                .and_then(|o| o.get("content").and_then(|v| v.as_str()).map(|s| s.chars().take(160).collect::<String>().to_lowercase()))
                                .unwrap_or_default()
                        });
                    entry.error_events.push(TranscriptErrorSnap {
                        timestamp: ets,
                        text_lower: content_snip,
                        media_count: entry.active_media.len() as i32,
                        media_bytes: inc.active_media_bytes,
                        context_tokens: entry.last_ctx,
                    });
                    if ets > inc.last_error_ts {
                        inc.last_error_ts = ets;
                    }
                } else {
                    let fb = if inc.max_step_ts > 0.0 { inc.max_step_ts } else { fallback_mtime };
                    if fb > inc.last_error_ts {
                        inc.last_error_ts = fb;
                    }
                }
                return false;
            }
            if let Ok(err_obj) = serde_json::from_slice::<serde_json::Value>(raw_line) {
                if err_obj.get("type").and_then(|v| v.as_str()) == Some("ERROR_MESSAGE") {
                    let created = err_obj
                        .get("created_at")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if let Some(ets) = parse_iso_timestamp(created) {
                        let content = err_obj
                            .get("content")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let text_lower: String =
                            content.chars().take(160).collect::<String>().to_lowercase();
                        entry.error_events.push(TranscriptErrorSnap {
                            timestamp: ets,
                            text_lower,
                            media_count: entry.active_media.len() as i32,
                            media_bytes: inc.active_media_bytes,
                            context_tokens: entry.last_ctx,
                        });
                        if ets > inc.last_error_ts {
                            inc.last_error_ts = ets;
                        }
                    } else {
                        let fb = if inc.max_step_ts > 0.0 {
                            inc.max_step_ts
                        } else {
                            fallback_mtime
                        };
                        if fb > inc.last_error_ts {
                            inc.last_error_ts = fb;
                        }
                    }
                    return false;
                }
            }
        }

        // CHECKPOINT handling (fast zero-DOM path)
        if !has_pr && (line_type == Some("CHECKPOINT") || (line_type.is_none() && contains_bytes(head_bytes, b"\"CHECKPOINT\""))) {
            if line_type == Some("CHECKPOINT") {
                entry.pending_checkpoint = true;
                inc.pending_cp_si = extract_json_i64_fast(head_bytes, b"\"step_index\"");
                entry.pending_revert = false;
                inc.last_error_ts = 0.0;
                entry.active_media.clear();
                inc.active_media_bytes = 0;
                entry.last_ctx = 0;
                return false;
            }
            if let Ok(chk_obj) = serde_json::from_slice::<serde_json::Value>(raw_line) {
                if chk_obj.get("type").and_then(|v| v.as_str()) == Some("CHECKPOINT") {
                    entry.pending_checkpoint = true;
                    inc.pending_cp_si = json_val_to_i64(chk_obj.get("step_index"));
                    entry.pending_revert = false;
                    inc.last_error_ts = 0.0;
                    entry.active_media.clear();
                    inc.active_media_bytes = 0;
                    entry.last_ctx = 0;
                    return false;
                }
            }
        }

        // USER_INPUT handling (zero-DOM fast path — avoids building 64 KiB serde_json DOM on every pasted prompt!)
        if !has_pr && (line_type == Some("USER_INPUT") || (line_type.is_none() && contains_bytes(head_bytes, b"\"USER_INPUT\""))) {
            let (u_si, u_ts, fast_ok) = if line_type == Some("USER_INPUT") {
                let si = extract_json_i64_fast(head_bytes, b"\"step_index\"");
                let ts = extract_json_str_fast(head_bytes, b"\"created_at\"").and_then(parse_iso_timestamp);
                (si, ts, true)
            } else {
                (None, None, false)
            };
            let fallback_obj = if !fast_ok {
                serde_json::from_slice::<serde_json::Value>(raw_line).ok()
            } else {
                None
            };
            let (u_si, u_ts, is_user) = if fast_ok {
                (u_si, u_ts, true)
            } else if let Some(ref u_obj) = fallback_obj {
                if u_obj.get("type").and_then(|v| v.as_str()) == Some("USER_INPUT") {
                    (
                        json_val_to_i64(u_obj.get("step_index")),
                        u_obj
                            .get("created_at")
                            .and_then(|v| v.as_str())
                            .and_then(parse_iso_timestamp),
                        true,
                    )
                } else {
                    (None, None, false)
                }
            } else {
                (None, None, false)
            };
            if is_user {
                let is_error_resend_user = match (u_si, inc.last_user_si) {
                    (Some(usi), Some(lusi)) if usi == lusi && inc.last_error_ts > 0.0 => {
                        match u_ts {
                            None => true,
                            Some(uts) => {
                                uts >= inc.last_error_ts - 5.0
                                    && (uts - inc.last_error_ts) <= 30.0
                            }
                        }
                    }
                    _ => false,
                };

                if !is_error_resend_user {
                    if let (Some(usi), Some(uts)) = (u_si, u_ts) {
                        let time_ok = inc.max_step_ts <= 0.0 || uts >= inc.max_step_ts - 5.0;
                        let step_back = inc.seen_planner_idx.map_or(false, |sp| usi <= sp)
                            || (entry.pending_checkpoint
                                && inc.pending_cp_si.map_or(false, |cp| usi <= cp));
                        if time_ok && step_back {
                            entry.pending_revert = true;
                            did_revert = true;
                            if entry.pending_checkpoint
                                && inc.pending_cp_si.map_or(true, |cp| usi <= cp)
                            {
                                entry.pending_checkpoint = false;
                                inc.pending_cp_si = None;
                            }
                            inc.seen_planner_idx = Some(usi);
                            entry.seen_max_planner_step = usi;
                            if uts > inc.max_step_ts {
                                inc.max_step_ts = uts;
                            }
                            entry.active_media.retain(|(msi, _), _| *msi < usi);
                            inc.active_media_bytes =
                                entry.active_media.values().copied().sum();

                            let mut prev_ctx: i64 = 0;
                            for prev_r in entry.raw_steps.iter().rev() {
                                if let Some(psi) = prev_r.step_index {
                                    if psi < usi {
                                        prev_ctx = prev_r
                                            .input_tokens
                                            .saturating_add(prev_r.cache_read_tokens);
                                        break;
                                    }
                                }
                            }
                            entry.last_ctx = prev_ctx;
                        }
                    }
                }

                let is_ooo_user_entry = match (u_si, inc.seen_planner_idx, u_ts) {
                    (Some(usi), Some(sp), Some(uts)) => {
                        usi < sp && inc.max_step_ts > 0.0 && uts < inc.max_step_ts - 5.0
                    }
                    _ => false,
                };
                if !is_error_resend_user && !is_ooo_user_entry {
                    inc.last_error_ts = 0.0;
                }
                if let Some(usi) = u_si {
                    if !is_ooo_user_entry {
                        inc.last_user_si = Some(usi);
                    }
                }
                if !is_ooo_user_entry {
                    let m_si = u_si.unwrap_or_else(|| inc.seen_planner_idx.unwrap_or(0));
                    if let Some(ref u_obj) = fallback_obj {
                        if u_obj.get("media").is_some() {
                            Self::append_media_items_with_lookup(
                                m_si,
                                u_obj.get("media"),
                                &mut entry.active_media,
                                &mut inc.active_media_bytes,
                                lookup_media_size,
                            );
                        }
                    } else if contains_bytes(raw_line, b"\"media\"") {
                        let uris = extract_media_uris_fast(raw_line);
                        for uri in uris {
                            let key = (m_si, uri.to_string());
                            if !entry.active_media.contains_key(&key) {
                                let sz = lookup_media_size(uri);
                                entry.active_media.insert(key, sz);
                                inc.active_media_bytes = inc.active_media_bytes.saturating_add(sz);
                                while entry.active_media.len() > MAX_ACTIVE_MEDIA_ENTRIES {
                                    if let Some(oldest_k) = entry
                                        .active_media
                                        .keys()
                                        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
                                        .cloned()
                                    {
                                        if let Some(old_sz) = entry.active_media.remove(&oldest_k) {
                                            inc.active_media_bytes = inc.active_media_bytes.saturating_sub(old_sz);
                                        }
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(uts) = u_ts {
                    if !is_ooo_user_entry {
                        entry.user_input_snaps.push(TranscriptUserSnap {
                            timestamp: uts,
                            media_count: entry.active_media.len() as i32,
                            media_bytes: inc.active_media_bytes,
                            context_tokens: entry.last_ctx,
                        });
                    }
                }
                return did_revert;
            }
        }

        // Other non-PLANNER_RESPONSE lines containing top-level `"media":[`
        if !has_pr {
            let tail_start = raw_line.len().saturating_sub(1024);
            let maybe_media = contains_bytes(head_slice, b"\"media\":[")
                || contains_bytes(head_slice, b"\"media\": [")
                || contains_bytes(&raw_line[tail_start..], b"\"media\":[")
                || contains_bytes(&raw_line[tail_start..], b"\"media\": [");
            if maybe_media {
                if let Ok(m_obj) = serde_json::from_slice::<serde_json::Value>(raw_line) {
                    if m_obj.get("media").is_some() {
                        let m_si = json_val_to_i64(m_obj.get("step_index"));
                        let m_ts = m_obj
                            .get("created_at")
                            .and_then(|v| v.as_str())
                            .and_then(parse_iso_timestamp);
                        let is_ooo_media = match (m_si, inc.seen_planner_idx, m_ts) {
                            (Some(msi), Some(sp), Some(mts)) => {
                                msi < sp
                                    && inc.max_step_ts > 0.0
                                    && mts < inc.max_step_ts - 5.0
                            }
                            _ => false,
                        };
                        if !is_ooo_media {
                            let eff_si =
                                m_si.unwrap_or_else(|| inc.seen_planner_idx.unwrap_or(0));
                            Self::append_media_items_with_lookup(
                                eff_si,
                                m_obj.get("media"),
                                &mut entry.active_media,
                                &mut inc.active_media_bytes,
                                lookup_media_size,
                            );
                        }
                    }
                }
            }
            return false;
        }

        // Fast scalar path for PLANNER_RESPONSE: metadata is in the leading 640B header before content/thinking blobs
        let mut fast_parsed = false;
        let mut ts = fallback_mtime;
        let mut raw_si: Option<i64> = None;
        let mut inp_tok: i64 = 0;
        let mut cr_tok: i64 = 0;
        let mut out_tok: i64 = 0;
        let mut model_str = String::new();

        if let Some(parsed_in) = extract_json_i64_fast(head_bytes, b"\"input_tokens\"") {
            ts = extract_json_str_fast(head_bytes, b"\"created_at\"")
                .and_then(parse_iso_timestamp)
                .filter(|v| *v > 0.0)
                .unwrap_or(fallback_mtime);
            raw_si = extract_json_i64_fast(head_bytes, b"\"step_index\"");
            inp_tok = parsed_in;
            cr_tok = extract_json_i64_fast(head_bytes, b"\"cache_read_tokens\"").unwrap_or(0);
            out_tok = extract_json_i64_fast(head_bytes, b"\"output_tokens\"").unwrap_or(0);
            model_str = extract_json_str_fast(head_bytes, b"\"model\"")
                .unwrap_or("")
                .to_string();
            if model_str.is_empty() && raw_line.len() > prefix_len {
                let tail = &raw_line[raw_line.len().saturating_sub(320)..];
                if let Some(m) = extract_json_str_fast(tail, b"\"model\"") {
                    model_str = m.to_string();
                }
            }
            fast_parsed = true;
        }

        if !fast_parsed {
            if !contains_bytes(raw_line, b"\"input_tokens\"") {
                return false;
            }
            let Ok(obj) = serde_json::from_slice::<serde_json::Value>(raw_line) else {
                return false;
            };
            if obj.get("type").and_then(|v| v.as_str()) != Some("PLANNER_RESPONSE")
                || obj.get("input_tokens").is_none()
            {
                return false;
            }
            ts = obj
                .get("created_at")
                .and_then(|v| v.as_str())
                .and_then(parse_iso_timestamp)
                .filter(|v| *v > 0.0)
                .unwrap_or(fallback_mtime);
            raw_si = json_val_to_i64(obj.get("step_index"));
            inp_tok = json_val_to_i64(obj.get("input_tokens")).unwrap_or(0);
            cr_tok = json_val_to_i64(obj.get("cache_read_tokens")).unwrap_or(0);
            out_tok = json_val_to_i64(obj.get("output_tokens")).unwrap_or(0);
            model_str = obj
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
        }

        let tot_tok = inp_tok.saturating_add(cr_tok);
        let mut is_rev = entry.pending_revert;
        let mut is_err_retry_flag = false;

        if let Some(si) = raw_si {
            if is_rev {
                inc.seen_planner_idx = Some(si);
                entry.seen_max_planner_step = si;
                if ts > inc.max_step_ts {
                    inc.max_step_ts = ts;
                }
            } else if inc.seen_planner_idx.map_or(false, |sp| si <= sp)
                && (inc.max_step_ts <= 0.0 || ts >= inc.max_step_ts - 5.0)
            {
                let is_ckpt_rebuild = entry.pending_checkpoint
                    && inc.pending_cp_si.map_or(true, |cp| si >= cp);
                let is_error_retry_pr = Some(si) == inc.seen_planner_idx
                    && inc.last_error_ts > 0.0
                    && ts >= inc.last_error_ts - 5.0
                    && (ts - inc.last_error_ts) <= 30.0;
                let eq_tol = 2048_i64.max(((entry.last_ctx as f64) * 0.02) as i64);
                let is_same_si_eq_ctx_cr = Some(si) == inc.seen_planner_idx
                    && cr_tok > 0
                    && entry.last_ctx > 0
                    && (tot_tok - entry.last_ctx).abs() <= eq_tol;

                if is_ckpt_rebuild {
                    inc.seen_planner_idx = Some(si);
                    entry.seen_max_planner_step = si;
                    if ts > inc.max_step_ts {
                        inc.max_step_ts = ts;
                    }
                } else if is_error_retry_pr || is_same_si_eq_ctx_cr {
                    is_err_retry_flag = is_error_retry_pr;
                    if ts > inc.max_step_ts {
                        inc.max_step_ts = ts;
                    }
                } else {
                    is_rev = true;
                    did_revert = true;
                    inc.seen_planner_idx = Some(si);
                    entry.seen_max_planner_step = si;
                    if ts > inc.max_step_ts {
                        inc.max_step_ts = ts;
                    }
                    entry.active_media.retain(|(msi, _), _| *msi < si);
                    inc.active_media_bytes = entry.active_media.values().copied().sum();
                }
            } else if inc.seen_planner_idx.is_none()
                || (inc.seen_planner_idx.map_or(false, |sp| si > sp)
                    && ts >= inc.max_step_ts - 60.0)
            {
                inc.seen_planner_idx = Some(si);
                entry.seen_max_planner_step = si;
                if ts > inc.max_step_ts {
                    inc.max_step_ts = ts;
                }
            }
        } else if ts > inc.max_step_ts {
            inc.max_step_ts = ts;
        }

        if ts > 0.0 {
            if inc.min_step_ts <= 0.0 || ts < inc.min_step_ts {
                inc.min_step_ts = ts;
            }
            if ts > inc.max_step_ts {
                inc.max_step_ts = ts;
            }
        }
        entry.last_ctx = tot_tok;
        let step_idx = Some(raw_si.unwrap_or(entry.raw_steps.len() as i64));
        entry.raw_steps.push(RawStepSlot {
            step_index: step_idx,
            timestamp: ts,
            model: model_str,
            input_tokens: inp_tok,
            cache_read_tokens: cr_tok,
            output_tokens: out_tok,
            after_checkpoint: entry.pending_checkpoint,
            after_revert: is_rev,
            active_media_count: entry.active_media.len() as i32,
            active_media_bytes: inc.active_media_bytes,
            is_error_retry: is_err_retry_flag,
        });
        entry.pending_checkpoint = false;
        inc.pending_cp_si = None;
        entry.pending_revert = false;
        inc.last_error_ts = 0.0;
        did_revert
    }

    fn parse_line_into(
        &mut self,
        raw_line: &[u8],
        entry: &mut TranscriptCacheEntry,
        inc: &mut IncParseMeta,
        fallback_mtime: f64,
    ) -> bool {
        Self::parse_line_with_media_lookup(
            raw_line,
            entry,
            inc,
            fallback_mtime,
            &mut |uri| self.get_local_media_size_cached(uri),
        )
    }

    fn read_transcript_cached(
        &mut self,
        cid: &str,
        tp: &Path,
        prefetched_stamp: Option<(i128, u64)>,
        retain_cache: bool,
    ) -> Option<Arc<TranscriptCacheEntry>> {
        let (mtime_ns, size) = match prefetched_stamp {
            Some(s) => s,
            None => match fs::metadata(tp) {
                Ok(meta) => {
                    let mt = meta.modified().map(system_time_to_ns).unwrap_or(0);
                    (mt, meta.len())
                }
                Err(_) => {
                    self.cache.remove(cid);
                    return None;
                }
            },
        };
        let fallback_mtime = (mtime_ns as f64) / 1_000_000_000.0;

        if let Some(hit) = self.cache.get(cid) {
            if hit.entry.mtime_ns == mtime_ns && hit.entry.size == size {
                return Some(Arc::clone(&hit.entry));
            }
        }

        let prev_cached = self.cache.get(cid).cloned();
        let Ok(mut fh) = open_file_sequential(tp) else {
            return prev_cached.map(|c| c.entry);
        };

        let mut inc_done = false;
        let mut new_cached: Option<CachedTranscript> = None;

        // 64-byte tail signature incremental guard
        if let Some(ref prev) = prev_cached {
            let old_offset = prev.entry.offset;
            let prev_size = prev.entry.size;
            let prev_sig = &prev.entry.tail_sig;
            if old_offset > 0
                && !prev_sig.is_empty()
                && size > old_offset
                && (size > prev_size || prev_size > old_offset)
            {
                let sig_len = prev_sig.len();
                let seek_pos = old_offset.saturating_sub(sig_len as u64);
                let mut actual_sig = vec![0u8; sig_len];
                let sig_ok = fh.seek(SeekFrom::Start(seek_pos)).is_ok()
                    && fh.read_exact(&mut actual_sig).is_ok()
                    && actual_sig == *prev_sig
                    && actual_sig.ends_with(b"\n");

                if sig_ok {
                    // Bounded streaming incremental reader (never allocates unbounded read_to_end buffer!)
                    let mut temp_entry = (*prev.entry).clone();
                    let mut temp_inc = prev.inc.clone();
                    let mut inc_tail_ring = prev_sig.clone();
                    let mut inc_consumed: u64 = 0;
                    let mut did_rev = false;
                    let mut line_buf: Vec<u8> = Vec::with_capacity(8192);
                    let mut long_tail_buf: Vec<u8> = Vec::with_capacity(LONG_USER_KEEP_TAIL);
                    let fh_inc = fh.try_clone();
                    if let Ok(fh_stream) = fh_inc {
                        let mut reader = BufReader::with_capacity(64 * 1024, fh_stream);
                        loop {
                            let (n, ended_nl, _trunc) = read_bounded_jsonl_line(
                                &mut reader,
                                &mut line_buf,
                                &mut inc_tail_ring,
                                &mut long_tail_buf,
                                true,
                            );
                            if n == 0 || !ended_nl {
                                break;
                            }
                            inc_consumed = inc_consumed.saturating_add(n);
                            let mut end = line_buf.len();
                            if end > 0 && line_buf[end - 1] == b'\n' {
                                end -= 1;
                            }
                            if end > 0 && line_buf[end - 1] == b'\r' {
                                end -= 1;
                            }
                            if self.parse_line_into(
                                &line_buf[..end],
                                &mut temp_entry,
                                &mut temp_inc,
                                fallback_mtime,
                            ) {
                                did_rev = true;
                                break;
                            }
                        }
                        if !did_rev {
                            if inc_consumed == 0 {
                                // Only a half-written line without trailing '\n': NEVER consume half-line!
                                if let Some(existing) = self.cache.get_mut(cid) {
                                    let mut updated = (*existing.entry).clone();
                                    updated.mtime_ns = mtime_ns;
                                    updated.size = size;
                                    existing.entry = Arc::new(updated);
                                    return Some(Arc::clone(&existing.entry));
                                }
                                return Some(Arc::clone(&prev.entry));
                            }
                            temp_entry.mtime_ns = mtime_ns;
                            temp_entry.size = size;
                            temp_entry.offset = old_offset.saturating_add(inc_consumed);
                            temp_entry.tail_sig = inc_tail_ring;
                            trim_tail_vec(&mut temp_entry.error_events, MAX_TAIL_EVENTS);
                            trim_tail_vec(&mut temp_entry.user_input_snaps, MAX_TAIL_EVENTS);
                            new_cached = Some(CachedTranscript {
                                entry: Arc::new(temp_entry),
                                inc: temp_inc,
                            });
                            inc_done = true;
                        }
                    }
                }
            }
        }

        // Full streaming re-read fallback (bounded 64 KiB reader — never buffers 60+ MB files or multi-MB lines!)
        if !inc_done {
            if fh.seek(SeekFrom::Start(0)).is_err() {
                return prev_cached.map(|c| c.entry);
            }
            let mut reader = BufReader::with_capacity(64 * 1024, fh);
            let mut full_entry = TranscriptCacheEntry {
                cid: cid.to_string(),
                mtime_ns,
                size,
                offset: 0,
                tail_sig: Vec::new(),
                ..TranscriptCacheEntry::default()
            };
            let mut full_inc = IncParseMeta::default();
            let mut line_buf: Vec<u8> = Vec::with_capacity(8192);
            let mut long_tail_buf: Vec<u8> = Vec::with_capacity(LONG_USER_KEEP_TAIL);
            let mut consumed_offset: u64 = 0;
            let mut tail_ring: Vec<u8> = Vec::with_capacity(TAIL_SIG_LEN * 2);

            loop {
                let (n, ended_nl, _trunc) = read_bounded_jsonl_line(
                    &mut reader,
                    &mut line_buf,
                    &mut tail_ring,
                    &mut long_tail_buf,
                    retain_cache,
                );
                if n == 0 {
                    break;
                }
                if ended_nl {
                    consumed_offset = consumed_offset.saturating_add(n);
                    let mut end = line_buf.len();
                    if end > 0 && line_buf[end - 1] == b'\n' {
                        end -= 1;
                    }
                    if end > 0 && line_buf[end - 1] == b'\r' {
                        end -= 1;
                    }
                    self.parse_line_into(&line_buf[..end], &mut full_entry, &mut full_inc, fallback_mtime);
                } else {
                    let tr_strip = trim_ascii_whitespace(&line_buf);
                    if tr_strip.starts_with(b"{") && tr_strip.ends_with(b"}") {
                        self.parse_line_into(tr_strip, &mut full_entry, &mut full_inc, fallback_mtime);
                        consumed_offset = 0;
                        tail_ring.clear();
                    }
                }
            }

            full_entry.raw_steps.shrink_to_fit();
            full_entry.offset = consumed_offset;
            full_entry.tail_sig = tail_ring;
            trim_tail_vec(&mut full_entry.error_events, MAX_TAIL_EVENTS);
            trim_tail_vec(&mut full_entry.user_input_snaps, MAX_TAIL_EVENTS);
            new_cached = Some(CachedTranscript {
                entry: Arc::new(full_entry),
                inc: full_inc,
            });
        }

        let final_cached = new_cached?;
        let ret = Arc::clone(&final_cached.entry);
        if retain_cache {
            self.cache.insert(cid.to_string(), final_cached);
            self.evict_transcript_cache_if_needed();
        }
        Some(ret)
    }

    pub fn evict_cid(&mut self, cid: &str) {
        self.cache.remove(cid);
    }

    /// Ultra-lightweight head+tail streaming reader for 15-day historical hourly step profiles.
    /// Reads ONLY first 1024B + last 1024B of each JSONL line (zero multi-hundred-KB blob copy!),
    /// never missing `input_tokens`/`cache_read_tokens` placed after `content`, while tracking
    /// `CHECKPOINT`, `USER_INPUT` reverts, and 30s `ERROR_MESSAGE` retries.
    pub fn read_history_steps_lightweight(
        tp: &Path,
        hist_cutoff: f64,
        upper_hist_ts: f64,
    ) -> Option<(Vec<RawStepSlot>, bool, bool)> {
        let fh = open_file_sequential(tp).ok()?;
        let mut reader = BufReader::with_capacity(256 * 1024, fh);
        let mut line_buf: Vec<u8> = Vec::with_capacity(1024);
        let mut tail_buf: Vec<u8> = Vec::with_capacity(1024);
        let mut raw_steps: Vec<RawStepSlot> = Vec::new();
        let mut has_ue = false;
        let mut has_sm = false;
        let mut pending_cp = false;
        let mut pending_rev = false;
        let mut seen_planner_idx: Option<i64> = None;
        let mut last_error_ts: f64 = 0.0;
        let mut first_pr_seen = false;

        loop {
            let (n, _ended_nl) =
                read_head_tail_jsonl_line(&mut reader, &mut line_buf, &mut tail_buf, 1024, 1024);
            if n == 0 {
                break;
            }
            let head_slice = &line_buf[..line_buf.len().min(640)];
            let head_bytes = head_before_blobs_bytes(head_slice);
            let line_type = extract_json_str_fast(head_bytes, b"\"type\"");

            match line_type {
                Some("USER_INPUT") => {
                    if !has_ue && contains_bytes(head_bytes, b"\"USER_EXPLICIT\"") {
                        has_ue = true;
                    } else if !has_ue
                        && !has_sm
                        && (contains_bytes(head_bytes, b"\"SUBAGENT\"")
                            || contains_bytes(head_bytes, b"\"source\":\"AGENT\"")
                            || contains_bytes(head_bytes, b"\"source\": \"AGENT\"")
                            || contains_bytes(head_slice, b"<swarm_worker>"))
                    {
                        has_sm = true;
                    }
                    if let (Some(si), Some(max_p)) = (
                        extract_json_i64_fast(head_bytes, b"\"step_index\""),
                        seen_planner_idx,
                    ) {
                        if si <= max_p {
                            pending_rev = true;
                        }
                    }
                    continue;
                }
                Some("CHECKPOINT") => {
                    pending_cp = true;
                    continue;
                }
                Some("ERROR_MESSAGE") => {
                    if let Some(ets) = extract_json_str_fast(head_bytes, b"\"created_at\"")
                        .and_then(parse_iso_timestamp)
                    {
                        if ets > last_error_ts {
                            last_error_ts = ets;
                        }
                    }
                    continue;
                }
                Some("PLANNER_RESPONSE") => {}
                Some(_) => continue,
                None => {
                    if !contains_bytes(head_bytes, b"\"PLANNER_RESPONSE\"") {
                        continue;
                    }
                }
            }

            let in_tok = extract_json_i64_fast(head_bytes, b"\"input_tokens\"")
                .or_else(|| extract_json_i64_fast(&tail_buf, b"\"input_tokens\""));
            let Some(in_tok) = in_tok else {
                continue;
            };
            let ts_v = extract_json_str_fast(head_bytes, b"\"created_at\"")
                .or_else(|| extract_json_str_fast(&tail_buf, b"\"created_at\""))
                .and_then(parse_iso_timestamp);
            let Some(ts_v) = ts_v else {
                pending_cp = false;
                pending_rev = false;
                continue;
            };
            if !first_pr_seen {
                first_pr_seen = true;
                if upper_hist_ts > 0.0 && ts_v >= upper_hist_ts {
                    return None;
                }
            }
            let si_val = extract_json_i64_fast(head_bytes, b"\"step_index\"")
                .or_else(|| extract_json_i64_fast(&tail_buf, b"\"step_index\""));
            if let Some(si) = si_val {
                seen_planner_idx = Some(seen_planner_idx.map_or(si, |m| m.max(si)));
            }
            if ts_v < hist_cutoff {
                pending_cp = false;
                pending_rev = false;
                continue;
            }
            let cr_tok = extract_json_i64_fast(head_bytes, b"\"cache_read_tokens\"")
                .or_else(|| extract_json_i64_fast(&tail_buf, b"\"cache_read_tokens\""))
                .unwrap_or(0);
            let out_tok = extract_json_i64_fast(head_bytes, b"\"output_tokens\"")
                .or_else(|| extract_json_i64_fast(&tail_buf, b"\"output_tokens\""))
                .unwrap_or(0);
            let model_str = extract_json_str_fast(head_bytes, b"\"model\"")
                .or_else(|| extract_json_str_fast(&tail_buf, b"\"model\""))
                .unwrap_or("")
                .to_string();
            let is_err_retry =
                last_error_ts > 0.0 && (ts_v - last_error_ts) >= -2.0 && (ts_v - last_error_ts) <= 30.0;
            raw_steps.push(RawStepSlot {
                step_index: Some(si_val.unwrap_or(raw_steps.len() as i64)),
                timestamp: ts_v,
                model: model_str,
                input_tokens: in_tok,
                cache_read_tokens: cr_tok,
                output_tokens: out_tok,
                after_checkpoint: pending_cp,
                after_revert: pending_rev,
                is_error_retry: is_err_retry,
                active_media_count: 0,
                active_media_bytes: 0,
            });
            pending_cp = false;
            pending_rev = false;
        }
        Some((raw_steps, has_ue, has_sm))
    }

    /// Scan hot conversations in full + up to `max_older` older conversations ordered by mtime desc.
    pub fn scan(
        &mut self,
        now_ts: f64,
        hot_since_ts: f64,
        max_older: usize,
    ) -> Vec<Arc<TranscriptCacheEntry>> {
        self.scan_with_lookback(now_ts, hot_since_ts, 0.0, max_older, true)
    }

    pub fn scan_with_lookback(
        &mut self,
        now_ts: f64,
        hot_since_ts: f64,
        lookback_cutoff: f64,
        max_older: usize,
        retain_cache: bool,
    ) -> Vec<Arc<TranscriptCacheEntry>> {
        let mut out = Vec::new();
        self.scan_streaming_with_lookback(
            now_ts,
            hot_since_ts,
            lookback_cutoff,
            max_older,
            retain_cache,
            |e| out.push(e),
        );
        out
    }

    /// Streaming batch-of-16 transcript scan: yields each parsed conversation in descending `mtime`
    /// order so callers in one-shot `read_only` mode can aggregate step counts and immediately drop
    /// non-candidate transcripts (keeping peak RAM strictly < 20 MB even across 130+ hot files).
    pub fn scan_streaming_with_lookback<F>(
        &mut self,
        now_ts: f64,
        hot_since_ts: f64,
        lookback_cutoff: f64,
        max_older: usize,
        retain_cache: bool,
        mut on_entry: F,
    ) where
        F: FnMut(Arc<TranscriptCacheEntry>),
    {
        let _ = now_ts;
        if !self.brain_dir.is_dir() {
            return;
        }
        let Ok(read_dir) = fs::read_dir(&self.brain_dir) else {
            return;
        };

        let mut hot_items: Vec<(i128, String, PathBuf, u64)> = Vec::new();
        let mut older_items: Vec<(i128, String, PathBuf, u64)> = Vec::new();

        for dir_ent in read_dir.flatten() {
            let Ok(ft) = dir_ent.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let cid = dir_ent.file_name().to_string_lossy().into_owned();
            if !is_safe_cid(&cid) {
                continue;
            }
            let tp = transcript_path_for(&self.brain_dir, &cid);
            let Ok(meta) = fs::metadata(&tp) else {
                continue;
            };
            let size = meta.len();
            if size == 0 {
                continue;
            }
            let mtime_ns = meta.modified().map(system_time_to_ns).unwrap_or(0);
            let mtime_sec = (mtime_ns as f64) / 1_000_000_000.0;
            if mtime_sec >= hot_since_ts {
                hot_items.push((mtime_ns, cid, tp, size));
            } else if lookback_cutoff <= 0.0 || mtime_sec >= lookback_cutoff {
                older_items.push((mtime_ns, cid, tp, size));
            }
        }

        hot_items.sort_by(|a, b| b.0.cmp(&a.0));
        older_items.sort_by(|a, b| b.0.cmp(&a.0));
        older_items.truncate(max_older);

        let all_items: Vec<(i128, String, PathBuf, u64)> = hot_items
            .into_iter()
            .chain(older_items.into_iter())
            .collect();

        // Process in deterministic batches (descending mtime order) to keep peak Private RAM < 20 MB while maximizing 4-core speed.
        let prof = std::env::var("AGY_PROFILE").is_ok();
        let mut prof_slow: Vec<(u128, u64, String)> = Vec::new();
        let mut cached_inserted = false;
        let batch_sz = if retain_cache { 16 } else { 8 };
        let max_workers = 4usize;
        for (chunk_idx, chunk) in all_items.chunks(batch_sz).enumerate() {
            let base_idx = chunk_idx * batch_sz;
            let mut slots: Vec<Option<Arc<TranscriptCacheEntry>>> = vec![None; chunk.len()];
            let mut cold_jobs: Vec<(usize, i128, &str, &Path, u64)> = Vec::new();
            for (local_i, (mtime_ns, cid, tp, size)) in chunk.iter().enumerate() {
                if let Some(hit) = self.cache.get(cid) {
                    if hit.entry.mtime_ns == *mtime_ns && hit.entry.size == *size {
                        slots[local_i] = Some(Arc::clone(&hit.entry));
                    } else if let Some(entry) = self.read_transcript_cached(
                        cid,
                        tp,
                        Some((*mtime_ns, *size)),
                        retain_cache,
                    ) {
                        slots[local_i] = Some(entry);
                    }
                } else {
                    cold_jobs.push((local_i, *mtime_ns, cid.as_str(), tp.as_path(), *size));
                }
            }

            if cold_jobs.len() >= 2 {
                // Sort within batch by size desc so large files start immediately on worker threads
                cold_jobs.sort_by(|a, b| b.4.cmp(&a.4));
                let next_job = std::sync::atomic::AtomicUsize::new(0);
                let n_workers = max_workers.min(cold_jobs.len());
                let mut parsed_batches: Vec<Vec<(usize, CachedTranscript, u128, u64)>> =
                    std::thread::scope(|s| {
                        let mut handles = Vec::with_capacity(n_workers);
                        for _ in 0..n_workers {
                            handles.push(s.spawn(|| {
                                let mut local_out: Vec<(usize, CachedTranscript, u128, u64)> = Vec::new();
                                loop {
                                    let j = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    if j >= cold_jobs.len() {
                                        break;
                                    }
                                    let (local_i, mtime_ns, cid, tp, size) = cold_jobs[j];
                                    let tf = if prof { Some(std::time::Instant::now()) } else { None };
                                    if let Some(ct) = Self::parse_transcript_cold_standalone(
                                        cid,
                                        tp,
                                        mtime_ns,
                                        size,
                                        retain_cache,
                                    ) {
                                        let ms = tf.map_or(0, |t| t.elapsed().as_millis());
                                        local_out.push((local_i, ct, ms, size));
                                    }
                                }
                                local_out
                            }));
                        }
                        handles
                            .into_iter()
                            .map(|h| h.join().unwrap_or_default())
                            .collect()
                    });
                for batch in parsed_batches.drain(..) {
                    for (local_i, ct, ms, sz) in batch {
                        if prof && ms >= 20 {
                            prof_slow.push((ms, sz, ct.entry.cid.clone()));
                        }
                        let global_i = base_idx + local_i;
                        slots[local_i] = Some(Arc::clone(&ct.entry));
                        if retain_cache && global_i < TRANSCRIPT_CACHE_CAP {
                            self.cache.insert(ct.entry.cid.clone(), ct);
                            cached_inserted = true;
                        }
                    }
                }
            } else {
                for (local_i, mtime_ns, cid, tp, size) in cold_jobs {
                    if let Some(entry) = self.read_transcript_cached(
                        cid,
                        tp,
                        Some((mtime_ns, size)),
                        retain_cache,
                    ) {
                        slots[local_i] = Some(entry);
                    }
                }
            }

            for ent in slots.into_iter().flatten() {
                on_entry(ent);
            }
        }
        if prof && !prof_slow.is_empty() {
            prof_slow.sort_by(|a, b| b.0.cmp(&a.0));
            let top: Vec<String> = prof_slow
                .iter()
                .take(6)
                .map(|(ms, sz, cid)| format!("{}:{}ms/{:.1}MB", &cid[..cid.len().min(6)], ms, *sz as f64 / 1048576.0))
                .collect();
            eprintln!("[SCAN_SLOW] n_items={} top={}", all_items.len(), top.join(" "));
        }
        if retain_cache && cached_inserted {
            self.evict_transcript_cache_if_needed();
        }
    }

    /// Read a single conversation transcript by exact CID or case-insensitive prefix (newest match).
    pub fn read_single(&mut self, cid: &str) -> Option<Arc<TranscriptCacheEntry>> {
        let clean = cid.trim();
        if !is_safe_cid(clean) || !self.brain_dir.is_dir() {
            return None;
        }
        let exact = transcript_path_for(&self.brain_dir, clean);
        if exact.is_file() {
            return self.read_transcript_cached(clean, &exact, None, true);
        }
        let low = clean.to_ascii_lowercase();
        let Ok(read_dir) = fs::read_dir(&self.brain_dir) else {
            return None;
        };
        let mut best: Option<(i128, String, PathBuf, u64)> = None;
        for dir_ent in read_dir.flatten() {
            let Ok(ft) = dir_ent.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = dir_ent.file_name().to_string_lossy().into_owned();
            if !name.to_ascii_lowercase().starts_with(&low) {
                continue;
            }
            let tp = transcript_path_for(&self.brain_dir, &name);
            let Ok(meta) = fs::metadata(&tp) else {
                continue;
            };
            if meta.len() == 0 {
                continue;
            }
            let mt = meta.modified().map(system_time_to_ns).unwrap_or(0);
            if best.as_ref().map_or(true, |b| mt > b.0) {
                best = Some((mt, name, tp, meta.len()));
            }
        }
        let (mt, resolved_cid, tp, sz) = best?;
        self.read_transcript_cached(&resolved_cid, &tp, Some((mt, sz)), true)
    }

    fn load_annotation_title_cached(&mut self, cid: &str) -> String {
        if !is_safe_cid(cid) {
            return String::new();
        }
        let pbtxt = self.annotations_dir.join(format!("{cid}.pbtxt"));
        let Ok(meta) = fs::metadata(&pbtxt) else {
            self.annotation_title_cache.remove(cid);
            return String::new();
        };
        let mtime_ns = meta.modified().map(system_time_to_ns).unwrap_or(0);
        let stamp = (mtime_ns, meta.len());

        if let Some((_, cached_stamp, cached_title)) = self.annotation_title_cache.get(cid) {
            if *cached_stamp == stamp {
                let res = cached_title.clone();
                let seq = self.next_seq();
                if let Some(e) = self.annotation_title_cache.get_mut(cid) {
                    e.0 = seq;
                }
                return res;
            }
        }

        let mut buf = Vec::new();
        let read_ok = File::open(&pbtxt)
            .and_then(|f| f.take(65_536).read_to_end(&mut buf))
            .is_ok();
        if !read_ok {
            return self
                .annotation_title_cache
                .get(cid)
                .map(|v| v.2.clone())
                .unwrap_or_default();
        }
        let title = parse_pbtxt_title(&buf);
        let seq = self.next_seq();
        self.annotation_title_cache
            .insert(cid.to_string(), (seq, stamp, title.clone()));
        while self.annotation_title_cache.len() > ANNOTATION_TITLE_CACHE_CAP {
            if let Some(oldest) = self
                .annotation_title_cache
                .iter()
                .min_by_key(|(_, v)| v.0)
                .map(|(k, _)| k.clone())
            {
                self.annotation_title_cache.remove(&oldest);
            } else {
                break;
            }
        }
        title
    }

    /// 4-tier conversation title resolution: pbtxt -> summaries -> hub -> vscdb.
    pub fn resolve_title(
        &mut self,
        cid: &str,
        summaries: &HashMap<String, SummaryDbRow>,
        hub_titles: &HashMap<String, String>,
        vscdb_titles: &HashMap<String, String>,
    ) -> String {
        if cid.is_empty() {
            return String::new();
        }
        // 1. Local annotations/<cid>.pbtxt
        let ann_title = self.load_annotation_title_cached(cid);
        if !ann_title.is_empty() {
            return ann_title;
        }
        // 2. Authoritative conversation_summaries.db
        if let Some(row) = summaries.get(cid) {
            let t = row.title.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        // 3. Live Hub GetAllCascadeTrajectories summary
        if let Some(t) = hub_titles.get(cid) {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        // 4. Offline state.vscdb fallback
        if let Some(t) = vscdb_titles.get(cid) {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        String::new()
    }
}

fn trim_ascii_whitespace(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::io::Write;

    #[test]
    fn incremental_tail_sig_half_line_and_fast_path() {
        let td = env::temp_dir().join(format!("agy_transcript_inc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        let brain = td.join("brain");
        let ann = td.join("annotations");
        let cid = "cid_inc_test";
        let logs = brain.join(cid).join(".system_generated").join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&ann).unwrap();

        let tp = logs.join("transcript.jsonl");
        let line1 = "{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":1,\"created_at\":\"2026-12-08T10:00:00Z\"}\n";
        let line2 = "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"2026-12-08T10:00:05Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":5000,\"cache_read_tokens\":45000,\"output_tokens\":250,\"content\":\"hello world\"}\n";
        fs::write(&tp, format!("{line1}{line2}")).unwrap();

        let mut scanner = TranscriptScanner::new(brain.clone(), ann.clone());
        let e1 = scanner.read_single(cid).unwrap();
        assert!(e1.has_user_explicit);
        assert!(!e1.has_subagent_marker);
        assert_eq!(e1.raw_steps.len(), 1);
        assert_eq!(e1.raw_steps[0].input_tokens, 5000);
        assert_eq!(e1.raw_steps[0].cache_read_tokens, 45000);
        assert_eq!(e1.offset, (line1.len() + line2.len()) as u64);

        // Append half-line (no trailing '\n') -> must NOT consume half-line!
        let line3_part1 = "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":3,\"created_at\":\"2026-12-08T10:00:10Z\",\"model\":\"gemini-4-neon-xhigh\",";
        let line3_part2 = "\"input_tokens\":1000,\"cache_read_tokens\":50000,\"output_tokens\":120}\n";
        {
            let mut f = fs::OpenOptions::new().append(true).open(&tp).unwrap();
            f.write_all(line3_part1.as_bytes()).unwrap();
        }
        let e2 = scanner.read_single(cid).unwrap();
        assert_eq!(e2.raw_steps.len(), 1);
        assert_eq!(e2.offset, e1.offset);

        // Complete the half-line -> incremental append picks up step 3!
        {
            let mut f = fs::OpenOptions::new().append(true).open(&tp).unwrap();
            f.write_all(line3_part2.as_bytes()).unwrap();
        }
        let e3 = scanner.read_single(cid).unwrap();
        assert_eq!(e3.raw_steps.len(), 2);
        assert_eq!(e3.raw_steps[1].step_index, Some(3));
        assert_eq!(e3.raw_steps[1].input_tokens, 1000);

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn error_retry_checkpoint_revert_and_4tier_title() {
        let td = env::temp_dir().join(format!("agy_transcript_rev_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        let brain = td.join("brain");
        let ann = td.join("annotations");
        let cid = "cid_rev_01";
        let logs = brain.join(cid).join(".system_generated").join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&ann).unwrap();

        let media_file = td.join("pic.png");
        fs::write(&media_file, vec![42u8; 4096]).unwrap();
        let media_uri = media_file.to_string_lossy().replace('\\', "/");

        let lines = [
            format!("{{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":1,\"created_at\":\"2026-12-08T10:00:00Z\",\"media\":[{{\"uri\":\"file:///{media_uri}\"}}]}}"),
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"2026-12-08T10:00:05Z\",\"model\":\"Neon\",\"input_tokens\":40000,\"cache_read_tokens\":0,\"output_tokens\":100}".to_string(),
            "{\"type\":\"ERROR_MESSAGE\",\"created_at\":\"2026-12-08T10:00:10Z\",\"content\":\"HTTP 503 Unavailable\"}".to_string(),
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"2026-12-08T10:00:20Z\",\"model\":\"Neon\",\"input_tokens\":40000,\"cache_read_tokens\":0,\"output_tokens\":120}".to_string(),
            "{\"type\":\"CHECKPOINT\",\"step_index\":3,\"created_at\":\"2026-12-08T10:01:00Z\"}".to_string(),
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":4,\"created_at\":\"2026-12-08T10:01:05Z\",\"model\":\"Neon\",\"input_tokens\":20000,\"cache_read_tokens\":0,\"output_tokens\":80}".to_string(),
        ];
        fs::write(logs.join("transcript.jsonl"), lines.join("\n") + "\n").unwrap();
        fs::write(ann.join(format!("{cid}.pbtxt")), b"title: \"\\346\\265\\213\\350\\257\\225\\346\\240\\207\\351\\242\\230\"").unwrap();

        let mut scanner = TranscriptScanner::new(brain.clone(), ann.clone());
        let entry = scanner.read_single(cid).unwrap();
        assert_eq!(entry.raw_steps.len(), 3);
        assert_eq!(entry.raw_steps[0].active_media_count, 1);
        assert_eq!(entry.raw_steps[0].active_media_bytes, 4096);
        assert!(entry.raw_steps[1].is_error_retry);
        assert!(entry.raw_steps[2].after_checkpoint);
        assert_eq!(entry.raw_steps[2].active_media_count, 0);
        assert_eq!(entry.error_events.len(), 1);
        assert!(entry.error_events[0].text_lower.contains("503"));

        // 4-tier title resolution priority
        let mut summaries = HashMap::new();
        summaries.insert(
            cid.to_string(),
            SummaryDbRow {
                conversation_id: cid.to_string(),
                title: "Summary Title".to_string(),
                ..SummaryDbRow::default()
            },
        );
        summaries.insert(
            "cid_sum_only".to_string(),
            SummaryDbRow {
                conversation_id: "cid_sum_only".to_string(),
                title: "From Summary".to_string(),
                ..SummaryDbRow::default()
            },
        );
        let mut hub = HashMap::new();
        hub.insert("cid_hub_only".to_string(), "From Hub".to_string());
        let mut vscdb = HashMap::new();
        vscdb.insert("cid_vsc_only".to_string(), "From VSCDB".to_string());

        assert_eq!(scanner.resolve_title(cid, &summaries, &hub, &vscdb), "测试标题");
        assert_eq!(scanner.resolve_title("cid_sum_only", &summaries, &hub, &vscdb), "From Summary");
        assert_eq!(scanner.resolve_title("cid_hub_only", &summaries, &hub, &vscdb), "From Hub");
        assert_eq!(scanner.resolve_title("cid_vsc_only", &summaries, &hub, &vscdb), "From VSCDB");

        // Block UNC / remote host media URI
        assert!(resolve_safe_local_media_path(r"\\evil\share\a.png").is_none());
        assert!(resolve_safe_local_media_path("file://evil/share/a.png").is_none());
        assert!(resolve_safe_local_media_path("file:///%5cevil%5ca.png").is_none());

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn preserves_large_user_input_media_and_half_line_tail_signature() {
        let td = env::temp_dir().join(format!("agy_transcript_large_half_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        let brain = td.join("brain");
        let ann = td.join("annotations");
        let cid = "cid_large_half_01";
        let logs = brain.join(cid).join(".system_generated").join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&ann).unwrap();

        let media_file = td.join("big_pic.png");
        fs::write(&media_file, vec![7u8; 8192]).unwrap();
        let media_uri = media_file.to_string_lossy().replace('\\', "/");
        // >20 KiB USER_INPUT line with media array near the end (previously corrupted by 16 KiB truncation!)
        let big_text = "x".repeat(22 * 1024);
        let line1 = format!(
            "{{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":1,\"created_at\":\"2026-12-08T11:00:00Z\",\"content\":\"{big_text}\",\"media\":[{{\"uri\":\"file:///{media_uri}\"}}]}}\n"
        );
        let line2 = "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"2026-12-08T11:00:05Z\",\"model\":\"Neon\",\"input_tokens\":50000,\"cache_read_tokens\":0,\"output_tokens\":200}\n";
        let half_line3 = "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":3,\"created_at\":\"2026-12-08T11:00:10Z\"";
        let tp = logs.join("transcript.jsonl");
        fs::write(&tp, format!("{line1}{line2}{half_line3}")).unwrap();

        let mut scanner = TranscriptScanner::new(brain.clone(), ann.clone());
        let e1 = scanner.read_transcript_cached(cid, &tp, None, true).unwrap();
        assert!(e1.has_user_explicit);
        assert_eq!(e1.raw_steps.len(), 1);
        assert_eq!(e1.raw_steps[0].active_media_count, 1);
        assert_eq!(e1.raw_steps[0].active_media_bytes, 8192);
        // Critical: tail_sig must STILL end with '\n' from line2 (NOT polluted by unterminated half_line3!)
        assert!(e1.tail_sig.ends_with(b"\n"), "tail_sig was poisoned by half-line!");
        assert_eq!(e1.offset, (line1.len() + line2.len()) as u64);

        // Complete half_line3 and verify bounded incremental read seamlessly picks up step 3
        let full_line3 = format!("{half_line3},\"model\":\"Neon\",\"input_tokens\":1000,\"cache_read_tokens\":49000,\"output_tokens\":150}}\n");
        fs::write(&tp, format!("{line1}{line2}{full_line3}")).unwrap();
        let e2 = scanner.read_transcript_cached(cid, &tp, None, true).unwrap();
        assert_eq!(e2.raw_steps.len(), 2);
        assert_eq!(e2.raw_steps[1].step_index, Some(3));
        assert_eq!(e2.raw_steps[1].cache_read_tokens, 49000);
        assert!(e2.tail_sig.ends_with(b"\n"));

        let _ = fs::remove_dir_all(&td);
    }
}
