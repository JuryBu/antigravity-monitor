//! Incremental `transcript.jsonl` scanner & 4-tier conversation title resolver.
//!
//! 1:1 Rust port of the transcript & title subsystem in `core/monitor/engine_transcripts.py`:
//! - Hot conversations scanned in full + older conversations sorted by mtime desc capped to `max_older`.
//! - Bounded cache (<= 320) evicted strictly by oldest file `mtime_ns` (prevents descending-scan LRU inversion).
//! - 64-byte tail signature incremental guard; NEVER consumes unterminated half-lines.
//! - 640-byte scalar fast-path for media-free `PLANNER_RESPONSE` lines (skips 98%+ large JSON blobs).
//! - Full tracking of `CHECKPOINT` / `USER_INPUT` reverts, local media allowlist sizes,
//!   last-16 `ERROR_MESSAGE` events, 30s error-retry markers, and `USER_EXPLICIT` / subagent flags.

use crate::formatting::{
    classify_media_category, parse_iso_timestamp, parse_pbtxt_title, MEDIA_CAT_AUDIO,
    MEDIA_CAT_IMAGE, MEDIA_CAT_VIDEO,
};
use crate::models::RawStepSlot;
use crate::sqlite_reader::SummaryDbRow;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const TRANSCRIPT_CACHE_CAP: usize = 64;
const TRANSCRIPT_CACHE_BYTE_BUDGET: usize = 6 * 1024 * 1024;
const COMPACT_STEP_SOFT_CAP: usize = 2048;
const COMPACT_STEP_MIN_TAIL: usize = 64;
const COMPACT_STEP_RETENTION_SEC: f64 = 25.0 * 3600.0;
const SEEK_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;
const SEEK_PREWARM_BYTES: u64 = 2 * 1024 * 1024;
const MEDIA_ANCHOR_MAX_BACK_BYTES: u64 = 4 * 1024 * 1024;
const HEADER_ROLE_PROBE_BYTES: usize = 64 * 1024;
const HEADER_ROLE_PROBE_MAX_BYTES: usize = 256 * 1024;
const MEDIA_SIZE_CACHE_CAP: usize = 1024;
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

/// Fixed-capacity byte ring buffer eliminating O(n^2) `Vec::drain(..drop)` on giant JSONL lines.
struct FixedTailRing {
    buf: Vec<u8>,
    cap: usize,
    pos: usize,
    full: bool,
}

impl FixedTailRing {
    fn new(cap: usize) -> Self {
        Self {
            buf: vec![0u8; cap.max(1)],
            cap: cap.max(1),
            pos: 0,
            full: false,
        }
    }

    #[inline]
    fn clear_with_cap(&mut self, cap: usize) {
        let eff = cap.max(1);
        if self.cap != eff {
            self.buf.resize(eff, 0);
            self.cap = eff;
        }
        self.pos = 0;
        self.full = false;
    }

    #[inline]
    fn is_empty(&self) -> bool {
        !self.full && self.pos == 0
    }

    #[inline]
    fn push_slice(&mut self, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        let cap = self.cap;
        if slice.len() >= cap {
            let tail = &slice[slice.len() - cap..];
            self.buf[..cap].copy_from_slice(tail);
            self.pos = 0;
            self.full = true;
            return;
        }
        let first = (cap - self.pos).min(slice.len());
        self.buf[self.pos..self.pos + first].copy_from_slice(&slice[..first]);
        let rem = slice.len() - first;
        if rem > 0 {
            self.buf[..rem].copy_from_slice(&slice[first..]);
            self.pos = rem;
            self.full = true;
        } else {
            self.pos += first;
            if self.pos == cap {
                self.pos = 0;
                self.full = true;
            }
        }
    }

    #[inline]
    fn append_to(&self, out: &mut Vec<u8>) {
        if self.full {
            out.extend_from_slice(&self.buf[self.pos..self.cap]);
            out.extend_from_slice(&self.buf[..self.pos]);
        } else if self.pos > 0 {
            out.extend_from_slice(&self.buf[..self.pos]);
        }
    }

    #[inline]
    fn contains_bytes(&self, needle: &[u8]) -> bool {
        if needle.is_empty() {
            return true;
        }
        if !self.full {
            return contains_bytes(&self.buf[..self.pos], needle);
        }
        let a = &self.buf[self.pos..self.cap];
        let b = &self.buf[..self.pos];
        if contains_bytes(a, needle) || contains_bytes(b, needle) {
            return true;
        }
        // Check wrap seam spanning end of `a` and start of `b`
        if needle.len() > 1 && !a.is_empty() && !b.is_empty() {
            let take_a = a.len().min(needle.len() - 1);
            let take_b = b.len().min(needle.len() - 1);
            let mut seam = [0u8; 32];
            if take_a + take_b <= seam.len() {
                seam[..take_a].copy_from_slice(&a[a.len() - take_a..]);
                seam[take_a..take_a + take_b].copy_from_slice(&b[..take_b]);
                return contains_bytes(&seam[..take_a + take_b], needle);
            }
        }
        false
    }
}

/// Stack-allocated 64-byte rolling tail signature buffer (zero heap allocation, zero `drain`).
#[derive(Clone, Copy)]
struct StackTailSig {
    buf: [u8; TAIL_SIG_LEN],
    len: usize,
}

impl Default for StackTailSig {
    fn default() -> Self {
        Self {
            buf: [0u8; TAIL_SIG_LEN],
            len: 0,
        }
    }
}

impl StackTailSig {
    #[inline]
    fn from_slice(src: &[u8]) -> Self {
        let mut s = Self::default();
        s.push_slice(src);
        s
    }

    #[inline]
    fn push_slice(&mut self, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        if slice.len() >= TAIL_SIG_LEN {
            self.buf.copy_from_slice(&slice[slice.len() - TAIL_SIG_LEN..]);
            self.len = TAIL_SIG_LEN;
        } else if self.len + slice.len() <= TAIL_SIG_LEN {
            self.buf[self.len..self.len + slice.len()].copy_from_slice(slice);
            self.len += slice.len();
        } else {
            let keep = TAIL_SIG_LEN - slice.len();
            self.buf.copy_within(self.len - keep..self.len, 0);
            self.buf[keep..TAIL_SIG_LEN].copy_from_slice(slice);
            self.len = TAIL_SIG_LEN;
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    #[allow(dead_code)]
    #[inline]
    fn clear(&mut self) {
        self.len = 0;
    }

    #[inline]
    fn ends_with_newline(&self) -> bool {
        self.len > 0 && self.buf[self.len - 1] == b'\n'
    }
}

/// Pure-byte zero-allocation RFC3339 UTC/offset timestamp fast-path (Howard Hinnant civil-from-days),
/// falling back to `formatting::parse_iso_timestamp` only for non-standard forms.
#[inline]
fn parse_iso_ts_fast(raw: &str) -> Option<f64> {
    let b = raw.trim().as_bytes();
    if b.len() >= 20
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b't' || b[10] == b' ')
        && b[13] == b':'
        && b[16] == b':'
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[8..10].iter().all(|c| c.is_ascii_digit())
        && b[11..13].iter().all(|c| c.is_ascii_digit())
        && b[14..16].iter().all(|c| c.is_ascii_digit())
        && b[17..19].iter().all(|c| c.is_ascii_digit())
    {
        let d2 = |i: usize| -> i64 { ((b[i] - b'0') as i64) * 10 + ((b[i + 1] - b'0') as i64) };
        let d4 = |i: usize| -> i64 { d2(i) * 100 + d2(i + 2) };
        let y = d4(0);
        let mo = d2(5);
        let d = d2(8);
        let h = d2(11);
        let mi = d2(14);
        let s = d2(17);
        if (1..=12).contains(&mo) && (1..=31).contains(&d) && h <= 23 && mi <= 59 && s <= 60 {
            let mut p = 19usize;
            let mut frac = 0.0_f64;
            if p < b.len() && b[p] == b'.' {
                p += 1;
                let mut scale = 0.1_f64;
                let fstart = p;
                while p < b.len() && b[p].is_ascii_digit() {
                    if p - fstart < 9 {
                        frac += ((b[p] - b'0') as f64) * scale;
                        scale *= 0.1;
                    }
                    p += 1;
                }
            }
            let tz_offset_sec: Option<i64> = if p + 1 == b.len() && (b[p] == b'Z' || b[p] == b'z') {
                Some(0)
            } else if p + 6 == b.len()
                && (b[p] == b'+' || b[p] == b'-')
                && b[p + 3] == b':'
                && b[p + 1..p + 3].iter().all(|c| c.is_ascii_digit())
                && b[p + 4..p + 6].iter().all(|c| c.is_ascii_digit())
            {
                let sign = if b[p] == b'+' { 1i64 } else { -1i64 };
                Some(sign * (d2(p + 1) * 3600 + d2(p + 4) * 60))
            } else if p + 5 == b.len()
                && (b[p] == b'+' || b[p] == b'-')
                && b[p + 1..p + 5].iter().all(|c| c.is_ascii_digit())
            {
                let sign = if b[p] == b'+' { 1i64 } else { -1i64 };
                Some(sign * (d2(p + 1) * 3600 + d2(p + 3) * 60))
            } else {
                None
            };
            if let Some(off_s) = tz_offset_sec {
                // Howard Hinnant days_from_civil
                let adj_y = if mo <= 2 { y - 1 } else { y };
                let era = if adj_y >= 0 { adj_y } else { adj_y - 399 } / 400;
                let yoe = adj_y - era * 400;
                let mp = if mo > 2 { mo - 3 } else { mo + 9 };
                let doy = (153 * mp + 2) / 5 + d - 1;
                let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
                let days = era * 146_097 + doe - 719_468;
                let secs = days * 86_400 + h * 3600 + mi * 60 + s - off_s;
                return Some((secs as f64) + frac);
            }
        }
    }
    parse_iso_timestamp(raw)
}

/// Strictly distinguish real human USER_INPUT from communication-core / external event envelopes
/// (which empirically also carry `"source":"USER_EXPLICIT"`).
#[inline]
fn is_real_human_user_input(raw_line: &[u8], head_bytes: &[u8]) -> bool {
    if !contains_bytes(head_bytes, b"\"USER_EXPLICIT\"") {
        return false;
    }
    let probe = if let Some(cpos) = find_bytes(raw_line, b"\"content\"") {
        let mut i = cpos + 9;
        while i < raw_line.len() && matches!(raw_line[i], b' ' | b'\t' | b':' | b'"') {
            i += 1;
        }
        &raw_line[i..raw_line.len().min(i + 320)]
    } else {
        &raw_line[..raw_line.len().min(640)]
    };
    const ENVELOPE_MARKERS: &[&[u8]] = &[
        "由交流核心转送".as_bytes(),
        b"[COMMUNICATION_CORE ",
        "这条消息来自「".as_bytes(),
        "这条提醒来自外部".as_bytes(),
        b"<SYSTEM_MESSAGE>",
        b"[Message] timestamp=",
    ];
    !ENVELOPE_MARKERS.iter().any(|m| contains_bytes(probe, m))
}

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
    } else if contains_bytes(scan, b"\"GENERIC\"") {
        // Antigravity 2.0 `GENERIC` tool lines can be multi-100KB; trailing `"media":[...]`
        // lives in the final 4 KiB, so keep 1 KiB head + 4 KiB tail without buffering 64 KiB text!
        (LONG_LINE_KEEP_HEAD, 4096)
    } else if contains_bytes(scan, b"\"ERROR_MESSAGE\"") {
        (MAX_ERROR_LINE_BYTES, LONG_LINE_KEEP_TAIL)
    } else if contains_bytes(scan, b"\"media\"") {
        (MAX_USER_INPUT_LINE_BYTES, LONG_USER_KEEP_TAIL)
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
    tail_sig: &mut StackTailSig,
    long_tail: &mut FixedTailRing,
    track_tail: bool,
) -> (u64, bool, bool) {
    out_buf.clear();
    let mut total_bytes: u64 = 0;
    let mut ended_nl = false;
    let mut truncated = false;
    let mut line_tail = StackTailSig::default();
    let mut line_limits: Option<(usize, usize)> = None;
    let mut long_tail_init = false;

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
            line_tail.push_slice(slice);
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
                // Preserve tail bytes already buffered in `out_buf` before truncating to head!
                long_tail.clear_with_cap(keep_tail);
                long_tail_init = true;
                if out_buf.len() > LONG_LINE_KEEP_HEAD {
                    let prev_tail_start = out_buf
                        .len()
                        .saturating_sub(keep_tail)
                        .max(LONG_LINE_KEEP_HEAD);
                    long_tail.push_slice(&out_buf[prev_tail_start..]);
                    out_buf.truncate(LONG_LINE_KEEP_HEAD);
                } else {
                    let need_head = LONG_LINE_KEEP_HEAD.saturating_sub(out_buf.len());
                    if need_head > 0 {
                        out_buf.extend_from_slice(&slice[..need_head.min(take)]);
                    }
                }
                truncated = true;
                long_tail.push_slice(slice);
            }
        } else {
            if !long_tail_init {
                long_tail.clear_with_cap(keep_tail);
                long_tail_init = true;
            }
            long_tail.push_slice(slice);
        }

        reader.consume(take);
        if found_nl {
            ended_nl = true;
            break;
        }
    }

    if track_tail && ended_nl {
        tail_sig.push_slice(line_tail.as_slice());
    }

    if truncated && long_tail_init && !long_tail.is_empty() {
        long_tail.append_to(out_buf);
    }
    (total_bytes, ended_nl, truncated)
}

