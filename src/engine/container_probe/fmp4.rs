//! ISO BMFF (fMP4) box walking: init and fragment boxes, keyframes and timing.

// Decode-time ticks are converted to f64 seconds; they fit the f64 mantissa.
#![allow(clippy::cast_precision_loss)]

#[allow(clippy::wildcard_imports)]
use super::*;

pub(super) const NTP_UNIX_EPOCH_OFFSET: u64 = 2_208_988_800;

// Unix milliseconds are far below i64::MAX; the cast only takes a signed difference.
#[allow(clippy::cast_possible_wrap)]
pub(super) fn apply_prft(payload: &[u8], timing: &mut WireTimingInfo) {
    if payload.len() < 24 {
        return;
    }
    let _ = payload[0];
    let ntp_secs = u64::from_be_bytes([
        payload[8],
        payload[9],
        payload[10],
        payload[11],
        payload[12],
        payload[13],
        payload[14],
        payload[15],
    ]);
    let media_time = u64::from_be_bytes([
        payload[16],
        payload[17],
        payload[18],
        payload[19],
        payload[20],
        payload[21],
        payload[22],
        payload[23],
    ]);
    timing.prft_media_time_ticks = Some(media_time);
    if ntp_secs >= NTP_UNIX_EPOCH_OFFSET {
        let unix_ms = (ntp_secs - NTP_UNIX_EPOCH_OFFSET).saturating_mul(1000);
        timing.prft_ntp_unix_ms = Some(unix_ms);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(unix_ms, crate::engine::num::millis);
        timing.glass_to_glass_ms = Some(now_ms as i64 - unix_ms as i64);
    }
}

pub(super) fn probe_fmp4(bytes: &[u8]) -> WireProbeInfo {
    let mut info = WireProbeInfo::default();
    walk_boxes(bytes, 0, bytes.len(), &mut |name, payload| {
        match name {
            b"avc1" | b"avc3" => {
                if info.codec.is_none() {
                    info.codec = Some("avc1".into());
                }
                if payload.len() >= 24 {
                    let w = u16::from_be_bytes([payload[16], payload[17]]);
                    let h = u16::from_be_bytes([payload[18], payload[19]]);
                    if w > 0 && h > 0 {
                        info.width = Some(u32::from(w));
                        info.height = Some(u32::from(h));
                    }
                }
                if let Some(avcc) = find_child_box(payload, b"avcC") {
                    parse_avcc(avcc, &mut info);
                }
            }
            b"hvc1" | b"hev1" => {
                if info.codec.is_none() {
                    info.codec = Some("hvc1".into());
                }
                if payload.len() >= 24 {
                    let w = u16::from_be_bytes([payload[16], payload[17]]);
                    let h = u16::from_be_bytes([payload[18], payload[19]]);
                    if w > 0 && h > 0 {
                        info.width = Some(u32::from(w));
                        info.height = Some(u32::from(h));
                    }
                }
                if let Some(hvcc) = find_child_box(payload, b"hvcC") {
                    parse_hvcc(hvcc, &mut info);
                }
            }
            b"mp4a" => {
                if info.audio_codec.is_none() {
                    info.audio_codec = Some("aac".into());
                }
                if info.audio_sample_rate.is_none() && payload.len() >= 28 {
                    let sr = u16::from_be_bytes([payload[24], payload[25]]);
                    let ch = payload.get(17).copied().unwrap_or(0);
                    if sr > 0 {
                        info.audio_sample_rate = Some(u32::from(sr));
                    }
                    if ch > 0 {
                        info.audio_channels = Some(ch);
                    }
                }
            }
            b"esds" => parse_esds(payload, &mut info),
            b"avcC" => parse_avcc(payload, &mut info),
            b"hvcC" => parse_hvcc(payload, &mut info),
            b"trun" if info.sync_sample.is_none() => {
                info.sync_sample = trun_first_sample_sync(payload);
            }
            _ => {}
        }
        true
    });
    let codec_hint = info.codec.clone();
    apply_gop_scan(bytes, codec_hint.as_deref(), &mut info);
    info
}

