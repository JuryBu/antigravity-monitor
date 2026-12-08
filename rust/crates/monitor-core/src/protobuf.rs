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

pub fn read_varint(buf: &[u8], pos: usize) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    let mut i = pos;
    let n = buf.len();
    while i < n {
        let b = buf[i];
        i += 1;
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
    while i < n {
        let Some((tag, next_i)) = read_varint(buf, i) else {
            break;
        };
        i = next_i;
        let fn_num = (tag >> 3) as u32;
        let wt = (tag & 0x07) as u8;
        if fn_num == 0 {
            break;
        }
        match wt {
            0 => {
                let Some((v, ni)) = read_varint(buf, i) else {
                    break;
                };
                i = ni;
                fields.entry(fn_num).or_default().push(PbValue::Varint(v));
            }
            1 => {
                if i + 8 > n {
                    break;
                }
                let v = u64::from_le_bytes(buf[i..i + 8].try_into().unwrap());
                i += 8;
                fields.entry(fn_num).or_default().push(PbValue::Fixed64(v));
            }
            2 => {
                let Some((len, ni)) = read_varint(buf, i) else {
                    break;
                };
                i = ni;
                let len_usize = len as usize;
                if i.saturating_add(len_usize) > n {
                    break;
                }
                fields
                    .entry(fn_num)
                    .or_default()
                    .push(PbValue::Bytes(&buf[i..i + len_usize]));
                i += len_usize;
            }
            5 => {
                if i + 4 > n {
                    break;
                }
                let v = u32::from_le_bytes(buf[i..i + 4].try_into().unwrap());
                i += 4;
                fields.entry(fn_num).or_default().push(PbValue::Fixed32(v));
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

/// Decode standard Base64 (ignoring whitespace & optional missing padding).
pub fn decode_base64_relaxed(input: &str) -> Option<Vec<u8>> {
    let mut clean = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if !b.is_ascii_whitespace() {
            clean.push(b);
        }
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
    for chunk in clean.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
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
}
