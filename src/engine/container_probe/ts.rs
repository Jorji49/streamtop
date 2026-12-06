//! MPEG-TS packet, PES and PSI parsing: codecs, keyframes and timing.

// 90 kHz PTS/PCR ticks (33 bits) are converted to f64 seconds and milliseconds.
#![allow(clippy::cast_precision_loss)]

#[allow(clippy::wildcard_imports)]
use super::*;

pub(super) fn ts_keyframe_pts_sec(bytes: &[u8], codec: Option<&str>) -> Option<f64> {
    let hevc = codec.is_some_and(|c| c.starts_with("hvc") || c.starts_with("hev"));
    let packets: Vec<&[u8]> = bytes
        .chunks(188)
        .filter(|p| p.len() == 188 && p[0] == 0x47)
        .collect();
    let mut pes_buf = Vec::new();
    let mut current_pts: Option<u64> = None;
    for pkt in packets {
        let Some(payload) = ts_payload(pkt) else {
            continue;
        };
        if payload.len() >= 6
            && payload[0] == 0
            && payload[1] == 0
            && payload[2] == 1
            && (0xE0..=0xEF).contains(&payload[3])
        {
            if let Some(pts) = parse_pes_pts(payload) {
                current_pts = Some(pts);
            }
            pes_buf.clear();
            pes_buf.extend_from_slice(payload);
        } else if !pes_buf.is_empty() {
            pes_buf.extend_from_slice(payload);
        }
        if current_pts.is_some() && ts_payload_has_idr(&pes_buf, hevc) {
            return current_pts.map(|pts| pts as f64 / 90_000.0);
        }
    }
    None
}

pub(super) fn parse_pes_pts(pes: &[u8]) -> Option<u64> {
    if pes.len() < 14 || pes[0] != 0 || pes[1] != 0 || pes[2] != 1 {
        return None;
    }
    if pes[7] & 0x80 == 0 {
        return None;
    }
    let pts = &pes[9..14];
    Some(parse_pts5(pts))
}

pub(super) fn parse_pts5(b: &[u8]) -> u64 {
    if b.len() < 5 {
        return 0;
    }
    ((u64::from(b[0] >> 1) & 0x07) << 30)
        | (u64::from(b[1]) << 22)
        | ((u64::from(b[2] >> 1) & 0x7f) << 15)
        | (u64::from(b[3]) << 7)
        | (u64::from(b[4] >> 1) & 0x7f)
}

pub(super) fn ts_payload_has_idr(pes: &[u8], hevc: bool) -> bool {
    let start = if pes.len() > 9 {
        9 + (pes[8] as usize)
    } else {
        9
    };
    if start >= pes.len() {
        return false;
    }
    let video = &pes[start..];
    for nal in split_annexb(video) {
        if nal.is_empty() {
            continue;
        }
        if hevc {
            if is_h265_idr_nal(nal[0]) {
                return true;
            }
        } else if is_h264_idr_nal(nal[0]) {
            return true;
        }
    }
    false
}

pub(super) fn probe_mpeg_ts(bytes: &[u8]) -> WireProbeInfo {
    let mut info = WireProbeInfo::default();
    let packets: Vec<&[u8]> = bytes
        .chunks(188)
        .filter(|p| p.len() == 188 && p[0] == 0x47)
        .collect();
    if packets.is_empty() {
        return info;
    }

    let mut pmt_pid: Option<u16> = None;
    let mut video_pid: Option<u16> = None;
    let mut audio_pid: Option<u16> = None;
    let mut audio_stream_type: Option<u8> = None;
    let mut video_stream_type: Option<u8> = None;

    for pkt in &packets {
        let pid = packet_pid(pkt);
        if pid == 0 {
            if let Some(pmt) = parse_pat_pmt_pid(pkt) {
                pmt_pid = Some(pmt);
            }
        }
    }

    if let Some(pmt) = pmt_pid {
        for pkt in &packets {
            if packet_pid(pkt) == pmt {
                if let Some((vpid, st, apid, ast)) = parse_pmt(pkt) {
                    video_pid = Some(vpid);
                    video_stream_type = Some(st);
                    audio_pid = apid;
                    audio_stream_type = ast;
                    break;
                }
            }
        }
    }

    let mut video_payload = Vec::new();
    let mut audio_payload = Vec::new();
    for pkt in &packets {
        let pid = packet_pid(pkt);
        if (video_pid == Some(pid)) || (video_pid.is_none() && has_pes_start(pkt)) {
            if let Some(payload) = ts_payload(pkt) {
                if payload
                    .windows(4)
                    .any(|w| w == [0, 0, 1, 0xe0] || w == [0, 0, 0, 1])
                    || video_pid.is_some()
                {
                    video_payload.extend_from_slice(payload);
                }
            }
        }
        if audio_pid == Some(pid) {
            if let Some(payload) = ts_payload(pkt) {
                audio_payload.extend_from_slice(payload);
            }
        }
    }

    if video_payload.is_empty() {
        for pkt in &packets {
            if let Some(payload) = ts_payload(pkt) {
                video_payload.extend_from_slice(payload);
            }
        }
    }

    match video_stream_type {
        Some(0x1b) | None => {
            if info.codec.is_none() {
                info.codec = Some("avc1".into());
            }
            extract_h264_from_annexb(&video_payload, &mut info);
        }
        Some(0x24) => {
            info.codec = Some("hvc1".into());
            extract_h265_from_annexb(&video_payload, &mut info);
        }
        _ => {
            extract_h264_from_annexb(&video_payload, &mut info);
            if info.width.is_none() {
                extract_h265_from_annexb(&video_payload, &mut info);
            }
        }
    }

    if let Some(st) = audio_stream_type {
        if info.audio_codec.is_none() {
            info.audio_codec = ts_audio_codec(st).map(str::to_string);
        }
    }

    if audio_payload.is_empty() {
        parse_adts_header(&video_payload, &mut info);
    } else {
        parse_adts_header(&audio_payload, &mut info);
    }

    let codec_hint = info.codec.clone();
    apply_gop_scan(&video_payload, codec_hint.as_deref(), &mut info);
    info.timing = probe_wire_timing(bytes, ContainerKind::Ts);
    info
}

