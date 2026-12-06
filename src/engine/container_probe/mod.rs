//! Codec / resolution / FPS probe for fMP4 and MPEG-TS.

mod emsg;
mod fmp4;
mod nal;
mod ts;

use std::collections::HashMap;

use crate::models::{ContainerKind, InbandEmsgInfo, WireProbeInfo, WireTimingInfo};

#[allow(clippy::wildcard_imports)]
use self::{emsg::*, fmp4::*, nal::*, ts::*};

/// Probe segment bytes for codec / resolution / FPS.
pub fn deep_wire_probe(bytes: &[u8]) -> WireProbeInfo {
    let kind = classify_container(bytes);
    let mut info = match kind {
        ContainerKind::Fmp4 => probe_fmp4(bytes),
        ContainerKind::Ts => probe_mpeg_ts(bytes),
        ContainerKind::Unknown => WireProbeInfo::default(),
    };
    info.container = kind;
    let codec_hint = info.codec.clone();
    info.keyframe_pts_sec = extract_keyframe_pts_sec(bytes, kind, codec_hint.as_deref());
    info.timing = probe_wire_timing(bytes, kind);
    probe_audio_wire(bytes, kind, &mut info);
    info.pssh = crate::engine::pssh::scan_pssh_boxes(bytes);
    if kind == ContainerKind::Fmp4 {
        info.inband_emsg = scan_inband_emsg(bytes);
    }
    info
}

/// Scan fMP4 probe window for DASH `emsg` inband event boxes (SCTE schemes only).
pub fn scan_inband_emsg(bytes: &[u8]) -> Vec<InbandEmsgInfo> {
    let mut out = Vec::new();
    walk_boxes(bytes, 0, bytes.len(), &mut |name, payload| {
        if name == b"emsg" {
            if let Some(ev) = parse_emsg_box(payload) {
                if ev.is_scte_related() {
                    out.push(ev);
                }
            }
        }
        true
    });
    out
}

/// Parse ISO BMFF `emsg` fullbox payload (v0 or v1).
pub fn parse_emsg_box(payload: &[u8]) -> Option<InbandEmsgInfo> {
    if payload.len() < 12 {
        return None;
    }
    let version = payload[0];
    match version {
        0 => parse_emsg_v0(payload),
        1 => parse_emsg_v1(payload),
        _ => None,
    }
}

fn probe_audio_wire(bytes: &[u8], kind: ContainerKind, info: &mut WireProbeInfo) {
    if kind == ContainerKind::Ts || bytes.windows(2).any(|w| w == [0xff, 0xf0]) {
        info.adts_sync_valid = validate_adts_sync(bytes);
        info.audio_silent_suspect = detect_silent_audio(bytes);
    }
}

fn validate_adts_sync(data: &[u8]) -> bool {
    for i in 0..data.len().saturating_sub(7) {
        if data[i] == 0xff && (data[i + 1] & 0xf6) == 0xf0 {
            return true;
        }
    }
    false
}

fn detect_silent_audio(data: &[u8]) -> bool {
    if data.len() < 64 {
        return false;
    }
    let sample = &data[..data.len().min(4096)];
    #[allow(clippy::naive_bytecount)] // small fixed probe window; clarity over memchr dep
    let zeros = sample.iter().filter(|&&b| b == 0).count();
    zeros * 100 / sample.len().max(1) > 92
}

fn classify_container(bytes: &[u8]) -> ContainerKind {
    if bytes
        .windows(4)
        .any(|w| w == b"ftyp" || w == b"styp" || w == b"moof" || w == b"moov" || w == b"traf")
    {
        return ContainerKind::Fmp4;
    }
    if bytes.first() == Some(&0x47) {
        return ContainerKind::Ts;
    }
    if bytes.len() >= 188 && bytes.iter().step_by(188).take(3).all(|b| *b == 0x47) {
        return ContainerKind::Ts;
    }
    ContainerKind::Unknown
}

/// First keyframe presentation time in seconds, from fMP4 tfdt/trun or MPEG-TS PES PTS.
pub fn extract_keyframe_pts_sec(
    bytes: &[u8],
    container: ContainerKind,
    codec: Option<&str>,
) -> Option<f64> {
    match container {
        ContainerKind::Fmp4 => fmp4_keyframe_pts_sec(bytes),
        ContainerKind::Ts => ts_keyframe_pts_sec(bytes, codec),
        ContainerKind::Unknown => None,
    }
}

