//! H.264 / H.265 NAL unit scanning and SPS parsing.

#[allow(clippy::wildcard_imports)]
use super::*;

pub(super) fn extract_h264_from_annexb(data: &[u8], info: &mut WireProbeInfo) {
    for nal in split_annexb(data) {
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1f;
        if nal_type == 7 {
            apply_h264_sps(nal, info);
        }
    }
}

pub(super) fn extract_h265_from_annexb(data: &[u8], info: &mut WireProbeInfo) {
    for nal in split_annexb(data) {
        if nal.is_empty() {
            continue;
        }
        let nal_type = (nal[0] >> 1) & 0x3f;
        if nal_type == 33 {
            apply_h265_sps(nal, info);
        }
    }
}

pub(super) fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0usize;
    while i + 3 < data.len() {
        let start = if data[i..].starts_with(&[0, 0, 0, 1]) {
            i + 4
        } else if data[i..].starts_with(&[0, 0, 1]) {
            i + 3
        } else {
            i += 1;
            continue;
        };
        let mut end = start;
        while end + 3 < data.len() {
            if data[end..].starts_with(&[0, 0, 0, 1]) || data[end..].starts_with(&[0, 0, 1]) {
                break;
            }
            end += 1;
        }
        if end + 3 >= data.len() {
            end = data.len();
        }
        if end > start {
            nals.push(&data[start..end]);
        }
        i = end;
    }
    nals
}

pub(super) fn apply_gop_scan(data: &[u8], codec: Option<&str>, info: &mut WireProbeInfo) {
    let hevc = codec.is_some_and(|c| c.starts_with("hvc") || c.starts_with("hev"));
    let stats = scan_keyframes(data, hevc);
    if stats.count > 0 {
        info.keyframe_count = Some(stats.count);
    }
    if info.sync_sample.is_none() {
        info.sync_sample = stats.first_is_keyframe;
    }
}

pub(super) struct KeyframeStats {
    count: u32,
    first_is_keyframe: Option<bool>,
}

pub(super) fn scan_keyframes(data: &[u8], hevc: bool) -> KeyframeStats {
    let annex_nals: Vec<&[u8]> = split_annexb(data);
    if !annex_nals.is_empty() {
        return scan_nal_list(&annex_nals, hevc);
    }
    let mut nals = Vec::new();
    let mut off = 0usize;
    while off + 4 <= data.len() {
        let len =
            u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        if len == 0 || off + 4 + len > data.len() {
            break;
        }
        nals.push(&data[off + 4..off + 4 + len]);
        off += 4 + len;
    }
    scan_nal_list(&nals, hevc)
}

pub(super) fn scan_nal_list(nals: &[&[u8]], hevc: bool) -> KeyframeStats {
    let mut count = 0u32;
    let mut first_video: Option<bool> = None;
    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        let key = if hevc {
            is_h265_idr_nal(nal[0])
        } else {
            is_h264_idr_nal(nal[0])
        };
        if key {
            count += 1;
            if first_video.is_none() {
                first_video = Some(true);
            }
        } else if is_video_nal(nal[0], hevc) && first_video.is_none() {
            first_video = Some(false);
        }
    }
    KeyframeStats {
        count,
        first_is_keyframe: first_video,
    }
}

pub(super) const fn is_h264_idr_nal(header: u8) -> bool {
    (header & 0x1f) == 5
}

pub(super) const fn is_h265_idr_nal(header: u8) -> bool {
    matches!((header >> 1) & 0x3f, 19 | 20)
}

pub(super) fn is_video_nal(header: u8, hevc: bool) -> bool {
    if hevc {
        let t = (header >> 1) & 0x3f;
        (0..32).contains(&t)
    } else {
        let t = header & 0x1f;
        matches!(t, 1..=5)
    }
}

pub(super) struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        if self.bit / 8 >= self.data.len() {
            return None;
        }
        let b = self.data[self.bit / 8];
        let v = u32::from((b >> (7 - (self.bit % 8))) & 1);
        self.bit += 1;
        Some(v)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let info = self.read_bits(zeros).unwrap_or(0);
        Some(((1u32 << zeros) - 1).saturating_add(info))
    }

    fn read_se(&mut self) -> Option<i32> {
        let v = i64::from(self.read_ue()?);
        i32::try_from(if v & 1 != 0 { (v + 1) / 2 } else { -(v / 2) }).ok()
    }
}

/// Remove emulation prevention bytes (0x000003 → 0x0000).
pub(super) fn rbsp_from_nal(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut i = 0usize;
    while i < nal.len() {
        if i + 2 < nal.len() && nal[i] == 0 && nal[i + 1] == 0 && nal[i + 2] == 3 {
            out.push(0);
            out.push(0);
            i += 3;
        } else {
            out.push(nal[i]);
            i += 1;
        }
    }
    out
}

