//! Version 0 and 1 `emsg` box payload parsing.

#[allow(clippy::wildcard_imports)]
use super::*;

pub(super) fn parse_emsg_v0(payload: &[u8]) -> Option<InbandEmsgInfo> {
    let mut off = 12usize;
    let (scheme, next) = read_cstr(payload, off)?;
    off = next;
    let (value, next) = read_cstr(payload, off)?;
    off = next;
    if off + 16 > payload.len() {
        return None;
    }
    let timescale = u32::from_be_bytes(payload[off..off + 4].try_into().ok()?);
    off += 4;
    let presentation_time_delta =
        u64::from(u32::from_be_bytes(payload[off..off + 4].try_into().ok()?));
    off += 4;
    let event_duration = u64::from(u32::from_be_bytes(payload[off..off + 4].try_into().ok()?));
    off += 4;
    let id = u32::from_be_bytes(payload[off..off + 4].try_into().ok()?);
    off += 4;
    Some(InbandEmsgInfo {
        version: 0,
        scheme_id_uri: scheme,
        value: if value.is_empty() { None } else { Some(value) },
        timescale,
        presentation_time_delta,
        event_duration,
        id,
        message_data: copy_tail(payload, off),
    })
}

pub(super) fn copy_tail(data: &[u8], off: usize) -> Vec<u8> {
    data.get(off..).unwrap_or(&[]).to_vec()
}

pub(super) fn parse_emsg_v1(payload: &[u8]) -> Option<InbandEmsgInfo> {
    let mut off = 12usize;
    if off + 24 > payload.len() {
        return None;
    }
    let timescale = u32::from_be_bytes(payload[off..off + 4].try_into().ok()?);
    off += 4;
    let presentation_time = u64::from_be_bytes(payload[off..off + 8].try_into().ok()?);
    off += 8;
    let event_duration = u64::from(u32::from_be_bytes(payload[off..off + 4].try_into().ok()?));
    off += 4;
    let id = u32::from_be_bytes(payload[off..off + 4].try_into().ok()?);
    off += 4;
    let (scheme, next) = read_cstr(payload, off)?;
    off = next;
    let (value, next) = read_cstr(payload, off)?;
    off = next;
    Some(InbandEmsgInfo {
        version: 1,
        scheme_id_uri: scheme,
        value: if value.is_empty() { None } else { Some(value) },
        timescale,
        presentation_time_delta: presentation_time,
        event_duration,
        id,
        message_data: copy_tail(payload, off),
    })
}

pub(super) fn read_cstr(data: &[u8], start: usize) -> Option<(String, usize)> {
    if start >= data.len() {
        return None;
    }
    let end = data[start..]
        .iter()
        .position(|&b| b == 0)
        .map_or(data.len(), |i| start + i);
    let s = String::from_utf8_lossy(&data[start..end]).into_owned();
    let next = if end < data.len() { end + 1 } else { end };
    Some((s, next))
}