pub(super) fn packet_pid(pkt: &[u8]) -> u16 {
    if pkt.len() < 3 {
        return 0x1fff;
    }
    ((u16::from(pkt[1]) & 0x1f) << 8) | u16::from(pkt[2])
}

pub(super) fn has_pes_start(pkt: &[u8]) -> bool {
    pkt.get(1).is_some_and(|b| b & 0x40 != 0)
}

pub(super) fn ts_payload(pkt: &[u8]) -> Option<&[u8]> {
    if pkt.len() < 188 || pkt.first() != Some(&0x47) {
        return None;
    }
    let adaptation = (pkt[3] >> 4) & 0x3;
    let off = if adaptation == 2 || adaptation == 3 {
        let afl = usize::from(*pkt.get(4)?);
        5usize.saturating_add(afl)
    } else {
        4
    };
    if adaptation == 0 || off >= 188 {
        return None;
    }
    pkt.get(off..188)
}

pub(super) fn parse_pat_pmt_pid(pkt: &[u8]) -> Option<u16> {
    let payload = ts_payload(pkt)?;
    let pointer = payload.first().copied()? as usize;
    let section = payload.get(1 + pointer..)?;
    if section.len() < 12 || section[0] != 0x00 {
        return None;
    }
    let mut off = 8usize;
    while off + 4 <= section.len() {
        let program = u16::from_be_bytes([section[off], section[off + 1]]);
        let pid = ((u16::from(section[off + 2]) & 0x1f) << 8) | u16::from(section[off + 3]);
        if program != 0 {
            return Some(pid);
        }
        off += 4;
    }
    None
}

pub(super) fn parse_pmt(pkt: &[u8]) -> Option<(u16, u8, Option<u16>, Option<u8>)> {
    let payload = ts_payload(pkt)?;
    let pointer = payload.first().copied()? as usize;
    let section = payload.get(1 + pointer..)?;
    if section.len() < 12 || section[0] != 0x02 {
        return None;
    }
    let section_len = (((section[1] as usize) & 0x0f) << 8) | section[2] as usize;
    let program_info_len = (((section[10] as usize) & 0x0f) << 8) | section[11] as usize;
    let mut off = 12 + program_info_len;
    let end = (3 + section_len).min(section.len()).saturating_sub(4);
    let mut video = None;
    let mut audio = None;
    let mut audio_st = None;
    while off + 5 <= end {
        let stream_type = section[off];
        let es_pid = ((u16::from(section[off + 1]) & 0x1f) << 8) | u16::from(section[off + 2]);
        let es_info_len = (((section[off + 3] as usize) & 0x0f) << 8) | section[off + 4] as usize;
        match stream_type {
            0x1b | 0x24 | 0xea if video.is_none() => {
                video = Some((es_pid, stream_type));
            }
            0x0f | 0x03 | 0x04 | 0x11 | 0x81 | 0x87 if audio.is_none() => {
                audio = Some(es_pid);
                audio_st = Some(stream_type);
            }
            _ => {}
        }
        off += 5 + es_info_len;
    }
    let (vpid, st) = video?;
    Some((vpid, st, audio, audio_st))
}