pub(super) fn fmp4_keyframe_pts_sec(bytes: &[u8]) -> Option<f64> {
    let mut base: Option<u64> = None;
    let mut timescale = 90000u32;
    let mut default_duration = 0u32;
    let mut default_flags = 0u32;
    let mut trun: Option<Vec<u8>> = None;
    walk_boxes(bytes, 0, bytes.len(), &mut |name, payload| {
        match name {
            b"tfdt" => base = parse_tfdt(payload),
            b"tfhd" => {
                let (dur, flags) = parse_tfhd(payload);
                if dur > 0 {
                    default_duration = dur;
                }
                default_flags = flags;
            }
            b"mdhd" if payload.len() >= 20 => {
                timescale =
                    u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
            }
            b"trun" if trun.is_none() => trun = Some(payload.to_vec()),
            _ => {}
        }
        true
    });
    let base = base?;
    let trun = trun?;
    let ticks = trun_first_sync_decode_ticks(&trun, base, default_duration, default_flags)?;
    let scale = timescale.max(1);
    Some(ticks as f64 / f64::from(scale))
}

pub(super) fn parse_tfdt(payload: &[u8]) -> Option<u64> {
    if payload.is_empty() {
        return None;
    }
    if payload[0] == 1 {
        if payload.len() < 12 {
            return None;
        }
        Some(u64::from_be_bytes([
            payload[4],
            payload[5],
            payload[6],
            payload[7],
            payload[8],
            payload[9],
            payload[10],
            payload[11],
        ]))
    } else if payload.len() >= 8 {
        Some(u64::from(u32::from_be_bytes([
            payload[4], payload[5], payload[6], payload[7],
        ])))
    } else {
        None
    }
}