/// Compare manifest ABR fields against wire probe; returns human-readable mismatch lines.
pub fn manifest_wire_mismatches(
    manifest_res: Option<&str>,
    manifest_fps: Option<f64>,
    manifest_codecs: Option<&str>,
    wire: &WireProbeInfo,
) -> Vec<String> {
    let mut out = Vec::new();
    if let (Some(mres), Some(w), Some(h)) = (manifest_res, wire.width, wire.height) {
        let wire_res = format!("{w}x{h}");
        let norm = |s: &str| s.to_ascii_lowercase().replace('×', "x");
        if norm(mres) != norm(&wire_res) && (mres.contains('x') || mres.contains('×')) {
            out.push(format!(
                "[MISMATCH] Manifest declares {mres}, wire stream is {wire_res}"
            ));
        }
    }
    if let (Some(mfps), Some(wfps)) = (manifest_fps, wire.frame_rate) {
        if (mfps - wfps).abs() > 0.5 {
            out.push(format!(
                "[MISMATCH] Manifest declares {mfps:.2} FPS, wire stream is {wfps:.2} FPS"
            ));
        }
    }
    if let (Some(mc), Some(wc)) = (manifest_codecs, wire.codec.as_deref()) {
        let m = mc.to_ascii_lowercase();
        if !m.contains(wc) && !wc.contains(m.split('.').next().unwrap_or("")) {
            let m_avc = m.contains("avc") || m.contains("h264");
            let m_hevc = m.contains("hvc") || m.contains("hev") || m.contains("h265");
            let w_avc = wc.contains("avc");
            let w_hevc = wc.contains("hvc") || wc.contains("hev");
            if (m_avc && w_hevc) || (m_hevc && w_avc) {
                out.push(format!(
                    "[MISMATCH] Manifest declares codec {mc}, wire stream is {wc}"
                ));
            }
        }
    }
    out
}

/// Fill missing ABR display fields from wire; returns whether any field was wire-sourced.
pub fn fill_abr_from_wire(
    resolution: &mut Option<String>,
    frame_rate: &mut Option<f64>,
    codecs: &mut Option<String>,
    wire: &WireProbeInfo,
) -> bool {
    let mut filled = false;
    if resolution.is_none() {
        if let (Some(w), Some(h)) = (wire.width, wire.height) {
            *resolution = Some(format!("{w}x{h}"));
            filled = true;
        }
    }
    if frame_rate.is_none() {
        if let Some(fps) = wire.frame_rate {
            *frame_rate = Some(fps);
            filled = true;
        }
    }
    if codecs.is_none() {
        if let Some(c) = wire.profile_level.as_ref().or(wire.codec.as_ref()) {
            *codecs = Some(c.clone());
            filled = true;
        }
    }
    filled
}