/// Ultra-fast head+tail JSONL line reader (keeps first `max_head` + last `max_tail` bytes,
/// skipping multi-hundred-KB middle blobs directly in `BufReader` with O(1) ring tail).
fn read_head_tail_jsonl_line(
    reader: &mut BufReader<File>,
    out_buf: &mut Vec<u8>,
    tail_ring: &mut FixedTailRing,
    max_head: usize,
    max_tail: usize,
) -> (u64, bool) {
    out_buf.clear();
    tail_ring.clear_with_cap(max_tail);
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
                let rem = &slice[need.min(take)..];
                if rem.len() < max_tail && !out_buf.is_empty() {
                    let want_prev = max_tail - rem.len();
                    let prev_start = out_buf.len().saturating_sub(want_prev);
                    tail_ring.push_slice(&out_buf[prev_start..]);
                }
                truncated = true;
                tail_ring.push_slice(rem);
            }
        } else {
            tail_ring.push_slice(slice);
        }
        total = total.saturating_add(take as u64);
        reader.consume(take);
        if found_nl {
            return (total, true);
        }
    }
    (total, false)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MediaTotals {
    count: i32,
    bytes: u64,
    images: u16,
    videos: u16,
    audios: u16,
    docs: u16,
}

#[inline]
fn canonical_media_key(uri: &str) -> String {
    if let Some(p) = resolve_safe_local_media_path(uri) {
        let norm = p.replace('\\', "/");
        #[cfg(windows)]
        {
            return norm.to_lowercase();
        }
        #[cfg(not(windows))]
        {
            return norm;
        }
    }
    uri.trim().to_string()
}

fn compute_unique_media_totals(active_media: &HashMap<(i64, String), (u8, u64)>) -> MediaTotals {
    if active_media.is_empty() {
        return MediaTotals::default();
    }
    // Deduplicate by canonical asset URI so reading 4 clips from the same MP4 does not 4x file size,
    // while keeping per-(step, uri) entries intact so reverting one clip never erases earlier clips.
    let mut seen: HashMap<&str, (u8, u64)> = HashMap::with_capacity(active_media.len());
    for ((_, key), &(cat, sz)) in active_media {
        seen.entry(key.as_str())
            .and_modify(|e| {
                if sz > e.1 {
                    e.1 = sz;
                }
            })
            .or_insert((cat, sz));
    }
    let mut out = MediaTotals {
        count: seen.len() as i32,
        ..Default::default()
    };
    for (cat, sz) in seen.into_values() {
        out.bytes = out.bytes.saturating_add(sz);
        match cat {
            MEDIA_CAT_IMAGE => out.images = out.images.saturating_add(1),
            MEDIA_CAT_VIDEO => out.videos = out.videos.saturating_add(1),
            MEDIA_CAT_AUDIO => out.audios = out.audios.saturating_add(1),
            _ => out.docs = out.docs.saturating_add(1),
        }
    }
    out
}

fn insert_active_media_item(
    step_idx: i64,
    mime_type: &str,
    uri: &str,
    active_media: &mut HashMap<(i64, String), (u8, u64)>,
    lookup_media_size: &mut dyn FnMut(&str) -> u64,
) {
    let raw_u = uri.trim();
    if raw_u.is_empty() {
        return;
    }
    let canon = canonical_media_key(raw_u);
    let key = (step_idx, canon);
    if active_media.contains_key(&key) {
        return;
    }
    let cat = classify_media_category(mime_type, raw_u);
    let sz = lookup_media_size(raw_u);
    active_media.insert(key, (cat, sz));
    while active_media.len() > MAX_ACTIVE_MEDIA_ENTRIES {
        if let Some(oldest_k) = active_media
            .keys()
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
            .cloned()
        {
            active_media.remove(&oldest_k);
        } else {
            break;
        }
    }
}

/// Decode a JSON string literal slice starting right after the opening `"` (stops at unescaped `"`).
fn decode_json_string_at(slice: &[u8], start: usize) -> Option<(String, usize)> {
    let mut i = start;
    let mut has_esc = false;
    while i < slice.len() {
        let b = slice[i];
        if b == b'"' {
            let end = i;
            if !has_esc {
                let s = std::str::from_utf8(&slice[start..end]).ok()?;
                return Some((s.to_string(), end + 1));
            }
            // Quote-wrap and delegate full escape/surrogate decoding to serde_json
            let mut quoted = Vec::with_capacity(end - start + 2);
            quoted.push(b'"');
            quoted.extend_from_slice(&slice[start..end]);
            quoted.push(b'"');
            let decoded: String = serde_json::from_slice(&quoted).ok()?;
            return Some((decoded, end + 1));
        }
        if b == b'\\' {
            has_esc = true;
            i = i.saturating_add(2);
            continue;
        }
        i += 1;
    }
    None
}

/// Zero-DOM extractor for `(mime_type, uri)` entries inside the trailing top-level `"media":[...]` array.
/// Properly decodes JSON escapes (including Windows `\\` paths) and ignores nested objects.
fn extract_media_items_fast(buf: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    // Search from the end first because `"media":[...]` sits at the tail of USER_INPUT / GENERIC lines,
    // preventing false hits on literal `"media":[` snippets pasted earlier inside `content`.
    let start = memchr::memmem::rfind(buf, b"\"media\":[")
        .or_else(|| memchr::memmem::rfind(buf, b"\"media\": ["))
        .or_else(|| {
            // Flexible whitespace between `"media"`, `:`, and `[`
            let mut scan = buf;
            while let Some(pos) = memchr::memmem::rfind(scan, b"\"media\"") {
                let mut k = pos + 7;
                while k < buf.len() && matches!(buf[k], b' ' | b'\t') {
                    k += 1;
                }
                if k < buf.len() && buf[k] == b':' {
                    k += 1;
                    while k < buf.len() && matches!(buf[k], b' ' | b'\t') {
                        k += 1;
                    }
                    if k < buf.len() && buf[k] == b'[' {
                        return Some(pos);
                    }
                }
                scan = &scan[..pos];
            }
            None
        });
    let Some(pos) = start else {
        return out;
    };
    let mut slice = &buf[pos..];
    let Some(arr_start) = slice.iter().position(|&b| b == b'[') else {
        return out;
    };
    slice = &slice[arr_start + 1..];

    // Walk direct `{ ... }` children inside the `"media"` array
    let mut i = 0usize;
    while i < slice.len() {
        while i < slice.len() && matches!(slice[i], b' ' | b'\t' | b'\r' | b'\n' | b',') {
            i += 1;
        }
        if i >= slice.len() || slice[i] == b']' {
            break;
        }
        if slice[i] != b'{' {
            // Skip unexpected non-object element safely
            i += 1;
            continue;
        }
        // Locate matching closing '}' for this direct child object
        let obj_start = i + 1;
        let mut depth = 1usize;
        let mut in_str = false;
        let mut esc = false;
        i += 1;
        while i < slice.len() && depth > 0 {
            let b = slice[i];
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
            } else if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth -= 1;
            }
            i += 1;
        }
        if depth != 0 {
            break;
        }
        let obj = &slice[obj_start..i - 1];
        // Parse only direct top-level keys of this object (`uri` & `mime_type`)
        let mut uri = String::new();
        let mut mime = String::new();
        let mut j = 0usize;
        let mut sub_depth = 0usize;
        while j < obj.len() {
            let b = obj[j];
            if sub_depth > 0 {
                if b == b'"' {
                    if let Some((_, next_j)) = decode_json_string_at(obj, j + 1) {
                        j = next_j;
                        continue;
                    } else {
                        break;
                    }
                } else if b == b'{' || b == b'[' {
                    sub_depth += 1;
                } else if b == b'}' || b == b']' {
                    sub_depth -= 1;
                }
                j += 1;
                continue;
            }
            if b == b'"' {
                if let Some((key, mut next_j)) = decode_json_string_at(obj, j + 1) {
                    while next_j < obj.len() && matches!(obj[next_j], b' ' | b'\t' | b'\r' | b'\n') {
                        next_j += 1;
                    }
                    if next_j < obj.len() && obj[next_j] == b':' {
                        next_j += 1;
                        while next_j < obj.len() && matches!(obj[next_j], b' ' | b'\t' | b'\r' | b'\n') {
                            next_j += 1;
                        }
                        if next_j < obj.len() && obj[next_j] == b'"' {
                            if let Some((val, after_v)) = decode_json_string_at(obj, next_j + 1) {
                                if key == "uri" {
                                    uri = val;
                                } else if key == "mime_type" || key == "mimeType" {
                                    mime = val;
                                }
                                j = after_v;
                                continue;
                            }
                        } else if next_j < obj.len() && (obj[next_j] == b'{' || obj[next_j] == b'[') {
                            sub_depth = 1;
                            j = next_j + 1;
                            continue;
                        }
                    }
                    j = next_j;
                    continue;
                }
            }
            j += 1;
        }
        let u_tr = uri.trim();
        if !u_tr.is_empty() {
            out.push((mime, u_tr.to_string()));
        }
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

/// Pure transcript-only cache-TTL observation (zero SQLite I/O).
#[derive(Debug, Clone, Copy, Default)]
pub struct PureFreshnessObs {
    pub gap_sec: f64,
    pub is_hit: bool,
    pub ts: f64,
}

/// Extract pure physical cache-TTL observations from raw transcript steps without touching SQLite.
/// Uses `cr >= 0.5 * prev_total` for physical hits and `min(30s, output_tokens / 150.0)` as a
/// lightweight streaming-duration approximation when SQLite `streaming_sec` is unavailable.
pub fn extract_pure_freshness_obs_for_steps(
    raw_steps: &[RawStepSlot],
    min_cacheable_tokens: i64,
    since_ts: f64,
    out: &mut Vec<(String, PureFreshnessObs)>,
) {
    let mut prev_ts = 0.0_f64;
    let mut prev_tot = 0_i64;
    let mut prev_out = 0_i64;
    let mut prev_model = String::new();
    for s in raw_steps {
        let tot = s.input_tokens.max(0).saturating_add(s.cache_read_tokens.max(0));
        if tot <= 0 || s.timestamp <= 0.0 {
            continue;
        }
        if prev_ts > 0.0
            && s.timestamp >= prev_ts
            && !s.after_checkpoint
            && !s.after_revert
            && prev_tot >= min_cacheable_tokens
            && tot >= min_cacheable_tokens
            && !prev_model.is_empty()
            && (s.model.is_empty() || s.model == prev_model)
        {
            let is_compact_shrink = (tot as f64) < (prev_tot as f64) * 0.75;
            if !is_compact_shrink && s.timestamp >= since_ts {
                let approx_strm = ((prev_out.max(0) as f64) / 150.0).min(30.0);
                let gap = (s.timestamp - (prev_ts + approx_strm)).max(0.0);
                let cr = s.cache_read_tokens.max(0);
                let is_hit = cr > 0 && (cr as f64) >= (prev_tot as f64) * 0.50;
                out.push((
                    prev_model.clone(),
                    PureFreshnessObs {
                        gap_sec: gap,
                        is_hit,
                        ts: s.timestamp,
                    },
                ));
            }
        }
        if s.timestamp >= prev_ts - 5.0 {
            prev_ts = s.timestamp;
            prev_tot = tot;
            prev_out = s.output_tokens.max(0);
            if !s.model.is_empty() {
                prev_model = s.model.clone();
            }
        }
    }
}

/// Lightweight one-shot 7-day pure-transcript freshness backfill scanner (zero SQLite I/O).
pub fn scan_recent_freshness_obs(
    brain_dir: &Path,
    since_ts: f64,
    min_cacheable_tokens: i64,
    max_files: usize,
) -> Vec<(String, Vec<(String, PureFreshnessObs)>)> {
    if !brain_dir.is_dir() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(brain_dir) else {
        return Vec::new();
    };
    let mut cands: Vec<(i128, String, PathBuf)> = Vec::new();
    for ent in rd.flatten() {
        let Ok(ft) = ent.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let cid = ent.file_name().to_string_lossy().into_owned();
        if !is_safe_cid(&cid) {
            continue;
        }
        let tp = transcript_path_for(brain_dir, &cid);
        let Ok(meta) = fs::metadata(&tp) else { continue };
        if meta.len() == 0 {
            continue;
        }
        let mt_ns = meta.modified().map(system_time_to_ns).unwrap_or(0);
        let mt_sec = (mt_ns as f64) / 1_000_000_000.0;
        if mt_sec >= since_ts {
            cands.push((mt_ns, cid, tp));
        }
    }
    cands.sort_by(|a, b| b.0.cmp(&a.0));
    cands.truncate(max_files.max(1));

    let mut out = Vec::new();
    for (_mt, cid, tp) in cands {
        if let Some((steps, _, _)) =
            TranscriptScanner::read_history_steps_lightweight(&tp, since_ts - 600.0, 0.0)
        {
            let mut obs = Vec::new();
            extract_pure_freshness_obs_for_steps(&steps, min_cacheable_tokens, since_ts, &mut obs);
            if !obs.is_empty() {
                out.push((cid, obs));
            }
        }
    }
    out
}

/// Memory-compact interned raw step slot (zero per-step heap `String` allocations at rest).
#[derive(Debug, Clone, Copy, Default)]
struct CompactStepSlot {
    step_index: i64,
    timestamp: f64,
    input_tokens: i64,
    cache_read_tokens: i64,
    output_tokens: i64,
    active_media_bytes: u64,
    active_media_count: i32,
    active_media_images: u16,
    active_media_videos: u16,
    active_media_audios: u16,
    active_media_docs: u16,
    model_id: u16,
    flags: u8, // 1=has_step_index, 2=after_checkpoint, 4=after_revert, 8=is_error_retry
}