pub(super) const fn parse_tfhd(payload: &[u8]) -> (u32, u32) {
    if payload.len() < 8 {
        return (0, 0);
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let mut off = 8usize;
    if flags & 0x0000_0001 != 0 {
        off += 8;
    }
    if flags & 0x0000_0002 != 0 {
        off += 4;
    }
    let mut default_duration = 0u32;
    let mut default_flags = 0u32;
    if flags & 0x0000_0008 != 0 && off + 4 <= payload.len() {
        default_duration = u32::from_be_bytes([
            payload[off],
            payload[off + 1],
            payload[off + 2],
            payload[off + 3],
        ]);
        off += 4;
    } else if flags & 0x0000_0008 != 0 {
        off += 4;
    }
    if flags & 0x0000_0010 != 0 && off + 4 <= payload.len() {
        default_flags = u32::from_be_bytes([
            payload[off],
            payload[off + 1],
            payload[off + 2],
            payload[off + 3],
        ]);
    }
    (default_duration, default_flags)
}

pub(super) fn trun_first_sync_decode_ticks(
    trun: &[u8],
    base: u64,
    default_duration: u32,
    default_flags: u32,
) -> Option<u64> {
    if trun.len() < 8 {
        return None;
    }
    let flags = u32::from_be_bytes([0, trun[1], trun[2], trun[3]]);
    let sample_count = u32::from_be_bytes([trun[4], trun[5], trun[6], trun[7]]) as usize;
    if sample_count == 0 {
        return trun_first_sample_sync(trun).filter(|&s| s).map(|_| base);
    }
    let has_duration = flags & 0x0000_0100 != 0;
    let has_composition = flags & 0x0000_0200 != 0;
    let has_sample_flags = flags & 0x0000_0400 != 0;
    let mut off = 8usize;
    if flags & 0x0000_0001 != 0 {
        off += 4;
    }
    let mut first_flags = default_flags;
    if flags & 0x0000_0004 != 0 {
        if off + 4 > trun.len() {
            return None;
        }
        first_flags = u32::from_be_bytes([trun[off], trun[off + 1], trun[off + 2], trun[off + 3]]);
        off += 4;
    }
    let mut decode = base;
    for i in 0..sample_count {
        let mut duration = default_duration;
        let mut sample_flags = first_flags;
        if has_duration {
            if off + 4 > trun.len() {
                break;
            }
            duration = u32::from_be_bytes([trun[off], trun[off + 1], trun[off + 2], trun[off + 3]]);
            off += 4;
        }
        if has_composition {
            off = off.saturating_add(4);
            if off > trun.len() {
                break;
            }
        }
        if has_sample_flags {
            if off + 4 > trun.len() {
                break;
            }
            sample_flags =
                u32::from_be_bytes([trun[off], trun[off + 1], trun[off + 2], trun[off + 3]]);
            off += 4;
        }
        let non_sync = (sample_flags >> 16) & 1 == 1;
        if !non_sync {
            return Some(decode);
        }
        decode = decode.saturating_add(u64::from(duration));
        let _ = i;
    }
    trun_first_sample_sync(trun).filter(|&s| s).map(|_| base)
}

pub(super) fn walk_boxes(
    data: &[u8],
    start: usize,
    end: usize,
    visit: &mut dyn FnMut(&[u8; 4], &[u8]) -> bool,
) {
    const MAX_BOX_BYTES: usize = 16 * 1024 * 1024;
    let mut off = start;
    while off + 8 <= end && off + 8 <= data.len() {
        let size32 = u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
        let mut name = [0u8; 4];
        name.copy_from_slice(&data[off + 4..off + 8]);
        let (header, box_size) = if size32 == 1 {
            if off + 16 > data.len() {
                break;
            }
            let size64 = u64::from_be_bytes([
                data[off + 8],
                data[off + 9],
                data[off + 10],
                data[off + 11],
                data[off + 12],
                data[off + 13],
                data[off + 14],
                data[off + 15],
            ]);
            (16usize, usize::try_from(size64).unwrap_or(usize::MAX))
        } else if size32 == 0 {
            (8usize, end.saturating_sub(off))
        } else {
            (8usize, size32 as usize)
        };
        if box_size > MAX_BOX_BYTES {
            break;
        }
        if box_size < header || off + box_size > data.len() || off + box_size > end {
            break;
        }
        let payload = &data[off + header..off + box_size];
        let descend = visit(&name, payload);
        if descend
            && matches!(
                &name,
                b"moov"
                    | b"trak"
                    | b"mdia"
                    | b"minf"
                    | b"stbl"
                    | b"stsd"
                    | b"moof"
                    | b"traf"
                    | b"mdat"
                    | b"edts"
                    | b"mvex"
            )
        {
            let nest_off = if &name == b"stsd" && payload.len() >= 8 {
                8
            } else {
                0
            };
            walk_boxes(data, off + header + nest_off, off + box_size, visit);
        } else if descend && matches!(&name, b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"mp4a") {
            let skip = if &name == b"mp4a" {
                28
            } else {
                78.min(payload.len())
            };
            if skip < payload.len() {
                walk_boxes(data, off + header + skip, off + box_size, visit);
            }
        }
        off += box_size;
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)] // ISO BMFF box tag compare
pub(super) fn find_child_box<'a>(payload: &'a [u8], want: &[u8; 4]) -> Option<&'a [u8]> {
    let mut found = None;
    let start = if payload.len() > 86 { 78 } else { 0 };
    let slice = &payload[start.min(payload.len())..];
    let mut off = 0usize;
    while off + 8 <= slice.len() {
        let size = u32::from_be_bytes([slice[off], slice[off + 1], slice[off + 2], slice[off + 3]])
            as usize;
        if size < 8 || off + size > slice.len() {
            break;
        }
        if &slice[off + 4..off + 8] == want {
            found = Some(&slice[off + 8..off + size]);
            break;
        }
        off += size;
    }
    found
}

pub(super) fn parse_avcc(avcc: &[u8], info: &mut WireProbeInfo) {
    if avcc.len() < 7 {
        return;
    }
    let profile = avcc[1];
    let level = avcc[3];
    info.profile_level = Some(format!("avc1.{profile:02x}{level:02x}"));
    if info.codec.is_none() {
        info.codec = Some("avc1".into());
    }
    let num_sps = (avcc[5] & 0x1f) as usize;
    let mut off = 6usize;
    for _ in 0..num_sps {
        if off + 2 > avcc.len() {
            break;
        }
        let len = u16::from_be_bytes([avcc[off], avcc[off + 1]]) as usize;
        off += 2;
        if off + len > avcc.len() {
            break;
        }
        apply_h264_sps(&avcc[off..off + len], info);
        off += len;
    }
}