/// Extract ISO-BMFF / MPEG-TS timing signals from the probe buffer.
pub fn probe_wire_timing(bytes: &[u8], kind: ContainerKind) -> WireTimingInfo {
    match kind {
        ContainerKind::Fmp4 => probe_fmp4_timing(bytes),
        ContainerKind::Ts => probe_ts_timing(bytes),
        ContainerKind::Unknown => WireTimingInfo::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_emsg_v0_scte_scheme() {
        let mut payload = vec![0u8; 12];
        payload.extend_from_slice(b"urn:scte:scte35:2014:bin\0");
        payload.extend_from_slice(b"1\0");
        payload.extend_from_slice(&90000u32.to_be_bytes());
        payload.extend_from_slice(&100u32.to_be_bytes());
        payload.extend_from_slice(&30000u32.to_be_bytes());
        payload.extend_from_slice(&7u32.to_be_bytes());
        payload.extend_from_slice(&[0xde, 0xad]);
        let ev = parse_emsg_box(&payload).expect("emsg v0");
        assert_eq!(ev.version, 0);
        assert!(ev.scheme_id_uri.contains("scte35"));
        assert_eq!(ev.id, 7);
        assert_eq!(ev.message_data, vec![0xde, 0xad]);
        assert!(ev.is_scte_related());
    }

    #[test]
    fn scan_inband_emsg_finds_box() {
        let mut payload = vec![0u8; 12];
        payload.extend_from_slice(b"urn:scte:scte35:2013:xml\0");
        payload.extend_from_slice(b"\0");
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&1u32.to_be_bytes());
        let box_len = u32::try_from(8 + payload.len()).unwrap();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&box_len.to_be_bytes());
        bytes.extend_from_slice(b"emsg");
        bytes.extend_from_slice(&payload);
        let found = scan_inband_emsg(&bytes);
        assert_eq!(found.len(), 1);
        assert!(found[0].scheme_id_uri.contains("2013:xml"));
    }

    #[test]
    fn classify_ts_sync() {
        let mut buf = vec![0u8; 188];
        buf[0] = 0x47;
        assert_eq!(classify_container(&buf), ContainerKind::Ts);
    }

    #[test]
    fn classify_fmp4_ftyp() {
        let mut buf = vec![0u8; 32];
        buf[4..8].copy_from_slice(b"ftyp");
        assert_eq!(classify_container(&buf), ContainerKind::Fmp4);
    }

    #[test]
    fn mismatch_resolution() {
        let wire = WireProbeInfo {
            width: Some(1280),
            height: Some(720),
            ..Default::default()
        };
        let msgs = manifest_wire_mismatches(Some("1920x1080"), None, None, &wire);
        assert!(msgs[0].contains("MISMATCH"));
        assert!(msgs[0].contains("1280x720"));
    }

    #[test]
    fn fill_missing_fps() {
        let wire = WireProbeInfo {
            frame_rate: Some(25.0),
            width: Some(1920),
            height: Some(1080),
            ..Default::default()
        };
        let mut res = None;
        let mut fps = None;
        let mut codecs = None;
        assert!(fill_abr_from_wire(&mut res, &mut fps, &mut codecs, &wire));
        assert_eq!(res.as_deref(), Some("1920x1080"));
        assert_eq!(fps, Some(25.0));
    }

    #[test]
    fn adts_sample_rate() {
        let hdr = [0xff, 0xf1, 0x4c, 0x80, 0x01, 0xbf, 0xfc];
        let mut info = WireProbeInfo::default();
        parse_adts_header(&hdr, &mut info);
        assert_eq!(info.audio_sample_rate, Some(48000));
        assert_eq!(info.audio_codec.as_deref(), Some("aac-main"));
    }

    #[test]
    fn h264_idr_annexb_detected() {
        let mut data = vec![0, 0, 0, 1, 0x65, 0x88, 0x84];
        data.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a]);
        let mut info = WireProbeInfo::default();
        apply_gop_scan(&data, Some("avc1"), &mut info);
        assert_eq!(info.sync_sample, Some(true));
        assert_eq!(info.keyframe_count, Some(1));
    }

    #[test]
    fn h264_delta_annexb_detected() {
        let data = vec![0, 0, 0, 1, 0x41, 0x9a, 0x24];
        let mut info = WireProbeInfo::default();
        apply_gop_scan(&data, Some("avc1"), &mut info);
        assert_eq!(info.sync_sample, Some(false));
        assert_eq!(info.keyframe_count, None);
    }

    #[test]
    fn cross_segment_gop_interval_from_mock_pts() {
        use crate::engine::gop_tracker::GopCadenceTracker;
        let mut tracker = GopCadenceTracker::default();
        let mut wire = WireProbeInfo::default();
        for pts in [0.0, 2.0, 4.0, 6.0] {
            wire.keyframe_pts_sec = Some(pts);
            tracker.observe_keyframe(wire.keyframe_pts_sec);
            tracker.apply(&mut wire);
        }
        assert_eq!(wire.gop_duration_sec, Some(2.0));
        assert!(wire.is_fixed_cadence);
        assert_eq!(wire.gop_label().as_deref(), Some("2.00s (Fixed)"));
    }

    #[test]
    fn wire_probe_labels() {
        let wire = WireProbeInfo {
            sync_sample: Some(true),
            keyframe_count: Some(2),
            audio_codec: Some("aac-lc".into()),
            audio_sample_rate: Some(48000),
            audio_channels: Some(2),
            ..Default::default()
        };
        assert!(wire.gop_label().unwrap().contains("Keyframe"));
        assert!(wire.audio_label().unwrap().contains("aac-lc"));
        assert_eq!(wire.gop_badge(), Some("IDR"));
        assert!(wire.audio_badge().unwrap().contains("48k"));
    }

    #[test]
    fn prft_sets_glass_to_glass() {
        let ntp_unix = 1_700_000_000u64 + NTP_UNIX_EPOCH_OFFSET;
        let mut prft_payload = vec![0u8; 24];
        prft_payload[0] = 0;
        prft_payload[8..16].copy_from_slice(&ntp_unix.to_be_bytes());
        prft_payload[16..24].copy_from_slice(&90000u64.to_be_bytes());
        let mut buf = vec![0u8; 8 + prft_payload.len()];
        let total = u32::try_from(buf.len()).unwrap();
        buf[0..4].copy_from_slice(&total.to_be_bytes());
        buf[4..8].copy_from_slice(b"prft");
        buf[8..].copy_from_slice(&prft_payload);
        let timing = probe_wire_timing(&buf, ContainerKind::Fmp4);
        assert!(timing.prft_ntp_unix_ms.is_some());
        assert!(timing.glass_to_glass_ms.is_some());
    }

    #[test]
    fn sidx_timing_parsed() {
        let mut payload = vec![0u8; 36];
        payload[0] = 0; // version
        payload[8..12].copy_from_slice(&90000u32.to_be_bytes());
        payload[12..16].copy_from_slice(&1000u32.to_be_bytes());
        payload[22..24].copy_from_slice(&1u16.to_be_bytes());
        payload[24..28].copy_from_slice(&1u32.to_be_bytes());
        payload[28..32].copy_from_slice(&4096u32.to_be_bytes());
        payload[32..36].copy_from_slice(&180_000_u32.to_be_bytes());
        let total_len = 8 + payload.len();
        let mut buf = vec![0u8; total_len];
        buf[0..4].copy_from_slice(&u32::try_from(total_len).unwrap().to_be_bytes());
        buf[4..8].copy_from_slice(b"sidx");
        buf[8..].copy_from_slice(&payload);
        let timing = probe_wire_timing(&buf, ContainerKind::Fmp4);
        assert_eq!(timing.sidx_timescale, Some(90000));
        assert_eq!(timing.sidx_earliest_presentation_time, Some(1000));
        assert_eq!(timing.sidx_reference_count, Some(1));
        assert_eq!(timing.sidx_first_subsegment_duration_ticks, Some(180_000));
    }

    #[test]
    fn trun_total_duration_computed() {
        let mut trun = vec![0u8; 20];
        trun[1] = 0x00;
        trun[2] = 0x01;
        trun[3] = 0x01; // flags 0x000101
        trun[4..8].copy_from_slice(&2u32.to_be_bytes());
        trun[8..12].copy_from_slice(&0u32.to_be_bytes());
        trun[12..16].copy_from_slice(&45000u32.to_be_bytes());
        trun[16..20].copy_from_slice(&45000u32.to_be_bytes());
        let (count, total) = parse_trun_timeline(&trun, 0, 0);
        assert_eq!(count, 2);
        assert_eq!(total, 90000);
    }

    #[test]
    fn ts_continuity_error_detected() {
        let mut p1 = vec![0u8; 188];
        p1[0] = 0x47;
        p1[1] = 0x00;
        p1[2] = 0x10;
        p1[3] = 0x10; // payload only, cc=0
        let mut p2 = p1.clone();
        p2[3] = 0x13; // cc=3, expected 1
        let errors = ts_continuity_errors(&[&p1[..], &p2[..]]);
        assert!(errors >= 1);
    }

    #[test]
    fn short_ts_packets_do_not_panic() {
        let samples: &[&[u8]] = &[
            &[],
            &[0x47],
            &[0x47, 0x40, 0x00],
            &[0x47, 0x40, 0x00, 0x30, 0xff],
        ];
        for sample in samples {
            let _ = probe_mpeg_ts(sample);
            let _ = ts_payload(sample);
            let _ = parse_ts_pcr(sample);
            let _ = packet_pid(sample);
            assert!(!has_pes_start(sample) || sample.len() > 1);
        }
        assert!(ts_payload(&[0x47]).is_none());
        assert_eq!(packet_pid(&[0x47]), 0x1fff);
    }
}