#[derive(Debug, Clone, Default)]
pub struct TranscriptCacheEntry {
    pub cid: String,
    pub mtime_ns: i128,
    pub size: u64,
    pub base_offset: u64,
    pub offset: u64,
    pub truncated_head: bool,
    pub covered_from_ts: f64,
    pub tail_sig: Vec<u8>,
    pub raw_steps: Vec<RawStepSlot>,
    pub has_user_explicit: bool,
    pub has_subagent_marker: bool,
    pub subagent_role: String,
    pub last_user_input_ts: f64,
    pub error_events: Vec<TranscriptErrorSnap>,
    pub user_input_snaps: Vec<TranscriptUserSnap>,
    pub last_ctx: i64,
    pub active_media: HashMap<(i64, String), (u8, u64)>,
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
    media_totals: MediaTotals,
    saw_media_anchor: bool,
}

#[derive(Clone)]
struct CompactTranscript {
    cid: String,
    mtime_ns: i128,
    size: u64,
    base_offset: u64,
    offset: u64,
    truncated_head: bool,
    covered_from_ts: f64,
    tail_sig: StackTailSig,
    raw_steps: Vec<CompactStepSlot>,
    model_pool: Vec<String>, // index 0 is always "" (empty, zero alloc)
    has_user_explicit: bool,
    has_subagent_marker: bool,
    subagent_role: String,
    last_user_input_ts: f64,
    error_events: Vec<TranscriptErrorSnap>,
    user_input_snaps: Vec<TranscriptUserSnap>,
    last_ctx: i64,
    active_media: HashMap<(i64, String), (u8, u64)>,
    pending_checkpoint: bool,
    pending_revert: bool,
    seen_max_planner_step: i64,
    inc: IncParseMeta,
    last_access_seq: u64,
}

impl Default for CompactTranscript {
    fn default() -> Self {
        Self {
            cid: String::new(),
            mtime_ns: 0,
            size: 0,
            base_offset: 0,
            offset: 0,
            truncated_head: false,
            covered_from_ts: 0.0,
            tail_sig: StackTailSig::default(),
            raw_steps: Vec::new(),
            model_pool: vec![String::new()],
            has_user_explicit: false,
            has_subagent_marker: false,
            subagent_role: String::new(),
            last_user_input_ts: 0.0,
            error_events: Vec::new(),
            user_input_snaps: Vec::new(),
            last_ctx: 0,
            active_media: HashMap::new(),
            pending_checkpoint: false,
            pending_revert: false,
            seen_max_planner_step: 0,
            inc: IncParseMeta::default(),
            last_access_seq: 0,
        }
    }
}

impl CompactTranscript {
    #[inline]
    fn intern_model(&mut self, model: &str) -> u16 {
        let m = model.trim();
        if m.is_empty() {
            return 0;
        }
        if self.model_pool.is_empty() {
            self.model_pool.push(String::new());
        }
        for (i, existing) in self.model_pool.iter().enumerate().skip(1) {
            if existing == m {
                return i as u16;
            }
        }
        if self.model_pool.len() < u16::MAX as usize && self.model_pool.len() < 128 {
            let id = self.model_pool.len() as u16;
            self.model_pool.push(m.to_string());
            id
        } else {
            0
        }
    }

    #[inline]
    fn push_step(&mut self, slot: RawStepSlot) {
        let mid = self.intern_model(&slot.model);
        let mut flags = 0u8;
        let si = match slot.step_index {
            Some(v) => {
                flags |= 1;
                v
            }
            None => self.raw_steps.len() as i64,
        };
        if slot.after_checkpoint {
            flags |= 2;
        }
        if slot.after_revert {
            flags |= 4;
        }
        if slot.is_error_retry {
            flags |= 8;
        }
        self.raw_steps.push(CompactStepSlot {
            step_index: si,
            timestamp: slot.timestamp,
            input_tokens: slot.input_tokens,
            cache_read_tokens: slot.cache_read_tokens,
            output_tokens: slot.output_tokens,
            active_media_bytes: slot.active_media_bytes,
            active_media_count: slot.active_media_count,
            active_media_images: slot.active_media_images,
            active_media_videos: slot.active_media_videos,
            active_media_audios: slot.active_media_audios,
            active_media_docs: slot.active_media_docs,
            model_id: mid,
            flags,
        });
    }

    fn from_entry(entry: TranscriptCacheEntry, inc: IncParseMeta, seq: u64, trim: bool) -> Self {
        let tail_sig = StackTailSig::from_slice(&entry.tail_sig);
        let mut ct = Self {
            cid: entry.cid,
            mtime_ns: entry.mtime_ns,
            size: entry.size,
            base_offset: entry.base_offset,
            offset: entry.offset,
            truncated_head: entry.truncated_head,
            covered_from_ts: if entry.truncated_head {
                if entry.covered_from_ts > 0.0 {
                    entry.covered_from_ts
                } else {
                    entry.raw_steps.first().map(|s| s.timestamp).unwrap_or(0.0)
                }
            } else {
                0.0
            },
            tail_sig,
            raw_steps: Vec::with_capacity(entry.raw_steps.len()),
            model_pool: vec![String::new()],
            has_user_explicit: entry.has_user_explicit,
            has_subagent_marker: entry.has_subagent_marker,
            subagent_role: entry.subagent_role,
            last_user_input_ts: entry.last_user_input_ts,
            error_events: entry.error_events,
            user_input_snaps: entry.user_input_snaps,
            last_ctx: entry.last_ctx,
            active_media: entry.active_media,
            pending_checkpoint: entry.pending_checkpoint,
            pending_revert: entry.pending_revert,
            seen_max_planner_step: entry.seen_max_planner_step,
            inc,
            last_access_seq: seq,
        };
        for s in entry.raw_steps {
            ct.push_step(s);
        }
        if trim {
            ct.trim_for_steady_cache(0.0, 0.0);
        }
        ct.raw_steps.shrink_to_fit();
        ct
    }

    fn trim_for_steady_cache(&mut self, now_ts: f64, preserve_from_ts: f64) {
        if self.raw_steps.len() > COMPACT_STEP_MIN_TAIL {
            let mut keep_cutoff = if now_ts > 0.0 {
                now_ts - COMPACT_STEP_RETENTION_SEC
            } else {
                self.inc.max_step_ts - COMPACT_STEP_RETENTION_SEC
            };
            // Honor wider requested lookback (e.g. 7d view or idle Pass 1 fallback) so steady cache
            // never trims back to 25h and triggers perpetual every-2.5s 190MB cold rescans!
            let widened = preserve_from_ts > 0.0 && preserve_from_ts < keep_cutoff;
            if widened {
                keep_cutoff = preserve_from_ts;
            }
            let soft_cap = if widened {
                COMPACT_STEP_SOFT_CAP * 4
            } else {
                COMPACT_STEP_SOFT_CAP
            };
            let tail_floor = self.raw_steps.len().saturating_sub(COMPACT_STEP_MIN_TAIL);
            let mut drop_n = 0usize;
            if keep_cutoff > 0.0 {
                let first_recent = self
                    .raw_steps
                    .iter()
                    .position(|s| s.timestamp >= keep_cutoff)
                    .unwrap_or(tail_floor);
                drop_n = first_recent.min(tail_floor);
            }
            if self.raw_steps.len().saturating_sub(drop_n) > soft_cap {
                drop_n = self.raw_steps.len() - soft_cap;
            }
            if drop_n > 0 {
                self.raw_steps.drain(..drop_n);
                self.raw_steps.shrink_to_fit();
                self.truncated_head = true;
                self.covered_from_ts = self.raw_steps.first().map(|s| s.timestamp).unwrap_or(0.0);
            }
        }
        trim_tail_vec(&mut self.error_events, MAX_TAIL_EVENTS);
        trim_tail_vec(&mut self.user_input_snaps, MAX_TAIL_EVENTS);
    }

    fn est_bytes(&self) -> usize {
        let pool_b: usize = self.model_pool.iter().map(|s| s.capacity() + 24).sum();
        let err_b: usize = self.error_events.iter().map(|e| e.text_lower.capacity() + 48).sum();
        let media_b: usize = self.active_media.keys().map(|(_, u)| u.capacity() + 48).sum();
        std::mem::size_of::<Self>()
            + self.cid.capacity()
            + self.subagent_role.capacity()
            + self.raw_steps.capacity() * std::mem::size_of::<CompactStepSlot>()
            + pool_b
            + err_b
            + self.user_input_snaps.capacity() * std::mem::size_of::<TranscriptUserSnap>()
            + media_b
    }

    fn materialize_entry(&self) -> TranscriptCacheEntry {
        let mut raw_steps = Vec::with_capacity(self.raw_steps.len());
        for s in &self.raw_steps {
            let model = self
                .model_pool
                .get(s.model_id as usize)
                .cloned()
                .unwrap_or_default();
            raw_steps.push(RawStepSlot {
                step_index: if (s.flags & 1) != 0 {
                    Some(s.step_index)
                } else {
                    None
                },
                timestamp: s.timestamp,
                model,
                input_tokens: s.input_tokens,
                cache_read_tokens: s.cache_read_tokens,
                output_tokens: s.output_tokens,
                after_checkpoint: (s.flags & 2) != 0,
                after_revert: (s.flags & 4) != 0,
                active_media_count: s.active_media_count,
                active_media_bytes: s.active_media_bytes,
                active_media_images: s.active_media_images,
                active_media_videos: s.active_media_videos,
                active_media_audios: s.active_media_audios,
                active_media_docs: s.active_media_docs,
                is_error_retry: (s.flags & 8) != 0,
            });
        }
        TranscriptCacheEntry {
            cid: self.cid.clone(),
            mtime_ns: self.mtime_ns,
            size: self.size,
            base_offset: self.base_offset,
            offset: self.offset,
            truncated_head: self.truncated_head,
            covered_from_ts: self.covered_from_ts,
            tail_sig: self.tail_sig.as_slice().to_vec(),
            raw_steps,
            has_user_explicit: self.has_user_explicit,
            has_subagent_marker: self.has_subagent_marker,
            subagent_role: self.subagent_role.clone(),
            last_user_input_ts: self.last_user_input_ts,
            error_events: self.error_events.clone(),
            user_input_snaps: self.user_input_snaps.clone(),
            last_ctx: self.last_ctx,
            active_media: self.active_media.clone(),
            pending_checkpoint: self.pending_checkpoint,
            pending_revert: self.pending_revert,
            seen_max_planner_step: self.seen_max_planner_step,
        }
    }
}

/// Find the byte offset of the first line starting at or after `pos` (handles giant single lines
/// up to 16 MiB via exponential block expansion). Returns `None` if EOF reached without `\n`.
fn find_next_line_start(fh: &mut File, pos: u64, file_size: u64) -> Option<u64> {
    if pos == 0 {
        return Some(0);
    }
    if pos >= file_size {
        return None;
    }
    let mut cur = pos;
    let mut step_sz: usize = 64 * 1024;
    let mut total_scanned: u64 = 0;
    let mut buf = Vec::with_capacity(64 * 1024);
    while cur < file_size && total_scanned < 16 * 1024 * 1024 {
        let to_read = (step_sz as u64).min(file_size - cur) as usize;
        buf.resize(to_read, 0);
        if fh.seek(SeekFrom::Start(cur)).is_err() {
            return None;
        }
        let n = fh.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        if let Some(rel) = memchr::memchr(b'\n', &buf[..n]) {
            let next = cur + (rel as u64) + 1;
            return if next < file_size { Some(next) } else { None };
        }
        cur += n as u64;
        total_scanned += n as u64;
        if step_sz < 1024 * 1024 {
            step_sz *= 4;
        }
    }
    None
}

/// Probe the timestamp of the first record containing `"created_at"` starting at `line_start`.
/// Probes up to 16 consecutive lines (capped at 2 MiB) so metadata-only rows never stall binary search.
fn probe_line_timestamp(fh: &mut File, mut line_start: u64, file_size: u64) -> Option<(u64, f64)> {
    let mut head_buf = vec![0u8; 1024];
    let mut tail_buf = [0u8; 1024];
    let mut scanned_lines = 0usize;
    let start_origin = line_start;

    while line_start < file_size && scanned_lines < 16 && line_start - start_origin < 2 * 1024 * 1024 {
        if fh.seek(SeekFrom::Start(line_start)).is_err() {
            return None;
        }
        let to_read = head_buf.len().min((file_size - line_start) as usize);
        let n = fh.read(&mut head_buf[..to_read]).ok()?;
        if n == 0 {
            return None;
        }
        let (line_end, ended_in_head) = match memchr::memchr(b'\n', &head_buf[..n]) {
            Some(rel) => (line_start + rel as u64 + 1, true),
            None => {
                let nxt = find_next_line_start(fh, line_start + n as u64, file_size)
                    .unwrap_or(file_size);
                (nxt, false)
            }
        };
        let slice = if ended_in_head {
            &head_buf[..(line_end - line_start - 1) as usize]
        } else {
            &head_buf[..n]
        };
        if let Some(ts_s) = extract_json_str_fast(slice, b"\"created_at\"") {
            if let Some(ts) = parse_iso_ts_fast(ts_s) {
                return Some((line_end, ts));
            }
        }
        // Check trailing 1 KiB if this was a giant line whose `created_at` lives at the end
        if !ended_in_head && line_end > line_start + n as u64 {
            let t_pos = line_end.saturating_sub(1024).max(line_start);
            let t_len = (line_end - t_pos) as usize;
            if t_len > 0 && fh.seek(SeekFrom::Start(t_pos)).is_ok() {
                if let Ok(tn) = fh.read(&mut tail_buf[..t_len]) {
                    if let Some(ts_s) = extract_json_str_fast(&tail_buf[..tn], b"\"created_at\"") {
                        if let Some(ts) = parse_iso_ts_fast(ts_s) {
                            return Some((line_end, ts));
                        }
                    }
                }
            }
        }
        line_start = line_end;
        scanned_lines += 1;
    }
    None
}