pub(super) fn parse_hvcc(hvcc: &[u8], info: &mut WireProbeInfo) {
    if hvcc.len() < 23 {
        return;
    }
    let general_profile = hvcc[1];
    let general_level = hvcc[12];
    info.profile_level = Some(format!("hvc1.{general_profile}.{general_level}"));
    if info.codec.is_none() {
        info.codec = Some("hvc1".into());
    }
    let mut off = 22usize;
    if off >= hvcc.len() {
        return;
    }
    let num_arrays = hvcc[off] as usize;
    off += 1;
    for _ in 0..num_arrays {
        if off + 3 > hvcc.len() {
            break;
        }
        let nal_type = hvcc[off] & 0x3f;
        let num_nalus = u16::from_be_bytes([hvcc[off + 1], hvcc[off + 2]]) as usize;
        off += 3;
        for _ in 0..num_nalus {
            if off + 2 > hvcc.len() {
                return;
            }
            let len = u16::from_be_bytes([hvcc[off], hvcc[off + 1]]) as usize;
            off += 2;
            if off + len > hvcc.len() {
                return;
            }
            if nal_type == 33 {
                apply_h265_sps(&hvcc[off..off + len], info);
            }
            off += len;
        }
    }
}

pub(super) const fn trun_first_sample_sync(trun: &[u8]) -> Option<bool> {
    if trun.len() < 8 {
        return None;
    }
    let version = trun[0];
    let flags = u32::from_be_bytes([0, trun[1], trun[2], trun[3]]);
    let mut off = 8usize;
    if flags & 0x0000_0001 != 0 {
        off += 4;
    }
    if flags & 0x0000_0004 != 0 {
        if off + 4 > trun.len() {
            return None;
        }
        let sample_flags =
            u32::from_be_bytes([trun[off], trun[off + 1], trun[off + 2], trun[off + 3]]);
        let non_sync = (sample_flags >> 16) & 1 == 1;
        return Some(!non_sync);
    }
    let _ = version;
    if flags & 0x0000_0400 != 0 {
        let sample_count = u32::from_be_bytes([trun[4], trun[5], trun[6], trun[7]]) as usize;
        if sample_count == 0 {
            return None;
        }
        let mut so = off;
        if flags & 0x0000_0100 != 0 {
            so += 4;
        }
        if flags & 0x0000_0200 != 0 {
            so += 4;
        }
        if flags & 0x0000_0400 != 0 {
            if so + 4 > trun.len() {
                return None;
            }
            let sample_flags =
                u32::from_be_bytes([trun[so], trun[so + 1], trun[so + 2], trun[so + 3]]);
            let non_sync = (sample_flags >> 16) & 1 == 1;
            return Some(!non_sync);
        }
    }
    None
}

pub(super) fn parse_esds(payload: &[u8], info: &mut WireProbeInfo) {
    if payload.len() < 5 {
        return;
    }
    let data = &payload[4..];
    if let Some(oti) = esds_object_type(data) {
        info.audio_codec = Some(audio_object_type_name(oti));
    } else if info.audio_codec.is_none() {
        info.audio_codec = Some("aac".into());
    }
}

pub(super) fn esds_object_type(data: &[u8]) -> Option<u8> {
    let mut off = 0usize;
    while off + 2 <= data.len() {
        let tag = data[off];
        off += 1;
        let (len, advance) = mp4_descriptor_len(data, off)?;
        off += advance;
        let end = off + len;
        if end > data.len() {
            return None;
        }
        if tag == 0x03 && len >= 1 {
            return Some(data[off]);
        }
        off = end;
    }
    None
}

pub(super) fn mp4_descriptor_len(data: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut len = 0usize;
    let mut advance = 0usize;
    for i in 0..4 {
        let idx = start + i;
        if idx >= data.len() {
            return None;
        }
        let b = data[idx];
        len = (len << 7) | usize::from(b & 0x7f);
        advance += 1;
        if b & 0x80 == 0 {
            return Some((len, advance));
        }
    }
    None
}

pub(super) fn audio_object_type_name(oti: u8) -> String {
    match oti {
        0x40 | 0x66 | 0x67 => "aac-lc".into(),
        0x6a..=0x6c => "aac".into(),
        0x69 => "aac-he".into(),
        0x6d | 0x6e => "mp3".into(),
        0xdd => "ac-3".into(),
        other => format!("0x{other:02x}"),
    }
}