#[allow(clippy::too_many_lines)] // SPS fields are read in bitstream order
pub(super) fn apply_h264_sps(nal: &[u8], info: &mut WireProbeInfo) {
    let body = if !nal.is_empty() && nal[0] & 0x1f == 7 {
        &nal[1..]
    } else {
        nal
    };
    let rbsp = rbsp_from_nal(body);
    let mut br = BitReader::new(&rbsp);
    let Some(profile_idc) = br.read_bits(8).and_then(|v| u8::try_from(v).ok()) else {
        return;
    };
    let _constraint = br.read_bits(8);
    let Some(level_idc) = br.read_bits(8).and_then(|v| u8::try_from(v).ok()) else {
        return;
    };
    info.profile_level = Some(format!("avc1.{profile_idc:02x}{level_idc:02x}"));
    if info.codec.is_none() {
        info.codec = Some("avc1".into());
    }
    let _sps_id = br.read_ue();
    let mut chroma_format_idc = 1u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134
    ) {
        chroma_format_idc = br.read_ue().unwrap_or(1);
        if chroma_format_idc == 3 {
            let _ = br.read_bit();
        }
        let _ = br.read_ue();
        let _ = br.read_ue();
        let _ = br.read_bit();
        if br.read_bit().unwrap_or(0) == 1 {
            let count = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..count {
                if br.read_bit().unwrap_or(0) == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let mut next = 8i32;
                    for _ in 0..size {
                        let delta = br.read_se().unwrap_or(0);
                        next = (next + delta + 256) % 256;
                    }
                }
            }
        }
    }
    let _log2_max_frame_num = br.read_ue();
    let poc_type = br.read_ue().unwrap_or(0);
    if poc_type == 0 {
        let _ = br.read_ue();
    } else if poc_type == 1 {
        let _ = br.read_bit();
        let _ = br.read_se();
        let _ = br.read_se();
        let n = br.read_ue().unwrap_or(0) as usize;
        for _ in 0..n {
            let _ = br.read_se();
        }
    }
    let _ = br.read_ue();
    let _ = br.read_bit();
    let w_mbs = br.read_ue().unwrap_or(0);
    let h_map = br.read_ue().unwrap_or(0);
    let frame_mbs_only = br.read_bit().unwrap_or(1);
    if frame_mbs_only == 0 {
        let _ = br.read_bit();
    }
    let _ = br.read_bit();
    let (crop_l, crop_r, crop_t, crop_b) = if br.read_bit().unwrap_or(0) == 1 {
        (
            br.read_ue().unwrap_or(0),
            br.read_ue().unwrap_or(0),
            br.read_ue().unwrap_or(0),
            br.read_ue().unwrap_or(0),
        )
    } else {
        (0, 0, 0, 0)
    };
    let width = ((w_mbs + 1) * 16).saturating_sub((crop_l + crop_r) * 2);
    let height = ((2 - frame_mbs_only) * (h_map + 1) * 16).saturating_sub((crop_t + crop_b) * 2);
    if width > 0 && height > 0 {
        info.width = Some(width);
        info.height = Some(height);
    }
    if br.read_bit().unwrap_or(0) == 1 {
        if br.read_bit().unwrap_or(0) == 1 {
            let aspect = br.read_bits(8).unwrap_or(0);
            if aspect == 255 {
                let _ = br.read_bits(16);
                let _ = br.read_bits(16);
            }
        }
        if br.read_bit().unwrap_or(0) == 1 {
            let _ = br.read_bit();
        }
        if br.read_bit().unwrap_or(0) == 1 {
            let _ = br.read_bits(3);
            let _ = br.read_bit();
            if br.read_bit().unwrap_or(0) == 1 {
                let _ = br.read_bits(8);
                let _ = br.read_bits(8);
                let _ = br.read_bits(8);
            }
        }
        if br.read_bit().unwrap_or(0) == 1 {
            let _ = br.read_ue();
            let _ = br.read_ue();
        }
        if br.read_bit().unwrap_or(0) == 1 {
            let num_units = br.read_bits(32).unwrap_or(0);
            let time_scale = br.read_bits(32).unwrap_or(0);
            let fixed = br.read_bit().unwrap_or(0);
            if num_units > 0 && time_scale > 0 {
                let fps = if fixed == 0 {
                    f64::from(time_scale) / f64::from(num_units)
                } else {
                    f64::from(time_scale) / (2.0 * f64::from(num_units))
                };
                if fps > 0.0 && fps < 120.0 {
                    info.frame_rate = Some(fps);
                }
            }
        }
    }
    let _ = chroma_format_idc;
}

pub(super) fn apply_h265_sps(nal: &[u8], info: &mut WireProbeInfo) {
    if nal.len() <= 2 {
        return;
    }
    let body = &nal[2..];
    let rbsp = rbsp_from_nal(body);
    let mut br = BitReader::new(&rbsp);
    let _vps_id = br.read_bits(4);
    let max_sub_layers = br.read_bits(3).unwrap_or(0);
    let _ = br.read_bit();
    let _ = br.read_bits(2);
    let _ = br.read_bit();
    let profile = br.read_bits(5).unwrap_or(0);
    let _ = br.read_bits(32);
    let _ = br.read_bits(48);
    let level = br.read_bits(8).unwrap_or(0);
    info.profile_level = Some(format!("hvc1.{profile}.{level}"));
    if info.codec.is_none() {
        info.codec = Some("hvc1".into());
    }
    for _ in 0..max_sub_layers {
        let _ = br.read_bit();
        let _ = br.read_bit();
    }
    let _sps_id = br.read_ue();
    let chroma = br.read_ue().unwrap_or(1);
    if chroma == 3 {
        let _ = br.read_bit();
    }
    let width = br.read_ue().unwrap_or(0);
    let height = br.read_ue().unwrap_or(0);
    if width > 0 && height > 0 && width < 8192 && height < 8192 {
        info.width = Some(width);
        info.height = Some(height);
    }
}