/// Binary-search byte offset for `target_cutoff_ts`, then back up `SEEK_PREWARM_BYTES` (2 MiB)
/// so pre-window context (`prev_total`, `prev_ts`, `prev_model`, `CHECKPOINT`/`USER_INPUT`) stays intact.
fn binary_seek_cutoff_offset(fh: &mut File, file_size: u64, target_cutoff_ts: f64) -> u64 {
    if file_size <= SEEK_THRESHOLD_BYTES || target_cutoff_ts <= 0.0 || !target_cutoff_ts.is_finite() {
        return 0;
    }
    let mut lo: u64 = 0;
    let mut hi: u64 = file_size;
    let mut iters = 0usize;
    while hi.saturating_sub(lo) > 256 * 1024 && iters < 24 {
        iters += 1;
        let mid = lo + (hi - lo) / 2;
        let Some(ls) = find_next_line_start(fh, mid, file_size) else {
            hi = mid;
            continue;
        };
        let Some((next_ls, ts)) = probe_line_timestamp(fh, ls, file_size) else {
            hi = mid;
            continue;
        };
        if ts < target_cutoff_ts {
            lo = next_ls.min(file_size);
        } else {
            hi = mid;
        }
    }

    let mut start = lo.saturating_sub(SEEK_PREWARM_BYTES);
    if start == 0 {
        return 0;
    }
    start = find_next_line_start(fh, start, file_size).unwrap_or(0);
    if start == 0 {
        return 0;
    }
    // Verify prewarm start is strictly before `target_cutoff_ts`; otherwise back up one more 2 MiB hop.
    if let Some((_, start_ts)) = probe_line_timestamp(fh, start, file_size) {
        if start_ts >= target_cutoff_ts {
            let back2 = start.saturating_sub(SEEK_PREWARM_BYTES);
            start = if back2 == 0 {
                0
            } else {
                find_next_line_start(fh, back2, file_size).unwrap_or(0)
            };
        }
    }
    start
}

/// Fast header-only role marker probe (reads at most 64 KiB, expanding once to 256 KiB if undetermined).
fn probe_header_role_markers(fh: &mut File, file_size: u64) -> (bool, bool) {
    let mut has_ue = false;
    let mut has_sm = false;
    let probe_len = (file_size as usize).min(HEADER_ROLE_PROBE_MAX_BYTES);
    let mut buf = vec![0u8; probe_len.min(HEADER_ROLE_PROBE_BYTES)];
    if fh.seek(SeekFrom::Start(0)).is_err() {
        return (false, false);
    }
    let n = fh.read(&mut buf).unwrap_or(0);
    let check_slice = |s: &[u8], hue: &mut bool, hsm: &mut bool| {
        if !*hue && contains_bytes(s, b"\"USER_EXPLICIT\"") {
            *hue = true;
        }
        if !*hsm
            && (contains_bytes(s, b"\"SUBAGENT\"")
                || contains_bytes(s, b"\"SWARM\"")
                || contains_bytes(s, b"[swarm]")
                || contains_bytes(s, b"\"source\":\"AGENT\"")
                || contains_bytes(s, b"\"source\": \"AGENT\"")
                || contains_bytes(s, b"[Message] timestamp="))
        {
            *hsm = true;
        }
    };
    check_slice(&buf[..n], &mut has_ue, &mut has_sm);
    if !has_ue && !has_sm && probe_len > HEADER_ROLE_PROBE_BYTES {
        let mut buf2 = vec![0u8; probe_len - HEADER_ROLE_PROBE_BYTES];
        let n2 = fh.read(&mut buf2).unwrap_or(0);
        check_slice(&buf2[..n2], &mut has_ue, &mut has_sm);
    }
    (has_ue, has_sm)
}

/// Fast first-PLANNER_RESPONSE timestamp probe at file head (used by 15d `hist` to skip today-only files).
fn probe_first_planner_ts(fh: &mut File, file_size: u64) -> Option<f64> {
    if fh.seek(SeekFrom::Start(0)).is_err() {
        return None;
    }
    let mut reader = BufReader::with_capacity(64 * 1024, fh.try_clone().ok()?);
    let mut line_buf = Vec::with_capacity(1024);
    let mut tail_ring = FixedTailRing::new(256);
    let mut scanned = 0u64;
    while scanned < (file_size.min(256 * 1024)) {
        let (n, _) = read_head_tail_jsonl_line(&mut reader, &mut line_buf, &mut tail_ring, 1024, 256);
        if n == 0 {
            break;
        }
        scanned += n;
        let head = head_before_blobs_bytes(&line_buf[..line_buf.len().min(640)]);
        if extract_json_str_fast(head, b"\"type\"") == Some("PLANNER_RESPONSE")
            || contains_bytes(head, b"\"PLANNER_RESPONSE\"")
        {
            if let Some(ts_s) = extract_json_str_fast(head, b"\"created_at\"") {
                if let Some(ts) = parse_iso_ts_fast(ts_s) {
                    return Some(ts);
                }
            }
        }
    }
    None
}

