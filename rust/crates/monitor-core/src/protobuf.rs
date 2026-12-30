//! Zero-dependency Protobuf wire decoder (varint, length-delimited, google.protobuf.Duration).

use std::collections::HashMap;

#[derive(Debug, Clone)]
pub enum PbValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed64(u64),
    Fixed32(u32),
}

pub type PbMap<'a> = HashMap<u32, Vec<PbValue<'a>>>;

pub const MAX_PB_FIELDS: usize = 65_536;

pub fn read_varint(buf: &[u8], pos: usize) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    let mut i = pos;
    let n = buf.len();
    while i < n {
        let b = buf[i];
        i += 1;
        if shift == 63 && b > 0x01 {
            return None;
        }
        val |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some((val, i));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

pub fn parse_pb_map<'a>(buf: &'a [u8]) -> PbMap<'a> {
    let mut fields: PbMap<'a> = HashMap::new();
    let mut i = 0usize;
    let n = buf.len();
    let mut total_fields = 0usize;
    while i < n && total_fields < MAX_PB_FIELDS {
        let Some((tag, next_i)) = read_varint(buf, i) else {
            break;
        };
        i = next_i;
        let raw_fn = tag >> 3;
        let Ok(fn_num) = u32::try_from(raw_fn) else {
            break;
        };
        if fn_num == 0 || fn_num > 0x1FFF_FFFF {
            break;
        }
        let wt = (tag & 0x07) as u8;
        match wt {
            0 => {
                let Some((v, ni)) = read_varint(buf, i) else {
                    break;
                };
                i = ni;
                fields.entry(fn_num).or_default().push(PbValue::Varint(v));
                total_fields += 1;
            }
            1 => {
                let Some(end) = i.checked_add(8).filter(|&e| e <= n) else {
                    break;
                };
                let v = u64::from_le_bytes(buf[i..end].try_into().unwrap());
                i = end;
                fields.entry(fn_num).or_default().push(PbValue::Fixed64(v));
                total_fields += 1;
            }
            2 => {
                let Some((len, ni)) = read_varint(buf, i) else {
                    break;
                };
                i = ni;
                let Ok(len_usize) = usize::try_from(len) else {
                    break;
                };
                let Some(end) = i.checked_add(len_usize).filter(|&e| e <= n) else {
                    break;
                };
                fields
                    .entry(fn_num)
                    .or_default()
                    .push(PbValue::Bytes(&buf[i..end]));
                i = end;
                total_fields += 1;
            }
            5 => {
                let Some(end) = i.checked_add(4).filter(|&e| e <= n) else {
                    break;
                };
                let v = u32::from_le_bytes(buf[i..end].try_into().unwrap());
                i = end;
                fields.entry(fn_num).or_default().push(PbValue::Fixed32(v));
                total_fields += 1;
            }
            _ => break,
        }
    }
    fields
}

pub fn pb_first_varint(map: &PbMap<'_>, field: u32) -> Option<u64> {
    map.get(&field)?.iter().find_map(|v| match v {
        PbValue::Varint(n) => Some(*n),
        _ => None,
    })
}

pub fn pb_first_bytes<'a>(map: &PbMap<'a>, field: u32) -> Option<&'a [u8]> {
    map.get(&field)?.iter().find_map(|v| match v {
        PbValue::Bytes(b) => Some(*b),
        _ => None,
    })
}

pub fn pb_all_bytes<'a>(map: &PbMap<'a>, field: u32) -> Vec<&'a [u8]> {
    match map.get(&field) {
        Some(list) => list
            .iter()
            .filter_map(|v| match v {
                PbValue::Bytes(b) => Some(*b),
                _ => None,
            })
            .collect(),
        None => Vec::new(),
    }
}

pub fn pb_first_string(map: &PbMap<'_>, field: u32) -> Option<String> {
    let b = pb_first_bytes(map, field)?;
    let s = String::from_utf8_lossy(b).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Decode `google.protobuf.Duration` (`f1=seconds`, `f2=nanos`) within `[0, 3600]`s.
pub fn parse_pb_duration(raw: &[u8]) -> Option<f64> {
    let m = parse_pb_map(raw);
    let sec = pb_first_varint(&m, 1).unwrap_or(0);
    let nanos = pb_first_varint(&m, 2).unwrap_or(0);
    if sec > 3600 || nanos >= 1_000_000_000 {
        return None;
    }
    let val = (sec as f64) + (nanos as f64) / 1_000_000_000.0;
    if val.is_finite() && val >= 0.0 {
        Some(val)
    } else {
        None
    }
}

/// Decode standard/URL-safe Base64 (ignoring whitespace & optional missing padding; rejects mid-stream `=`).
pub fn decode_base64_relaxed(input: &str) -> Option<Vec<u8>> {
    let mut clean = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if !b.is_ascii_whitespace() {
            clean.push(b);
        }
    }
    if clean.len() % 4 == 1 {
        return None;
    }
    while clean.len() % 4 != 0 {
        clean.push(b'=');
    }
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    };
    let n_chunks = clean.len() / 4;
    for (ci, chunk) in clean.chunks_exact(4).enumerate() {
        let is_last = ci + 1 == n_chunks;
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return None;
            }
        } else {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] == b'=' {
                if !is_last {
                    return None;
                }
            } else {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint(mut v: u64) -> Vec<u8> {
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

    #[test]
    fn duration_and_base64_work() {
        let mut buf = Vec::new();
        buf.extend(encode_varint((1 << 3) | 0));
        buf.extend(encode_varint(12));
        buf.extend(encode_varint((2 << 3) | 0));
        buf.extend(encode_varint(500_000_000));
        let d = parse_pb_duration(&buf).unwrap();
        assert!((d - 12.5).abs() < 1e-6);
        assert_eq!(decode_base64_relaxed("SGVsbG8=").unwrap(), b"Hello");
    }

    #[test]
    fn v812_varint_10th_byte_overflow_and_strict_base64_mid_pad() {
        // 10th byte with bit 1..6 set (0x02) overflows 64-bit unsigned varint and must return None
        let overflow_10 = [0x80u8, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02];
        assert!(read_varint(&overflow_10, 0).is_none());
        // Valid u64::MAX 10-byte varint (10th byte = 0x01) must decode cleanly
        let max_10 = [0xFFu8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01];
        assert_eq!(read_varint(&max_10, 0), Some((u64::MAX, 10)));
        // Base64 mid-stream `=` padding must be rejected
        assert!(decode_base64_relaxed("SGVs=G8=").is_none());
    }
}