pub(super) fn parse_adts_header(data: &[u8], info: &mut WireProbeInfo) {
    if data.len() < 7 {
        return;
    }
    for i in 0..=data.len() - 7 {
        if data[i] == 0xff && data[i + 1] & 0xf0 == 0xf0 {
            let profile = (data[i + 2] >> 6) & 0x03;
            if info.audio_codec.is_none() {
                info.audio_codec = Some(match profile {
                    0 => "aac-lc".into(),
                    1 => "aac-main".into(),
                    2 => "aac-ssr".into(),
                    _ => "aac".into(),
                });
            }
            let sr_idx = ((data[i + 2] & 0x3c) >> 2) as usize;
            let rates = [
                96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
                7350,
            ];
            let channels = ((data[i + 2] & 1) << 2) | ((data[i + 3] & 0xc0) >> 6);
            if sr_idx < rates.len() {
                info.audio_sample_rate = Some(rates[sr_idx]);
            }
            if channels > 0 {
                info.audio_channels = Some(channels);
            }
            break;
        }
    }
}

pub(super) const fn ts_audio_codec(stream_type: u8) -> Option<&'static str> {
    match stream_type {
        0x03 => Some("mp3"),
        0x04 | 0x81 => Some("ac-3"),
        0x0f => Some("aac-adts"),
        0x11 | 0x87 => Some("aac-lc"),
        _ => None,
    }
}

pub(super) fn probe_ts_timing(bytes: &[u8]) -> WireTimingInfo {
    let mut timing = WireTimingInfo::default();
    let packets: Vec<&[u8]> = bytes
        .chunks(188)
        .filter(|p| p.len() == 188 && p[0] == 0x47)
        .collect();
    if packets.is_empty() {
        return timing;
    }
    timing.ts_continuity_errors = Some(ts_continuity_errors(&packets));
    if let Some(drift) = ts_pcr_pts_drift_ms(&packets) {
        timing.pcr_pts_drift_ms = Some(drift);
    }
    timing
}

pub(super) fn ts_continuity_errors(packets: &[&[u8]]) -> u32 {
    let mut last_cc: HashMap<u16, u8> = HashMap::new();
    let mut errors = 0u32;
    for pkt in packets {
        let adaptation = (pkt[3] >> 4) & 0x3;
        if adaptation == 0 || adaptation == 2 {
            continue;
        }
        let pid = packet_pid(pkt);
        let cc = pkt[3] & 0x0f;
        if let Some(prev) = last_cc.get(&pid) {
            let expected = (*prev + 1) & 0x0f;
            if cc != *prev && cc != expected {
                errors = errors.saturating_add(1);
            }
        }
        last_cc.insert(pid, cc);
    }
    errors
}

pub(super) fn ts_pcr_pts_drift_ms(packets: &[&[u8]]) -> Option<f64> {
    let mut pcr_ticks: Option<u64> = None;
    let mut pts_ticks: Option<u64> = None;
    for pkt in packets {
        if let Some(pcr) = parse_ts_pcr(pkt) {
            pcr_ticks = Some(pcr);
        }
        if let Some(payload) = ts_payload(pkt) {
            if payload.len() >= 14
                && payload[0] == 0
                && payload[1] == 0
                && payload[2] == 1
                && (0xE0..=0xEF).contains(&payload[3])
            {
                if let Some(pts) = parse_pes_pts(payload) {
                    pts_ticks = Some(pts);
                }
            }
        }
        if pcr_ticks.is_some() && pts_ticks.is_some() {
            break;
        }
    }
    let pcr = pcr_ticks?;
    let pts = pts_ticks?;
    let drift_ticks = pts.abs_diff(pcr);
    Some(drift_ticks as f64 / 90.0)
}

pub(super) fn parse_ts_pcr(pkt: &[u8]) -> Option<u64> {
    if pkt.len() < 188 {
        return None;
    }
    let adaptation = (pkt[3] >> 4) & 0x3;
    if adaptation != 2 && adaptation != 3 {
        return None;
    }
    let afl = *pkt.get(4)? as usize;
    if afl < 7 || pkt.len() < 5 + afl {
        return None;
    }
    let flags = pkt[5];
    if flags & 0x10 == 0 {
        return None;
    }
    let base = u64::from(pkt[6]) << 25
        | u64::from(pkt[7]) << 17
        | u64::from(pkt[8]) << 9
        | u64::from(pkt[9]) << 1
        | u64::from(pkt[10] >> 7);
    Some(base)
}