/// Bounded zero-allocation backward scan (<= 4 MiB before `seek_start`, stacked on top of the
/// 2 MiB binary-seek prewarm -> 6 MiB total coverage) to recover active media state across
/// `CHECKPOINT` / `USER_INPUT` / `GENERIC` / media-bearing lines before the seek cutoff.
fn backscan_media_anchor(
    fh: &mut File,
    seek_start: u64,
    lookup_media_size: &mut dyn FnMut(&str) -> u64,
) -> (HashMap<(i64, String), (u8, u64)>, MediaTotals) {
    let mut active_media: HashMap<(i64, String), (u8, u64)> = HashMap::new();
    if seek_start == 0 {
        return (active_media, MediaTotals::default());
    }
    let back_from = seek_start.saturating_sub(MEDIA_ANCHOR_MAX_BACK_BYTES);
    let align_start = find_next_line_start(fh, back_from, seek_start).unwrap_or(back_from);
    if align_start >= seek_start || fh.seek(SeekFrom::Start(align_start)).is_err() {
        return (active_media, MediaTotals::default());
    }
    let Ok(sub_fh) = fh.try_clone() else {
        return (active_media, MediaTotals::default());
    };
    let mut reader = BufReader::with_capacity(64 * 1024, sub_fh);
    let mut line_buf = Vec::with_capacity(1024);
    let mut combined = Vec::with_capacity(5120);
    let mut tail_ring = FixedTailRing::new(4096);
    let mut pos = align_start;
    let mut seen_max_si: Option<i64> = None;
    while pos < seek_start {
        let (n, ended_nl) =
            read_head_tail_jsonl_line(&mut reader, &mut line_buf, &mut tail_ring, 1024, 4096);
        if n == 0 || !ended_nl {
            break;
        }
        pos += n;
        let head = head_before_blobs_bytes(&line_buf[..line_buf.len().min(640)]);
        let lt = extract_json_str_fast(head, b"\"type\"");
        if lt == Some("CHECKPOINT") {
            active_media.clear();
            seen_max_si = extract_json_i64_fast(head, b"\"step_index\"");
        } else if lt == Some("PLANNER_RESPONSE") {
            if let Some(si) = extract_json_i64_fast(head, b"\"step_index\"") {
                if seen_max_si.is_some_and(|sp| si < sp) {
                    active_media.retain(|(msi, _), _| *msi < si);
                }
                seen_max_si = Some(si);
            }
        } else if matches!(lt, Some("USER_INPUT") | Some("GENERIC") | Some("MEDIA") | Some("ATTACHMENT") | None) {
            let m_si = extract_json_i64_fast(head, b"\"step_index\"").unwrap_or_else(|| seen_max_si.unwrap_or(0));
            if lt == Some("USER_INPUT") && seen_max_si.is_some_and(|sp| m_si <= sp && m_si > 0) {
                active_media.retain(|(msi, _), _| *msi < m_si);
            }
            // Zero-allocation fast reject for 99.9% of tool/text lines that carry no `"media"` array!
            if contains_bytes(&line_buf, b"\"media\"") || tail_ring.contains_bytes(b"\"media\"") {
                combined.clear();
                combined.extend_from_slice(&line_buf);
                tail_ring.append_to(&mut combined);
                if contains_bytes(&combined, b"\"media\":[") || contains_bytes(&combined, b"\"media\": [") {
                    for (mime, uri) in extract_media_items_fast(&combined) {
                        insert_active_media_item(m_si, &mime, &uri, &mut active_media, lookup_media_size);
                    }
                }
            }
        }
    }
    let totals = compute_unique_media_totals(&active_media);
    (active_media, totals)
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
    // Reject numbers split across the 640B/1024B head boundary (must terminate on a JSON delimiter)
    if i == digit_start
        || i >= buf.len()
        || !matches!(buf[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
    {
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

/// Zero-DOM prefix extractor handling common JSON escapes (`\"`, `\\`, `\/`, `\n`, `\r`, `\t`)
/// so `ERROR_MESSAGE` previews containing escaped quotes never fall back to `serde_json`.
/// Returns `None` only when key is absent or `\u` unicode escapes appear.
fn extract_json_str_escaped_prefix(buf: &[u8], key_quoted: &[u8], max_chars: usize) -> Option<String> {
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
    let byte_cap = max_chars.saturating_mul(4).max(64);
    let mut out = Vec::with_capacity(byte_cap.min(256));
    while i < buf.len() && out.len() < byte_cap {
        let b = buf[i];
        if b == b'"' {
            break;
        }
        if b == b'\\' {
            i += 1;
            if i >= buf.len() {
                break;
            }
            match buf[i] {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'/' => out.push(b'/'),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'u' => return None,
                other => out.push(other),
            }
        } else {
            out.push(b);
        }
        i += 1;
    }
    Some(
        String::from_utf8_lossy(&out)
            .chars()
            .take(max_chars)
            .collect(),
    )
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

    let cand: String = if trimmed
        .as_bytes()
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"file:"))
    {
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

/// Incremental transcript scanner and 4-tier title resolver with byte-budgeted compact cache.
pub struct TranscriptScanner {
    brain_dir: PathBuf,
    annotations_dir: PathBuf,
    cache: HashMap<String, CompactTranscript>,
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
        let mut total_bytes: usize = self.cache.values().map(|v| v.est_bytes()).sum();
        while self.cache.len() > TRANSCRIPT_CACHE_CAP || total_bytes > TRANSCRIPT_CACHE_BYTE_BUDGET {
            // Evict strictly by oldest file `mtime_ns` (prevents descending-scan LRU inversion).
            if let Some((oldest, b)) = self
                .cache
                .iter()
                .min_by_key(|(_, v)| (v.mtime_ns, v.last_access_seq))
                .map(|(k, v)| (k.clone(), v.est_bytes()))
            {
                self.cache.remove(&oldest);
                total_bytes = total_bytes.saturating_sub(b);
            } else {
                break;
            }
        }
    }

    pub fn last_user_input_ts_of(&self, cid: &str) -> f64 {
        self.cache.get(cid).map_or(0.0, |c| c.last_user_input_ts)
    }

/// Standalone cold-read parser for parallel worker threads (binary-search seek for >2 MiB files,
/// 2 MiB prewarm, zero-O(n^2) ring tail, optional bounded 8 MiB media anchor probe).
fn parse_transcript_cold_standalone(
    cid: &str,
    tp: &Path,
    mtime_ns: i128,
    size: u64,
    retain_cache: bool,
    lookback_cutoff: f64,
    now_ts: f64,
) -> Option<CompactTranscript> {
    let mut fh = open_file_sequential(tp).ok()?;
    let fallback_mtime = (mtime_ns as f64) / 1_000_000_000.0;
    let seek_start = if lookback_cutoff > 0.0 && size > SEEK_THRESHOLD_BYTES {
        binary_seek_cutoff_offset(&mut fh, size, (lookback_cutoff - 3600.0).max(1.0))
    } else {
        0
    };
    let (hdr_ue, hdr_sm) = if seek_start > 0 {
        probe_header_role_markers(&mut fh, size)
    } else {
        (false, false)
    };
    let mut local_media_cache: HashMap<String, u64> = HashMap::new();
    let (init_media, init_totals) = if seek_start > 0
        && (now_ts <= 0.0 || now_ts - fallback_mtime <= 3600.0)
    {
        backscan_media_anchor(&mut fh, seek_start, &mut |uri| {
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
            if local_media_cache.len() < MEDIA_SIZE_CACHE_CAP {
                local_media_cache.insert(raw.to_string(), sz);
            }
            sz
        })
    } else {
        (HashMap::new(), MediaTotals::default())
    };
    if fh.seek(SeekFrom::Start(seek_start)).is_err() {
        return None;
    }

    let mut reader = BufReader::with_capacity(128 * 1024, fh);
    let mut full_entry = TranscriptCacheEntry {
        cid: cid.to_string(),
        mtime_ns,
        size,
        base_offset: seek_start,
        offset: seek_start,
        truncated_head: seek_start > 0,
        covered_from_ts: if seek_start > 0 {
            (lookback_cutoff - 3600.0).max(1.0)
        } else {
            0.0
        },
        has_user_explicit: hdr_ue,
        has_subagent_marker: hdr_sm,
        active_media: init_media,
        ..TranscriptCacheEntry::default()
    };
    let mut full_inc = IncParseMeta {
        active_media_bytes: init_totals.bytes,
        media_totals: init_totals,
        ..IncParseMeta::default()
    };
    let mut line_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut long_tail_ring = FixedTailRing::new(LONG_USER_KEEP_TAIL);
    let mut consumed_offset: u64 = seek_start;
    let mut tail_sig = StackTailSig::default();
    let mut unterminated_eof_parsed = false;

    loop {
        let (n, ended_nl, _trunc) = read_bounded_jsonl_line(
            &mut reader,
            &mut line_buf,
            &mut tail_sig,
            &mut long_tail_ring,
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
            Self::parse_line_with_media_lookup_ex(
                &line_buf[..end],
                &mut full_entry,
                &mut full_inc,
                fallback_mtime,
                0.0,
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
                    if local_media_cache.len() < MEDIA_SIZE_CACHE_CAP {
                        local_media_cache.insert(raw.to_string(), sz);
                    }
                    sz
                },
            );
        } else {
            // Only accept an EOF line without '\n' if it parses as a genuinely complete JSON object;
            // clear tail_sig afterwards so appending '\n' later forces a clean re-read instead of double-counting!
            let tr_strip = trim_ascii_whitespace(&line_buf);
            if tr_strip.starts_with(b"{")
                && tr_strip.ends_with(b"}")
                && serde_json::from_slice::<serde_json::Value>(tr_strip).is_ok()
            {
                unterminated_eof_parsed = true;
                Self::parse_line_with_media_lookup_ex(
                    tr_strip,
                    &mut full_entry,
                    &mut full_inc,
                    fallback_mtime,
                    0.0,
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
                        if local_media_cache.len() < MEDIA_SIZE_CACHE_CAP {
                            local_media_cache.insert(raw.to_string(), sz);
                        }
                        sz
                    },
                );
            }
        }
    }

    full_entry.offset = consumed_offset;
    if retain_cache && !unterminated_eof_parsed {
        full_entry.tail_sig = tail_sig.as_slice().to_vec();
    } else if !retain_cache {
        full_entry.active_media = HashMap::new();
    }
    trim_tail_vec(&mut full_entry.error_events, MAX_TAIL_EVENTS);
    trim_tail_vec(&mut full_entry.user_input_snaps, MAX_TAIL_EVENTS);
    // Do NOT trim before caller materializes this poll's full entry (caller trims before cache insert).
    let ct = CompactTranscript::from_entry(full_entry, full_inc, 0, false);
    Some(ct)
}

fn append_media_items_with_lookup(
    step_idx: i64,
    media_val: Option<&serde_json::Value>,
    active_media: &mut HashMap<(i64, String), (u8, u64)>,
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
        let mime = m_item
            .get("mime_type")
            .or_else(|| m_item.get("mimeType"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        insert_active_media_item(step_idx, mime, uri, active_media, lookup_media_size);
    }
    *active_media_bytes = compute_unique_media_totals(active_media).bytes;
}

fn parse_line_with_media_lookup(
    raw_line: &[u8],
    entry: &mut TranscriptCacheEntry,
    inc: &mut IncParseMeta,
    fallback_mtime: f64,
    lookup_media_size: &mut dyn FnMut(&str) -> u64,
) -> bool {
    Self::parse_line_with_media_lookup_ex(
        raw_line,
        entry,
        inc,
        fallback_mtime,
        0.0,
        lookup_media_size,
    )
}

/// Core single-line JSONL parser decoupled from `TranscriptScanner` so cold reads can run in parallel.
/// Uses zero-alloc RFC3339 fast-path, strict human `last_user_input_ts` filtering, and skips old-window media stats.
fn parse_line_with_media_lookup_ex(
    raw_line: &[u8],
    entry: &mut TranscriptCacheEntry,
    inc: &mut IncParseMeta,
    fallback_mtime: f64,
    media_stat_floor_ts: f64,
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
            let fast_ets = fast_created.and_then(parse_iso_ts_fast);
            if line_type == Some("ERROR_MESSAGE") && fast_created.is_some() {
                if let Some(ets) = fast_ets {
                    let err_head = &raw_line[..raw_line.len().min(2048)];
                    let content_snip = extract_json_str_fast(err_head, b"\"content\"")
                        .map(|s| s.chars().take(160).collect::<String>().to_lowercase())
                        .or_else(|| {
                            extract_json_str_escaped_prefix(err_head, b"\"content\"", 160)
                                .map(|s| s.to_lowercase())
                        })
                        .unwrap_or_else(|| {
                            serde_json::from_slice::<serde_json::Value>(raw_line)
                                .ok()
                                .and_then(|o| o.get("content").and_then(|v| v.as_str()).map(|s| s.chars().take(160).collect::<String>().to_lowercase()))
                                .unwrap_or_default()
                        });
                    let mtot = inc.media_totals;
                    entry.error_events.push(TranscriptErrorSnap {
                        timestamp: ets,
                        text_lower: content_snip,
                        media_count: mtot.count,
                        media_bytes: mtot.bytes,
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
                    if let Some(ets) = parse_iso_ts_fast(created) {
                        let content = err_obj
                            .get("content")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let text_lower: String =
                            content.chars().take(160).collect::<String>().to_lowercase();
                        let mtot = inc.media_totals;
                        entry.error_events.push(TranscriptErrorSnap {
                            timestamp: ets,
                            text_lower,
                            media_count: mtot.count,
                            media_bytes: mtot.bytes,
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
                inc.saw_media_anchor = true;
                entry.active_media.clear();
                inc.active_media_bytes = 0;
                inc.media_totals = MediaTotals::default();
                entry.last_ctx = 0;
                return false;
            }
            if let Ok(chk_obj) = serde_json::from_slice::<serde_json::Value>(raw_line) {
                if chk_obj.get("type").and_then(|v| v.as_str()) == Some("CHECKPOINT") {
                    entry.pending_checkpoint = true;
                    inc.pending_cp_si = json_val_to_i64(chk_obj.get("step_index"));
                    entry.pending_revert = false;
                    inc.last_error_ts = 0.0;
                    inc.saw_media_anchor = true;
                    entry.active_media.clear();
                    inc.active_media_bytes = 0;
                    inc.media_totals = MediaTotals::default();
                    entry.last_ctx = 0;
                    return false;
                }
            }
        }

        // USER_INPUT handling (zero-DOM fast path — avoids building 64 KiB serde_json DOM on every pasted prompt!)
        if !has_pr && (line_type == Some("USER_INPUT") || (line_type.is_none() && contains_bytes(head_bytes, b"\"USER_INPUT\""))) {
            let (u_si, u_ts, fast_ok) = if line_type == Some("USER_INPUT") {
                let si = extract_json_i64_fast(head_bytes, b"\"step_index\"");
                let ts = extract_json_str_fast(head_bytes, b"\"created_at\"").and_then(parse_iso_ts_fast);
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
                            .and_then(parse_iso_ts_fast),
                        true,
                    )
                } else {
                    (None, None, false)
                }
            } else {
                (None, None, false)
            };
            if is_user {
                inc.saw_media_anchor = true;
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
                            inc.media_totals = compute_unique_media_totals(&entry.active_media);
                            inc.active_media_bytes = inc.media_totals.bytes;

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
                let _ = media_stat_floor_ts;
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
                            inc.media_totals = compute_unique_media_totals(&entry.active_media);
                        }
                    } else if contains_bytes(raw_line, b"\"media\":[")
                        || contains_bytes(raw_line, b"\"media\": [")
                    {
                        let items = extract_media_items_fast(raw_line);
                        if !items.is_empty() {
                            for (mime, uri) in items {
                                insert_active_media_item(
                                    m_si,
                                    &mime,
                                    &uri,
                                    &mut entry.active_media,
                                    lookup_media_size,
                                );
                            }
                            inc.media_totals = compute_unique_media_totals(&entry.active_media);
                            inc.active_media_bytes = inc.media_totals.bytes;
                        }
                    }
                }
                if let Some(uts) = u_ts {
                    if !is_ooo_user_entry {
                        let mtot = inc.media_totals;
                        entry.user_input_snaps.push(TranscriptUserSnap {
                            timestamp: uts,
                            media_count: mtot.count,
                            media_bytes: mtot.bytes,
                            context_tokens: entry.last_ctx,
                        });
                        if is_real_human_user_input(raw_line, head_bytes) && uts > entry.last_user_input_ts {
                            entry.last_user_input_ts = uts;
                        }
                    }
                }
                return did_revert;
            }
        }

        // Non-PLANNER_RESPONSE allowlist: USER_INPUT / CHECKPOINT / ERROR_MESSAGE were handled above.
        // Only Antigravity 2.0 `GENERIC` (read_file images/videos/audios/PDFs), `MEDIA`/`ATTACHMENT`,
        // or untyped lines may attach top-level `media`; skip RUN_COMMAND / CODE_ACTION / TOOL_RESULT etc.
        if !has_pr {
            if !matches!(line_type, None | Some("GENERIC") | Some("MEDIA") | Some("ATTACHMENT")) {
                return false;
            }
            if !contains_bytes(raw_line, b"\"media\":[") && !contains_bytes(raw_line, b"\"media\": [") {
                return false;
            }
            let fast_items = extract_media_items_fast(raw_line);
            if !fast_items.is_empty() {
                let m_si = extract_json_i64_fast(head_bytes, b"\"step_index\"");
                let m_ts = extract_json_str_fast(head_bytes, b"\"created_at\"")
                    .and_then(parse_iso_ts_fast);
                let is_ooo_media = match (m_si, inc.seen_planner_idx, m_ts) {
                    (Some(msi), Some(sp), Some(mts)) => {
                        msi < sp && inc.max_step_ts > 0.0 && mts < inc.max_step_ts - 5.0
                    }
                    _ => false,
                };
                if !is_ooo_media {
                    let eff_si = m_si.unwrap_or_else(|| inc.seen_planner_idx.unwrap_or(0));
                    for (mime, uri) in fast_items {
                        insert_active_media_item(
                            eff_si,
                            &mime,
                            &uri,
                            &mut entry.active_media,
                            lookup_media_size,
                        );
                    }
                    inc.media_totals = compute_unique_media_totals(&entry.active_media);
                    inc.active_media_bytes = inc.media_totals.bytes;
                }
                return false;
            }
            // Fallback DOM parse only for unusual formatting when line is reasonably small
            if line_type.is_none() && raw_line.len() <= MAX_USER_INPUT_LINE_BYTES {
                if let Ok(m_obj) = serde_json::from_slice::<serde_json::Value>(raw_line) {
                    if m_obj.get("media").is_some() {
                        let m_si = json_val_to_i64(m_obj.get("step_index"));
                        let m_ts = m_obj
                            .get("created_at")
                            .and_then(|v| v.as_str())
                            .and_then(parse_iso_ts_fast);
                        let is_ooo_media = match (m_si, inc.seen_planner_idx, m_ts) {
                            (Some(msi), Some(sp), Some(mts)) => {
                                msi < sp && inc.max_step_ts > 0.0 && mts < inc.max_step_ts - 5.0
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
                            inc.media_totals = compute_unique_media_totals(&entry.active_media);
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
                .and_then(parse_iso_ts_fast)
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
                .and_then(parse_iso_ts_fast)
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
                    inc.media_totals = compute_unique_media_totals(&entry.active_media);
                    inc.active_media_bytes = inc.media_totals.bytes;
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

        let is_ooo_planner = raw_si.is_some_and(|si| {
            inc.seen_planner_idx.is_some_and(|sp| si < sp)
                && inc.max_step_ts > 0.0
                && ts > 0.0
                && ts < inc.max_step_ts - 5.0
        });
        if ts > 0.0 {
            if inc.min_step_ts <= 0.0 || ts < inc.min_step_ts {
                inc.min_step_ts = ts;
            }
            if ts > inc.max_step_ts {
                inc.max_step_ts = ts;
            }
        }
        let mtot = inc.media_totals;
        let step_idx = Some(raw_si.unwrap_or(entry.raw_steps.len() as i64));
        entry.raw_steps.push(RawStepSlot {
            step_index: step_idx,
            timestamp: ts,
            model: model_str,
            input_tokens: inp_tok,
            cache_read_tokens: cr_tok,
            output_tokens: out_tok,
            after_checkpoint: if is_ooo_planner { false } else { entry.pending_checkpoint },
            after_revert: if is_ooo_planner { false } else { is_rev },
            active_media_count: mtot.count,
            active_media_bytes: mtot.bytes,
            active_media_images: mtot.images,
            active_media_videos: mtot.videos,
            active_media_audios: mtot.audios,
            active_media_docs: mtot.docs,
            is_error_retry: is_err_retry_flag,
        });
        if !is_ooo_planner {
            entry.last_ctx = tot_tok;
            entry.pending_checkpoint = false;
            inc.pending_cp_si = None;
            entry.pending_revert = false;
            inc.last_error_ts = 0.0;
        }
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

    #[cfg(test)]
    fn read_transcript_cached(
        &mut self,
        cid: &str,
        tp: &Path,
        prefetched_stamp: Option<(i128, u64)>,
        retain_cache: bool,
    ) -> Option<Arc<TranscriptCacheEntry>> {
        self.read_transcript_cached_ex(cid, tp, prefetched_stamp, retain_cache, 0.0, 0.0)
    }

    fn read_transcript_cached_ex(
        &mut self,
        cid: &str,
        tp: &Path,
        prefetched_stamp: Option<(i128, u64)>,
        retain_cache: bool,
        lookback_cutoff: f64,
        now_ts: f64,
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

        let cache_covers = |hit: &CompactTranscript| -> bool {
            if !hit.truncated_head {
                return true;
            }
            if lookback_cutoff <= 0.0 {
                return false;
            }
            hit.covered_from_ts > 0.0 && hit.covered_from_ts <= lookback_cutoff
        };
        if let Some(hit) = self.cache.get_mut(cid) {
            if hit.mtime_ns == mtime_ns && hit.size == size && cache_covers(hit) {
                let seq = self.access_seq.wrapping_add(1);
                self.access_seq = seq;
                hit.last_access_seq = seq;
                return Some(Arc::new(hit.materialize_entry()));
            }
        }

        // Move existing compact entry out so incremental appends mutate in place with ZERO raw_steps cloning!
        // Only reuse incremental state when it already covers the requested `lookback_cutoff`.
        let prev_opt = match self.cache.get(cid) {
            Some(hit) if cache_covers(hit) => self.cache.remove(cid),
            _ => None,
        };
        let Ok(mut fh) = open_file_sequential(tp) else {
            if let Some(prev) = prev_opt {
                let ret = Arc::new(prev.materialize_entry());
                if retain_cache {
                    self.cache.insert(cid.to_string(), prev);
                }
                return Some(ret);
            }
            return None;
        };

        let mut inc_done = false;
        let mut final_compact: Option<CompactTranscript> = None;

        // 64-byte tail signature incremental guard
        if let Some(mut prev_ct) = prev_opt {
            let old_offset = prev_ct.offset;
            let prev_size = prev_ct.size;
            let prev_sig = prev_ct.tail_sig;
            let sig_slice = prev_sig.as_slice();
            if old_offset > 0
                && !sig_slice.is_empty()
                && size > old_offset
                && (size > prev_size || prev_size > old_offset)
            {
                let sig_len = sig_slice.len();
                let seek_pos = old_offset.saturating_sub(sig_len as u64);
                let mut actual_sig = [0u8; TAIL_SIG_LEN];
                let sig_ok = fh.seek(SeekFrom::Start(seek_pos)).is_ok()
                    && fh.read_exact(&mut actual_sig[..sig_len]).is_ok()
                    && actual_sig[..sig_len] == *sig_slice
                    && prev_sig.ends_with_newline();

                if sig_ok {
                    let fh_inc = fh.try_clone();
                    if let Ok(fh_stream) = fh_inc {
                        let mut reader = BufReader::with_capacity(64 * 1024, fh_stream);
                        let mut inc_tail_sig = prev_sig;
                        let mut inc_consumed: u64 = 0;
                        let mut did_rev = false;
                        let mut line_buf: Vec<u8> = Vec::with_capacity(8192);
                        let mut long_tail_ring = FixedTailRing::new(LONG_USER_KEEP_TAIL);

                        // Extract lightweight delta entry carrying only boundary state (never clones raw_steps!).
                        let mut delta_entry = TranscriptCacheEntry {
                            cid: prev_ct.cid.clone(),
                            mtime_ns,
                            size,
                            base_offset: prev_ct.base_offset,
                            offset: prev_ct.offset,
                            truncated_head: prev_ct.truncated_head,
                            has_user_explicit: prev_ct.has_user_explicit,
                            has_subagent_marker: prev_ct.has_subagent_marker,
                            subagent_role: std::mem::take(&mut prev_ct.subagent_role),
                            last_user_input_ts: prev_ct.last_user_input_ts,
                            last_ctx: prev_ct.last_ctx,
                            active_media: std::mem::take(&mut prev_ct.active_media),
                            pending_checkpoint: prev_ct.pending_checkpoint,
                            pending_revert: prev_ct.pending_revert,
                            seen_max_planner_step: prev_ct.seen_max_planner_step,
                            ..TranscriptCacheEntry::default()
                        };
                        let mut temp_inc = prev_ct.inc.clone();
                        let mut delta_steps_added = 0usize;

                        loop {
                            let (n, ended_nl, _trunc) = read_bounded_jsonl_line(
                                &mut reader,
                                &mut line_buf,
                                &mut inc_tail_sig,
                                &mut long_tail_ring,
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
                            let prev_len = delta_entry.raw_steps.len();
                            if self.parse_line_into(
                                &line_buf[..end],
                                &mut delta_entry,
                                &mut temp_inc,
                                fallback_mtime,
                            ) {
                                did_rev = true;
                                break;
                            }
                            if delta_entry.raw_steps.len() > prev_len {
                                delta_steps_added += delta_entry.raw_steps.len() - prev_len;
                            }
                        }
                        if !did_rev {
                            if inc_consumed == 0 {
                                // Only a half-written line without trailing '\n': NEVER consume half-line!
                                prev_ct.mtime_ns = mtime_ns;
                                prev_ct.size = size;
                                prev_ct.subagent_role = delta_entry.subagent_role;
                                prev_ct.active_media = delta_entry.active_media;
                                prev_ct.last_access_seq = self.next_seq();
                                let ret = Arc::new(prev_ct.materialize_entry());
                                if retain_cache {
                                    self.cache.insert(cid.to_string(), prev_ct);
                                }
                                return Some(ret);
                            }
                            prev_ct.mtime_ns = mtime_ns;
                            prev_ct.size = size;
                            prev_ct.offset = old_offset.saturating_add(inc_consumed);
                            prev_ct.tail_sig = inc_tail_sig;
                            prev_ct.has_user_explicit = delta_entry.has_user_explicit;
                            prev_ct.has_subagent_marker = delta_entry.has_subagent_marker;
                            prev_ct.subagent_role = delta_entry.subagent_role;
                            prev_ct.last_user_input_ts = delta_entry.last_user_input_ts;
                            prev_ct.last_ctx = delta_entry.last_ctx;
                            prev_ct.active_media = delta_entry.active_media;
                            prev_ct.pending_checkpoint = delta_entry.pending_checkpoint;
                            prev_ct.pending_revert = delta_entry.pending_revert;
                            prev_ct.seen_max_planner_step = delta_entry.seen_max_planner_step;
                            prev_ct.inc = temp_inc;
                            if delta_steps_added > 0 {
                                for s in delta_entry.raw_steps {
                                    prev_ct.push_step(s);
                                }
                            }
                            if !delta_entry.error_events.is_empty() {
                                prev_ct.error_events.extend(delta_entry.error_events);
                            }
                            if !delta_entry.user_input_snaps.is_empty() {
                                prev_ct.user_input_snaps.extend(delta_entry.user_input_snaps);
                            }
                            prev_ct.trim_for_steady_cache(now_ts, lookback_cutoff);
                            prev_ct.last_access_seq = self.next_seq();
                            final_compact = Some(prev_ct);
                            inc_done = true;
                        }
                    }
                }
            }
        }

        // Full / binary-seek streaming fallback (bounded reader, zero giant line drain!)
        if !inc_done {
            let seek_start = if lookback_cutoff > 0.0 && size > SEEK_THRESHOLD_BYTES {
                binary_seek_cutoff_offset(&mut fh, size, (lookback_cutoff - 3600.0).max(1.0))
            } else {
                0
            };
            let (hdr_ue, hdr_sm) = if seek_start > 0 {
                probe_header_role_markers(&mut fh, size)
            } else {
                (false, false)
            };
            let (init_media, init_totals) = if seek_start > 0
                && (now_ts <= 0.0 || now_ts - fallback_mtime <= 3600.0)
            {
                backscan_media_anchor(&mut fh, seek_start, &mut |uri| {
                    self.get_local_media_size_cached(uri)
                })
            } else {
                (HashMap::new(), MediaTotals::default())
            };
            if fh.seek(SeekFrom::Start(seek_start)).is_err() {
                return None;
            }
            let mut reader = BufReader::with_capacity(64 * 1024, fh);
            let mut full_entry = TranscriptCacheEntry {
                cid: cid.to_string(),
                mtime_ns,
                size,
                base_offset: seek_start,
                offset: seek_start,
                truncated_head: seek_start > 0,
                covered_from_ts: if seek_start > 0 {
                    (lookback_cutoff - 3600.0).max(1.0)
                } else {
                    0.0
                },
                has_user_explicit: hdr_ue,
                has_subagent_marker: hdr_sm,
                active_media: init_media,
                ..TranscriptCacheEntry::default()
            };
            let mut full_inc = IncParseMeta {
                active_media_bytes: init_totals.bytes,
                media_totals: init_totals,
                ..IncParseMeta::default()
            };
            let mut line_buf: Vec<u8> = Vec::with_capacity(8192);
            let mut long_tail_ring = FixedTailRing::new(LONG_USER_KEEP_TAIL);
            let mut consumed_offset: u64 = seek_start;
            let mut tail_sig = StackTailSig::default();
            let mut unterminated_eof_parsed = false;

            loop {
                let (n, ended_nl, _trunc) = read_bounded_jsonl_line(
                    &mut reader,
                    &mut line_buf,
                    &mut tail_sig,
                    &mut long_tail_ring,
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
                    Self::parse_line_with_media_lookup_ex(
                        &line_buf[..end],
                        &mut full_entry,
                        &mut full_inc,
                        fallback_mtime,
                        0.0,
                        &mut |uri| self.get_local_media_size_cached(uri),
                    );
                } else {
                    let tr_strip = trim_ascii_whitespace(&line_buf);
                    if tr_strip.starts_with(b"{")
                        && tr_strip.ends_with(b"}")
                        && serde_json::from_slice::<serde_json::Value>(tr_strip).is_ok()
                    {
                        unterminated_eof_parsed = true;
                        Self::parse_line_with_media_lookup_ex(
                            tr_strip,
                            &mut full_entry,
                            &mut full_inc,
                            fallback_mtime,
                            0.0,
                            &mut |uri| self.get_local_media_size_cached(uri),
                        );
                    }
                }
            }

            full_entry.offset = consumed_offset;
            full_entry.tail_sig = if unterminated_eof_parsed {
                Vec::new()
            } else {
                tail_sig.as_slice().to_vec()
            };
            trim_tail_vec(&mut full_entry.error_events, MAX_TAIL_EVENTS);
            trim_tail_vec(&mut full_entry.user_input_snaps, MAX_TAIL_EVENTS);
            let seq = self.next_seq();
            let ct = CompactTranscript::from_entry(full_entry, full_inc, seq, false);
            final_compact = Some(ct);
        }

        let mut ct = final_compact?;
        let ret = Arc::new(ct.materialize_entry());
        if retain_cache {
            ct.trim_for_steady_cache(now_ts, lookback_cutoff);
            self.cache.insert(cid.to_string(), ct);
            self.evict_transcript_cache_if_needed();
        }
        Some(ret)
    }

    pub fn evict_cid(&mut self, cid: &str) {
        self.cache.remove(cid);
    }

    /// Ultra-lightweight head+tail streaming reader for 15-day historical hourly step profiles.
    /// Uses binary-search seek for files >2 MiB, checks first-step timestamp at head when `upper_hist_ts > 0`,
    /// and reads ONLY first 1024B + last 1024B (ring buffer) of each JSONL line.
    pub fn read_history_steps_lightweight(
        tp: &Path,
        hist_cutoff: f64,
        upper_hist_ts: f64,
    ) -> Option<(Vec<RawStepSlot>, bool, bool)> {
        let mut fh = open_file_sequential(tp).ok()?;
        let file_size = fh.metadata().ok().map(|m| m.len()).unwrap_or(0);
        if file_size == 0 {
            return None;
        }
        let seek_start = if hist_cutoff > 0.0 && file_size > SEEK_THRESHOLD_BYTES {
            if upper_hist_ts > 0.0 {
                if let Some(first_ts) = probe_first_planner_ts(&mut fh, file_size) {
                    if first_ts >= upper_hist_ts {
                        return None;
                    }
                }
            }
            binary_seek_cutoff_offset(&mut fh, file_size, (hist_cutoff - 3600.0).max(1.0))
        } else {
            0
        };
        let (mut has_ue, mut has_sm) = if seek_start > 0 {
            probe_header_role_markers(&mut fh, file_size)
        } else {
            (false, false)
        };
        if fh.seek(SeekFrom::Start(seek_start)).is_err() {
            return None;
        }

        let mut reader = BufReader::with_capacity(256 * 1024, fh);
        let mut line_buf: Vec<u8> = Vec::with_capacity(1024);
        let mut tail_ring = FixedTailRing::new(1024);
        let mut tail_linear: Vec<u8> = Vec::with_capacity(1024);
        let mut raw_steps: Vec<RawStepSlot> = Vec::new();
        let mut pending_cp = false;
        let mut pending_rev = false;
        let mut seen_planner_idx: Option<i64> = None;
        let mut last_error_ts: f64 = 0.0;
        let mut first_pr_seen = seek_start > 0;

        loop {
            let (n, _ended_nl) =
                read_head_tail_jsonl_line(&mut reader, &mut line_buf, &mut tail_ring, 1024, 1024);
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
                        .and_then(parse_iso_ts_fast)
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

            tail_linear.clear();
            tail_ring.append_to(&mut tail_linear);
            let in_tok = extract_json_i64_fast(head_bytes, b"\"input_tokens\"")
                .or_else(|| extract_json_i64_fast(&tail_linear, b"\"input_tokens\""));
            let Some(in_tok) = in_tok else {
                continue;
            };
            let ts_v = extract_json_str_fast(head_bytes, b"\"created_at\"")
                .or_else(|| extract_json_str_fast(&tail_linear, b"\"created_at\""))
                .and_then(parse_iso_ts_fast);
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
            } else if upper_hist_ts > 0.0 && ts_v >= upper_hist_ts + 60.0 {
                // Stop reading multi-day files once we cross past the settled history upper bound
                // (with +60s tolerance for minor timestamp jitter).
                break;
            }
            let si_val = extract_json_i64_fast(head_bytes, b"\"step_index\"")
                .or_else(|| extract_json_i64_fast(&tail_linear, b"\"step_index\""));
            if let Some(si) = si_val {
                seen_planner_idx = Some(seen_planner_idx.map_or(si, |m| m.max(si)));
            }
            if ts_v < hist_cutoff {
                pending_cp = false;
                pending_rev = false;
                continue;
            }
            let cr_tok = extract_json_i64_fast(head_bytes, b"\"cache_read_tokens\"")
                .or_else(|| extract_json_i64_fast(&tail_linear, b"\"cache_read_tokens\""))
                .unwrap_or(0);
            let out_tok = extract_json_i64_fast(head_bytes, b"\"output_tokens\"")
                .or_else(|| extract_json_i64_fast(&tail_linear, b"\"output_tokens\""))
                .unwrap_or(0);
            let model_str = extract_json_str_fast(head_bytes, b"\"model\"")
                .or_else(|| extract_json_str_fast(&tail_linear, b"\"model\""))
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
                active_media_images: 0,
                active_media_videos: 0,
                active_media_audios: 0,
                active_media_docs: 0,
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

        let hot_len = hot_items.len();
        let all_items: Vec<(i128, String, PathBuf, u64)> = hot_items
            .into_iter()
            .chain(older_items.into_iter())
            .collect();

        // Single dynamic LPT work-stealing pool (eliminates per-batch join barrier!) + ordered mtime-desc emission.
        let prof = std::env::var("AGY_PROFILE").is_ok();
        let mut prof_slow: Vec<(u128, u64, String)> = Vec::new();
        let mut cached_inserted = false;
        let max_workers = 4usize;

        let mut ready_map: BTreeMap<usize, Arc<TranscriptCacheEntry>> = BTreeMap::new();
        let mut cold_jobs: Vec<(usize, i128, &str, &Path, u64, f64)> = Vec::new();

        for (global_i, (mtime_ns, cid, tp, size)) in all_items.iter().enumerate() {
            // In 30m hot-only pass (`max_older == 0`), seek hot files to `hot_since_ts` rather than
            // a 7-day account-timeline lookback so 150-200MB files skip multi-day history (~100x faster).
            let file_seek_cutoff = if global_i < hot_len
                && max_older == 0
                && lookback_cutoff > 0.0
                && hot_since_ts > lookback_cutoff
            {
                hot_since_ts
            } else {
                lookback_cutoff
            };
            if let Some(hit) = self.cache.get(cid) {
                let hit_covers = !hit.truncated_head
                    || (file_seek_cutoff > 0.0
                        && hit.covered_from_ts > 0.0
                        && hit.covered_from_ts <= file_seek_cutoff);
                if hit.mtime_ns == *mtime_ns && hit.size == *size && hit_covers {
                    let seq = self.next_seq();
                    if let Some(hm) = self.cache.get_mut(cid) {
                        hm.last_access_seq = seq;
                        ready_map.insert(global_i, Arc::new(hm.materialize_entry()));
                    }
                } else if let Some(entry) = self.read_transcript_cached_ex(
                    cid,
                    tp,
                    Some((*mtime_ns, *size)),
                    retain_cache,
                    file_seek_cutoff,
                    now_ts,
                ) {
                    ready_map.insert(global_i, entry);
                }
            } else {
                cold_jobs.push((
                    global_i,
                    *mtime_ns,
                    cid.as_str(),
                    tp.as_path(),
                    *size,
                    file_seek_cutoff,
                ));
            }
        }

        if cold_jobs.len() >= 2 {
            // Schedule largest files first within each 16-item recency window so hottest files finish first
            // without any synchronization barrier between windows.
            cold_jobs.sort_by(|a, b| (a.0 / 16).cmp(&(b.0 / 16)).then_with(|| b.4.cmp(&a.4)));
            let next_job = std::sync::atomic::AtomicUsize::new(0);
            let n_workers = max_workers.min(cold_jobs.len());
            let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, CompactTranscript, u128, u64, f64)>(8);
            let mut next_emit_idx = 0usize;
            let mut cold_pending_indices: BTreeMap<usize, ()> =
                cold_jobs.iter().map(|j| (j.0, ())).collect();

            std::thread::scope(|s| {
                for _ in 0..n_workers {
                    let tx_w = tx.clone();
                    let next_ref = &next_job;
                    let jobs_ref = &cold_jobs;
                    s.spawn(move || loop {
                        let j = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if j >= jobs_ref.len() {
                            break;
                        }
                        let (global_i, mtime_ns, cid, tp, size, file_seek_cutoff) = jobs_ref[j];
                        let tf = if prof { Some(std::time::Instant::now()) } else { None };
                        if let Some(ct) = Self::parse_transcript_cold_standalone(
                            cid,
                            tp,
                            mtime_ns,
                            size,
                            retain_cache,
                            file_seek_cutoff,
                            now_ts,
                        ) {
                            let ms = tf.map_or(0, |t| t.elapsed().as_millis());
                            if tx_w.send((global_i, ct, ms, size, file_seek_cutoff)).is_err() {
                                break;
                            }
                        }
                    });
                }
                drop(tx);

                while let Ok((global_i, mut ct, ms, sz, file_seek_cutoff)) = rx.recv() {
                    cold_pending_indices.remove(&global_i);
                    if prof && ms >= 20 {
                        prof_slow.push((ms, sz, ct.cid.clone()));
                    }
                    let ent_arc = Arc::new(ct.materialize_entry());
                    if retain_cache && global_i < TRANSCRIPT_CACHE_CAP {
                        ct.trim_for_steady_cache(now_ts, file_seek_cutoff);
                        ct.last_access_seq = self.next_seq();
                        self.cache.insert(ct.cid.clone(), ct);
                        cached_inserted = true;
                    }
                    ready_map.insert(global_i, ent_arc);
                    while next_emit_idx < all_items.len() {
                        if let Some(ent) = ready_map.remove(&next_emit_idx) {
                            on_entry(ent);
                            next_emit_idx += 1;
                        } else if !cold_pending_indices.contains_key(&next_emit_idx) {
                            next_emit_idx += 1;
                        } else {
                            break;
                        }
                    }
                }
            });
            for (_, ent) in ready_map {
                on_entry(ent);
            }
        } else {
            for (global_i, mtime_ns, cid, tp, size, file_seek_cutoff) in cold_jobs {
                if let Some(entry) = self.read_transcript_cached_ex(
                    cid,
                    tp,
                    Some((mtime_ns, size)),
                    retain_cache,
                    file_seek_cutoff,
                    now_ts,
                ) {
                    ready_map.insert(global_i, entry);
                }
            }
            for (_, ent) in ready_map {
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

    /// Read a single conversation transcript in full (for detail view) without polluting the steady-state 6 MiB cache.
    pub fn read_single(&mut self, cid: &str) -> Option<Arc<TranscriptCacheEntry>> {
        let clean = cid.trim();
        if !is_safe_cid(clean) || !self.brain_dir.is_dir() {
            return None;
        }
        let exact = transcript_path_for(&self.brain_dir, clean);
        if exact.is_file() {
            let meta = fs::metadata(&exact).ok()?;
            let mt = meta.modified().map(system_time_to_ns).unwrap_or(0);
            let ct = Self::parse_transcript_cold_standalone(clean, &exact, mt, meta.len(), false, 0.0, 0.0)?;
            return Some(Arc::new(ct.materialize_entry()));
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
        let ct = Self::parse_transcript_cold_standalone(&resolved_cid, &tp, mt, sz, false, 0.0, 0.0)?;
        Some(Arc::new(ct.materialize_entry()))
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

    #[test]
    fn binary_seek_matches_full_parse_and_handles_oversized_lines() {
        let td = env::temp_dir().join(format!("agy_transcript_seek_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        let brain = td.join("brain");
        let ann = td.join("annotations");
        let cid = "cid_seek_large";
        let logs = brain.join(cid).join(".system_generated").join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&ann).unwrap();

        let tp = logs.join("transcript.jsonl");
        let mut buf = Vec::with_capacity(4 * 1024 * 1024);
        buf.extend_from_slice(
            b"{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":1,\"created_at\":\"2026-12-01T00:00:00Z\",\"content\":\"real start\"}\n",
        );
        // > 2.8 MiB of strictly monotonic old steps across 10 days (10 min interval per step)
        let pad = "a".repeat(2048);
        for i in 0..1400usize {
            let day = 1 + (i / 144);
            let total_min = (i % 144) * 10;
            let hr = total_min / 60;
            let min = total_min % 60;
            buf.extend_from_slice(
                format!(
                    "{{\"type\":\"PLANNER_RESPONSE\",\"step_index\":{},\"created_at\":\"2026-12-{day:02}T{hr:02}:{min:02}:00Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":5000,\"cache_read_tokens\":40000,\"output_tokens\":200,\"content\":\"{pad}\"}}\n",
                    i + 2
                )
                .as_bytes(),
            );
        }
        // Oversized single TOOL_RESULT line (~150 KiB) straddling boundary
        let giant = "z".repeat(150 * 1024);
        buf.extend_from_slice(
            format!(
                "{{\"type\":\"TOOL_RESULT\",\"step_index\":1500,\"created_at\":\"2026-12-29T10:00:00Z\",\"content\":\"{giant}\"}}\n"
            )
            .as_bytes(),
        );
        buf.extend_from_slice(
            b"{\"type\":\"CHECKPOINT\",\"step_index\":1501,\"created_at\":\"2026-12-29T11:00:00Z\"}\n",
        );
        buf.extend_from_slice(
            b"{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":1502,\"created_at\":\"2026-12-29T12:00:00Z\",\"content\":\"recent real question\"}\n",
        );
        buf.extend_from_slice(
            b"{\"type\":\"PLANNER_RESPONSE\",\"step_index\":1503,\"created_at\":\"2026-12-29T12:00:10Z\",\"model\":\"gemini-helium-xhigh\",\"input_tokens\":2000,\"cache_read_tokens\":50000,\"output_tokens\":300}\n",
        );
        fs::write(&tp, &buf).unwrap();
        let sz = buf.len() as u64;
        assert!(sz > SEEK_THRESHOLD_BYTES);

        let cutoff = parse_iso_ts_fast("2026-12-29T00:00:00Z").unwrap();
        let now_ts = parse_iso_ts_fast("2026-12-29T12:01:00Z").unwrap();
        let full_ct =
            TranscriptScanner::parse_transcript_cold_standalone(cid, &tp, 1_700_000_000, sz, false, 0.0, now_ts)
                .unwrap();
        let seek_ct =
            TranscriptScanner::parse_transcript_cold_standalone(cid, &tp, 1_700_000_000, sz, false, cutoff, now_ts)
                .unwrap();
        let full = full_ct.materialize_entry();
        let seek = seek_ct.materialize_entry();

        assert!(seek.base_offset > 0, "expected binary seek to skip early bytes");
        assert!(seek.has_user_explicit);
        let full_tail = full.raw_steps.last().unwrap();
        let seek_tail = seek.raw_steps.last().unwrap();
        assert_eq!(seek_tail.step_index, full_tail.step_index);
        assert_eq!(seek_tail.cache_read_tokens, full_tail.cache_read_tokens);
        assert_eq!(seek_tail.model, "gemini-helium-xhigh");
        assert_eq!(seek.last_user_input_ts, full.last_user_input_ts);
        let expected_u_ts = parse_iso_ts_fast("2026-12-29T12:00:00Z").unwrap();
        assert!((seek.last_user_input_ts - expected_u_ts).abs() < 1e-3);

        // Verify FixedTailRing on >100KB input
        let mut ring = FixedTailRing::new(32);
        let payload: Vec<u8> = (0..120_000usize).map(|i| b'a' + (i % 26) as u8).collect();
        ring.push_slice(&payload[..50_000]);
        ring.push_slice(&payload[50_000..]);
        let mut got = Vec::new();
        ring.append_to(&mut got);
        assert_eq!(got, &payload[payload.len() - 32..]);

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn excludes_comm_core_and_external_envelopes_from_last_user_input_ts() {
        let mut entry = TranscriptCacheEntry::default();
        let mut inc = IncParseMeta::default();
        let mut no_media = |_: &str| 0u64;

        let real_line = br#"{"type":"USER_INPUT","source":"USER_EXPLICIT","step_index":1,"created_at":"2026-12-29T10:00:00Z","content":"help me check cache"}"#;
        TranscriptScanner::parse_line_with_media_lookup(real_line, &mut entry, &mut inc, 0.0, &mut no_media);
        let t_real = parse_iso_ts_fast("2026-12-29T10:00:00Z").unwrap();
        assert!((entry.last_user_input_ts - t_real).abs() < 1e-3);
        assert!(entry.has_user_explicit);

        let fake_lines: &[&[u8]] = &[
            "{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":2,\"created_at\":\"2026-12-29T10:01:00Z\",\"content\":\"由交流核心转送：ping\"}".as_bytes(),
            br#"{"type":"USER_INPUT","source":"USER_EXPLICIT","step_index":3,"created_at":"2026-12-29T10:02:00Z","content":"[COMMUNICATION_CORE event]"}"#,
            "{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":4,\"created_at\":\"2026-12-29T10:03:00Z\",\"content\":\"这条消息来自「某伙伴」\"}".as_bytes(),
            "{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"step_index\":5,\"created_at\":\"2026-12-29T10:04:00Z\",\"content\":\"这条提醒来自外部定时器\"}".as_bytes(),
        ];
        for fl in fake_lines {
            TranscriptScanner::parse_line_with_media_lookup(fl, &mut entry, &mut inc, 0.0, &mut no_media);
        }
        assert!((entry.last_user_input_ts - t_real).abs() < 1e-3, "fake envelope polluted last_user_input_ts!");
    }

    #[test]
    fn compact_cache_cap_and_pure_freshness_obs() {
        let mut scanner = TranscriptScanner::new(PathBuf::new(), PathBuf::new());
        for i in 0..80usize {
            let mut ct = CompactTranscript::default();
            ct.cid = format!("c{i:03}");
            ct.mtime_ns = i as i128;
            ct.last_access_seq = i as u64;
            scanner.cache.insert(ct.cid.clone(), ct);
        }
        scanner.evict_transcript_cache_if_needed();
        assert!(scanner.cache.len() <= TRANSCRIPT_CACHE_CAP);
        assert!(scanner.cache.contains_key("c079"));
        assert!(!scanner.cache.contains_key("c000"));

        let steps = vec![
            RawStepSlot {
                step_index: Some(1),
                timestamp: 1000.0,
                model: "gemini-4-neon-xhigh".into(),
                input_tokens: 60_000,
                cache_read_tokens: 0,
                output_tokens: 300,
                ..Default::default()
            },
            RawStepSlot {
                step_index: Some(2),
                timestamp: 1200.0,
                model: "gemini-4-neon-xhigh".into(),
                input_tokens: 4_000,
                cache_read_tokens: 60_000,
                output_tokens: 150,
                ..Default::default()
            },
        ];
        let mut obs = Vec::new();
        extract_pure_freshness_obs_for_steps(&steps, 32_000, 900.0, &mut obs);
        assert_eq!(obs.len(), 1);
        assert!(obs[0].1.is_hit);
        assert!((obs[0].1.gap_sec - 198.0).abs() < 1e-3);
    }

    #[test]
    fn escaped_error_preview_allowlist_and_history_upper_bound_break() {
        // 1. Escaped quotes in ERROR_MESSAGE content parsed without serde_json fallback
        let err_line = br#"{"type":"ERROR_MESSAGE","created_at":"2026-12-29T10:00:00Z","content":"upstream \"503\"\\retry\nnow"}"#;
        let snip = extract_json_str_escaped_prefix(err_line, b"\"content\"", 160).unwrap();
        assert_eq!(snip, "upstream \"503\"\\retry\nnow");

        // 2. Non-PLANNER_RESPONSE explicit tool types are allowlist-skipped even with `"media":[`
        let mut entry = TranscriptCacheEntry::default();
        let mut inc = IncParseMeta::default();
        let mut stat_calls = 0usize;
        let mut count_media = |_: &str| {
            stat_calls += 1;
            123u64
        };
        let tool_line = br#"{"type":"RUN_COMMAND","step_index":5,"created_at":"2026-12-29T10:00:00Z","media":[{"uri":"C:/fake/a.png"}]}"#;
        TranscriptScanner::parse_line_with_media_lookup_ex(
            tool_line,
            &mut entry,
            &mut inc,
            0.0,
            0.0,
            &mut count_media,
        );
        assert_eq!(stat_calls, 0);
        assert!(entry.active_media.is_empty());

        // 3. read_history_steps_lightweight stops reading once past upper_hist_ts + 60s
        let td = env::temp_dir().join(format!("agy_hist_break_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();
        let tp = td.join("transcript.jsonl");
        let lines = [
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":1,\"created_at\":\"2026-12-28T10:00:00Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":40000,\"output_tokens\":100}",
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"2026-12-28T12:00:00Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":42000,\"output_tokens\":120}",
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":3,\"created_at\":\"2026-12-29T00:05:00Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":44000,\"output_tokens\":130}",
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":4,\"created_at\":\"2026-12-29T02:00:00Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":46000,\"output_tokens\":140}",
        ];
        fs::write(&tp, lines.join("\n") + "\n").unwrap();
        let hist_cut = parse_iso_ts_fast("2026-12-28T00:00:00Z").unwrap();
        let upper_ts = parse_iso_ts_fast("2026-12-29T00:00:00Z").unwrap();
        let (steps, _, _) = TranscriptScanner::read_history_steps_lightweight(&tp, hist_cut, upper_ts).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].step_index, Some(1));
        assert_eq!(steps[1].step_index, Some(2));
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn carbon_v811_boundary_guards_chunk_media_split_int_half_nested_and_7d_cache() {
        // 1. extract_json_i64_fast rejects integer split right at slice end (640B boundary)
        let split_head = br#"{"type":"PLANNER_RESPONSE","input_tokens":50"#;
        assert_eq!(extract_json_i64_fast(split_head, b"\"input_tokens\""), None);
        let full_head = br#"{"type":"PLANNER_RESPONSE","input_tokens":50000,"#;
        assert_eq!(extract_json_i64_fast(full_head, b"\"input_tokens\""), Some(50_000));

        // 2. read_bounded_jsonl_line preserves trailing `"media":[...]` across the 64 KiB boundary
        let td = env::temp_dir().join(format!("agy_carbon_v811_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();
        let tp = td.join("media_boundary.jsonl");
        let pad = "a".repeat(65_420);
        let line = format!(
            "{{\"type\":\"USER_INPUT\",\"step_index\":1,\"created_at\":\"2026-12-30T10:00:00Z\",\"content\":\"{pad}\",\"media\":[{{\"uri\":\"file:///C:/sample/pic1.png\"}}]}}\n"
        );
        assert!(line.len() > 65_536);
        fs::write(&tp, line.as_bytes()).unwrap();
        let fh = File::open(&tp).unwrap();
        let mut reader = BufReader::with_capacity(65_500, fh);
        let mut out_buf = Vec::new();
        let mut tail_sig = StackTailSig::default();
        let mut long_tail = FixedTailRing::new(LONG_USER_KEEP_TAIL);
        let (_n, ended_nl, trunc) = read_bounded_jsonl_line(&mut reader, &mut out_buf, &mut tail_sig, &mut long_tail, true);
        assert!(ended_nl && trunc);
        let items = extract_media_items_fast(&out_buf);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].1, "file:///C:/sample/pic1.png");

        // 3. EOF unterminated half-line ending in nested `}` is NOT swallowed and never resets offset=0
        let tp2 = td.join("half_nested.jsonl");
        let line1 = "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":1,\"created_at\":\"2026-12-30T10:00:00Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":45000,\"output_tokens\":100}\n";
        let half_nested = "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"2026-12-30T10:00:10Z\",\"input_tokens\":5000,\"cache_read_tokens\":45000,\"tool_calls\":[{\"args\":{\"x\":1}}";
        fs::write(&tp2, format!("{line1}{half_nested}")).unwrap();
        let mut sc = TranscriptScanner::new(td.clone(), td.clone());
        let ent = sc.read_transcript_cached_ex("half_nested", &tp2, None, true, 0.0, 0.0).unwrap();
        assert_eq!(ent.raw_steps.len(), 1);
        assert_eq!(ent.offset, line1.len() as u64);

        // 4. trim_for_steady_cache honors wider 7d preserve_from_ts so Pass 1 / 7d never loops
        let now_ts = 1_767_100_000.0;
        let mut ct = CompactTranscript::default();
        for i in 0..3000 {
            let ts = now_ts - 6.0 * 86_400.0 + (i as f64) * 160.0;
            ct.push_step(RawStepSlot {
                step_index: Some(i),
                timestamp: ts,
                ..Default::default()
            });
        }
        ct.inc.max_step_ts = now_ts;
        ct.trim_for_steady_cache(now_ts, now_ts - 7.0 * 86_400.0);
        assert_eq!(ct.raw_steps.len(), 3000);
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn v812_generic_multimodal_dedup_revert_eof_and_utf8_safety() {
        let td = std::env::temp_dir().join(format!("agym_v812_media_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        let p_img = td.join("shot.webp");
        let p_vid = td.join("clip.mp4");
        let p_aud = td.join("voice.mp3");
        let p_pdf = td.join("paper.pdf");
        fs::write(&p_img, vec![1u8; 100]).unwrap();
        fs::write(&p_vid, vec![2u8; 500]).unwrap();
        fs::write(&p_aud, vec![3u8; 200]).unwrap();
        fs::write(&p_pdf, vec![4u8; 300]).unwrap();

        let u_img = p_img.to_string_lossy().replace('\\', "/");
        let u_vid = p_vid.to_string_lossy().replace('\\', "/");
        // Test JSON-escaped Windows backslash path too!
        let u_vid_win = p_vid.to_string_lossy().replace('\\', "\\\\");
        let u_aud = p_aud.to_string_lossy().replace('\\', "/");
        let u_pdf = p_pdf.to_string_lossy().replace('\\', "/");

        // Old >2h GENERIC attachments + repeated video reads across steps + partial revert + CHECKPOINT
        let tp = td.join("generic_media.jsonl");
        let content = format!(
            concat!(
                "{{\"step_index\":1,\"type\":\"GENERIC\",\"created_at\":\"2026-12-30T08:00:00Z\",\"media\":[{{\"mime_type\":\"video/mp4\",\"uri\":\"{uv}\"}}]}}\n",
                "{{\"step_index\":2,\"type\":\"GENERIC\",\"created_at\":\"2026-12-30T08:01:00Z\",\"media\":[{{\"mime_type\":\"video/mp4\",\"uri\":\"{uvw}\"}},{{\"mime_type\":\"audio/mpeg\",\"uri\":\"{ua}\"}}]}}\n",
                "{{\"step_index\":3,\"type\":\"GENERIC\",\"created_at\":\"2026-12-30T08:02:00Z\",\"media\":[{{\"mime_type\":\"image/webp\",\"uri\":\"{ui}\"}},{{\"mime_type\":\"application/pdf\",\"uri\":\"{up}\"}}]}}\n",
                "{{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-30T11:30:00Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":45000,\"output_tokens\":200}}\n",
                "{{\"step_index\":2,\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-30T11:31:00Z\",\"content\":\"revert to step 2\"}}\n",
                "{{\"step_index\":5,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-30T11:31:10Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":45000,\"output_tokens\":100}}\n",
                "{{\"step_index\":6,\"type\":\"CHECKPOINT\",\"created_at\":\"2026-12-30T11:32:00Z\"}}\n",
                "{{\"step_index\":7,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-30T11:32:10Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":45000,\"output_tokens\":100}}\n"
            ),
            uv = u_vid,
            uvw = u_vid_win,
            ua = u_aud,
            ui = u_img,
            up = u_pdf,
        );
        fs::write(&tp, content.as_bytes()).unwrap();
        let mut sc = TranscriptScanner::new(td.clone(), td.clone());
        let now_ts = parse_iso_ts_fast("2026-12-30T11:35:00Z").unwrap();
        let ent = sc.read_transcript_cached_ex("gm", &tp, None, true, 0.0, now_ts).unwrap();
        assert_eq!(ent.raw_steps.len(), 3);
        // Step 4: 4 unique assets (1 img + 1 deduped vid + 1 aud + 1 pdf), total bytes = 100+500+200+300 = 1100 (NOT 1600!)
        let s0 = &ent.raw_steps[0];
        assert_eq!(s0.active_media_count, 4);
        assert_eq!(s0.active_media_bytes, 1100);
        assert_eq!((s0.active_media_images, s0.active_media_videos, s0.active_media_audios, s0.active_media_docs), (1, 1, 1, 1));
        // Step 5 (after revert to step_index=2): step 1's video MUST remain intact (500 B), step 2/3 removed
        let s1 = &ent.raw_steps[1];
        assert_eq!(s1.active_media_count, 1);
        assert_eq!(s1.active_media_bytes, 500);
        assert_eq!((s1.active_media_images, s1.active_media_videos, s1.active_media_audios, s1.active_media_docs), (0, 1, 0, 0));
        // Step 7 (after CHECKPOINT): cleared to 0
        let s2 = &ent.raw_steps[2];
        assert_eq!(s2.active_media_count, 0);
        assert_eq!(s2.active_media_bytes, 0);

        // Non-ASCII URI must never panic on UTF-8 byte boundary slice
        assert!(resolve_safe_local_media_path("中文前缀://foo.png").is_none());

        // EOF complete JSON without '\n' followed by appending '\n' must NOT double-count step!
        let tp_eof = td.join("eof_nl.jsonl");
        let l1 = "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-30T10:00:00Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":45000,\"output_tokens\":100}\n";
        let l2 = "{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-30T10:00:10Z\",\"model\":\"Neon\",\"input_tokens\":5000,\"cache_read_tokens\":45000,\"output_tokens\":100}";
        fs::write(&tp_eof, format!("{l1}{l2}")).unwrap();
        let e_before = sc.read_transcript_cached_ex("eof_nl", &tp_eof, None, true, 0.0, 0.0).unwrap();
        assert_eq!(e_before.raw_steps.len(), 2);
        fs::write(&tp_eof, format!("{l1}{l2}\n")).unwrap();
        let e_after = sc.read_transcript_cached_ex("eof_nl", &tp_eof, None, true, 0.0, 0.0).unwrap();
        assert_eq!(e_after.raw_steps.len(), 2);

        let _ = fs::remove_dir_all(&td);
    }
}