pub(super) fn probe_fmp4_timing(bytes: &[u8]) -> WireTimingInfo {
    let mut timing = WireTimingInfo::default();
    let mut moof_timescale = 90000u32;
    let mut default_duration = 0u32;
    let mut default_flags = 0u32;
    walk_boxes(bytes, 0, bytes.len(), &mut |name, payload| {
        match name {
            b"sidx" => apply_sidx(payload, &mut timing),
            b"mdhd" if payload.len() >= 20 => {
                moof_timescale =
                    u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
            }
            b"tfdt" => {
                timing.moof_base_decode_time = parse_tfdt(payload);
                timing.moof_timescale = Some(moof_timescale);
            }
            b"tfhd" => {
                let (dur, flags) = parse_tfhd(payload);
                if dur > 0 {
                    default_duration = dur;
                }
                default_flags = flags;
            }
            b"trun" => {
                let (count, total) = parse_trun_timeline(payload, default_duration, default_flags);
                timing.trun_sample_count = Some(count);
                timing.trun_total_duration_ticks = Some(total);
                if timing.wire_duration_sec.is_none() && moof_timescale > 0 && total > 0 {
                    timing.wire_duration_sec =
                        Some(total as f64 / f64::from(moof_timescale.max(1)));
                }
            }
            b"prft" => apply_prft(payload, &mut timing),
            _ => {}
        }
        true
    });
    if timing.moof_timescale.is_none() && moof_timescale > 0 {
        timing.moof_timescale = Some(moof_timescale);
    }
    timing
}

pub(super) fn apply_sidx(payload: &[u8], timing: &mut WireTimingInfo) {
    if payload.len() < 24 {
        return;
    }
    let version = payload[0];
    timing.sidx_timescale = Some(u32::from_be_bytes([
        payload[8],
        payload[9],
        payload[10],
        payload[11],
    ]));
    let (earliest, ref_count_off) = if version == 1 {
        if payload.len() < 32 {
            return;
        }
        (
            u64::from_be_bytes([
                payload[12],
                payload[13],
                payload[14],
                payload[15],
                payload[16],
                payload[17],
                payload[18],
                payload[19],
            ]),
            30usize,
        )
    } else {
        (
            u64::from(u32::from_be_bytes([
                payload[12],
                payload[13],
                payload[14],
                payload[15],
            ])),
            22usize,
        )
    };
    timing.sidx_earliest_presentation_time = Some(earliest);
    if payload.len() < ref_count_off + 2 {
        return;
    }
    let ref_count = u32::from(u16::from_be_bytes([
        payload[ref_count_off],
        payload[ref_count_off + 1],
    ]));
    timing.sidx_reference_count = Some(ref_count);
    let first_ref = ref_count_off + 2;
    if ref_count > 0 && payload.len() >= first_ref + 12 {
        timing.sidx_first_subsegment_duration_ticks = Some(u32::from_be_bytes([
            payload[first_ref + 8],
            payload[first_ref + 9],
            payload[first_ref + 10],
            payload[first_ref + 11],
        ]));
    }
}

pub(super) fn parse_trun_timeline(
    trun: &[u8],
    default_duration: u32,
    default_flags: u32,
) -> (u32, u64) {
    if trun.len() < 8 {
        return (0, 0);
    }
    let flags = u32::from_be_bytes([0, trun[1], trun[2], trun[3]]);
    let sample_count = u32::from_be_bytes([trun[4], trun[5], trun[6], trun[7]]);
    let has_duration = flags & 0x0000_0100 != 0;
    let has_sample_flags = flags & 0x0000_0400 != 0;
    let mut off = 8usize;
    if flags & 0x0000_0001 != 0 {
        off += 4;
    }
    let mut first_flags = default_flags;
    if flags & 0x0000_0004 != 0 && off + 4 <= trun.len() {
        first_flags = u32::from_be_bytes([trun[off], trun[off + 1], trun[off + 2], trun[off + 3]]);
        off += 4;
    }
    let mut total = 0u64;
    for _ in 0..sample_count {
        let mut duration = default_duration;
        if has_duration {
            if off + 4 > trun.len() {
                break;
            }
            duration = u32::from_be_bytes([trun[off], trun[off + 1], trun[off + 2], trun[off + 3]]);
            off += 4;
        }
        if flags & 0x0000_0200 != 0 {
            off = off.saturating_add(4);
        }
        if has_sample_flags {
            off = off.saturating_add(4);
        }
        total = total.saturating_add(u64::from(duration));
        let _ = first_flags;
    }
    (sample_count, total)
}
