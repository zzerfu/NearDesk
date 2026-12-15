//! H.264 Annex-B 与 AVCC（ISO/IEC 14496-15）NALU 转换工具。
//!
//! 硬件编码器经由 FLV 封装输出的帧载荷为长度前缀格式（AVCC），
//! 本模块将其解析并规范化为 Annex-B（`00 00 00 01` 起始码），同时保证每个 IDR
//! 关键帧都携带最新的 SPS / PPS 参数集，供主控端 WebCodecs 直接解码。

use anyhow::{bail, Result};

pub const ANNEXB_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

pub const NALU_NON_IDR: u8 = 1;
pub const NALU_IDR: u8 = 5;
pub const NALU_SEI: u8 = 6;
pub const NALU_SPS: u8 = 7;
pub const NALU_PPS: u8 = 8;
pub const NALU_AUD: u8 = 9;

/// SPS VUI 中的色彩描述与量化范围元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsColorVui {
    pub video_full_range_flag: bool,
    pub colour_primaries: Option<u8>,
    pub transfer_characteristics: Option<u8>,
    pub matrix_coefficients: Option<u8>,
}

const TARGET_COLOUR_PRIMARIES_BT709: u8 = 1;
const TARGET_TRANSFER_SRGB: u8 = 13;
const TARGET_MATRIX_BT709: u8 = 1;

fn unescape_rbsp(nalu_body: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(nalu_body.len());
    let mut zeros = 0u8;
    for &b in nalu_body {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1).min(2);
        } else {
            zeros = 0;
        }
    }
    rbsp
}

fn escape_rbsp(rbsp: &[u8]) -> Vec<u8> {
    let mut escaped = Vec::with_capacity(rbsp.len() + 4);
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros == 2 && b <= 0x03 {
            escaped.push(0x03);
            zeros = 0;
        }
        escaped.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1).min(2);
        } else {
            zeros = 0;
        }
    }
    escaped
}

fn find_rbsp_stop_bit(rbsp: &[u8]) -> Option<usize> {
    let last_nz = rbsp.iter().rposition(|&b| b != 0)?;
    let trailing_zeros = rbsp[last_nz].trailing_zeros() as usize;
    Some(last_nz * 8 + (7 - trailing_zeros))
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
    bit_limit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], bit_limit: usize) -> Self {
        Self {
            data,
            bit_pos: 0,
            bit_limit: bit_limit.min(data.len() * 8),
        }
    }

    fn pos(&self) -> usize {
        self.bit_pos
    }

    fn read_bit(&mut self) -> Option<u8> {
        if self.bit_pos >= self.bit_limit {
            return None;
        }
        let byte = self.data[self.bit_pos >> 3];
        let bit = (byte >> (7 - (self.bit_pos & 7))) & 1;
        self.bit_pos += 1;
        Some(bit)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        if n > 32 || self.bit_pos + n > self.bit_limit {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | u32::from(self.read_bit()?);
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Some(((1u32 << leading_zeros) - 1).checked_add(suffix)?)
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        if code == 0 {
            return Some(0);
        }
        let mag = ((code + 1) >> 1) as i32;
        if (code & 1) != 0 {
            Some(mag)
        } else {
            Some(-mag)
        }
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitWriter {
    fn new(capacity_bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity_bytes),
            bit_len: 0,
        }
    }

    fn push_bit(&mut self, bit: u8) {
        let byte_idx = self.bit_len >> 3;
        if byte_idx >= self.bytes.len() {
            self.bytes.push(0);
        }
        if (bit & 1) != 0 {
            self.bytes[byte_idx] |= 1 << (7 - (self.bit_len & 7));
        }
        self.bit_len += 1;
    }

    fn push_bits(&mut self, val: u32, count: usize) {
        for shift in (0..count).rev() {
            self.push_bit(((val >> shift) & 1) as u8);
        }
    }

    fn copy_bits_from(&mut self, src: &[u8], start_bit: usize, end_bit: usize) {
        for pos in start_bit..end_bit {
            let bit = (src[pos >> 3] >> (7 - (pos & 7))) & 1;
            self.push_bit(bit);
        }
    }

    fn push_ue(&mut self, val: u32) {
        let code = u64::from(val) + 1;
        let bits = (64 - code.leading_zeros()) as usize;
        for _ in 0..(bits - 1) {
            self.push_bit(0);
        }
        self.push_bits(code as u32, bits);
    }

    fn finish_rbsp(mut self) -> Vec<u8> {
        self.push_bit(1);
        self.bytes
    }
}

fn skip_scaling_list(reader: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = reader.read_se()?;
            next_scale = (last_scale + delta + 256).rem_euclid(256);
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
}

fn skip_hrd_parameters(r: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt_minus1 = r.read_ue()?;
    if cpb_cnt_minus1 > 31 {
        return None;
    }
    let _bit_rate_scale = r.read_bits(4)?;
    let _cpb_size_scale = r.read_bits(4)?;
    for _ in 0..=cpb_cnt_minus1 {
        let _bit_rate_value_minus1 = r.read_ue()?;
        let _cpb_size_value_minus1 = r.read_ue()?;
        let _cbr_flag = r.read_bit()?;
    }
    let _initial_cpb_removal_delay_length_minus1 = r.read_bits(5)?;
    let _cpb_removal_delay_length_minus1 = r.read_bits(5)?;
    let _dpb_output_delay_length_minus1 = r.read_bits(5)?;
    let _time_offset_length = r.read_bits(5)?;
    Some(())
}

struct ParsedSpsVuiOffsets {
    rbsp: Vec<u8>,
    stop_bit_pos: usize,
    max_num_ref_frames: u32,
    vui_flag_pos: usize,
    vui_present: bool,
    vst_pos: usize,
    after_vst_pos: usize,
    /// `bitstream_restriction_flag` 在 VUI 中的 bit 偏移（若尾部 VUI 字段可完整解析）。
    bitstream_restriction_pos: Option<usize>,
    max_num_reorder_frames: Option<u32>,
    color: Option<SpsColorVui>,
}

fn inspect_sps_rbsp(sps_nalu: &[u8]) -> Option<ParsedSpsVuiOffsets> {
    if sps_nalu.len() < 4 || (sps_nalu[0] & 0x1F) != NALU_SPS {
        return None;
    }
    let rbsp = unescape_rbsp(&sps_nalu[1..]);
    let stop_bit_pos = find_rbsp_stop_bit(&rbsp)?;
    let mut r = BitReader::new(&rbsp, stop_bit_pos);

    let profile_idc = r.read_bits(8)?;
    let _constraint_and_reserved = r.read_bits(8)?;
    let _level_idc = r.read_bits(8)?;
    let _sps_id = r.read_ue()?;

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.read_ue()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane_flag = r.read_bit()?;
        }
        let _bit_depth_luma_minus8 = r.read_ue()?;
        let _bit_depth_chroma_minus8 = r.read_ue()?;
        let _qpprime_y_zero = r.read_bit()?;
        if r.read_bit()? == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.read_bit()? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = r.read_ue()?;
    let pic_order_cnt_type = r.read_ue()?;
    match pic_order_cnt_type {
        0 => {
            let _log2_max_poc_lsb_minus4 = r.read_ue()?;
        }
        1 => {
            let _delta_poc_always_zero = r.read_bit()?;
            let _offset_non_ref = r.read_se()?;
            let _offset_top_to_bottom = r.read_se()?;
            let cycle_len = r.read_ue()?;
            for _ in 0..cycle_len {
                let _offset = r.read_se()?;
            }
        }
        2 => {}
        _ => return None,
    }

    let max_num_ref_frames = r.read_ue()?;
    let _gaps_in_frame_num = r.read_bit()?;
    let _pic_width_in_mbs_minus1 = r.read_ue()?;
    let _pic_height_in_map_units_minus1 = r.read_ue()?;
    let frame_mbs_only_flag = r.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_ff = r.read_bit()?;
    }
    let _direct_8x8 = r.read_bit()?;
    if r.read_bit()? == 1 {
        let _crop_left = r.read_ue()?;
        let _crop_right = r.read_ue()?;
        let _crop_top = r.read_ue()?;
        let _crop_bottom = r.read_ue()?;
    }

    let vui_flag_pos = r.pos();
    let vui_present = r.read_bit()? == 1;
    if !vui_present {
        return Some(ParsedSpsVuiOffsets {
            rbsp,
            stop_bit_pos,
            max_num_ref_frames,
            vui_flag_pos,
            vui_present: false,
            vst_pos: vui_flag_pos,
            after_vst_pos: vui_flag_pos,
            bitstream_restriction_pos: None,
            max_num_reorder_frames: None,
            color: None,
        });
    }

    // Annex E.1.1：aspect_ratio_info + overscan_info
    if r.read_bit()? == 1 {
        let aspect_ratio_idc = r.read_bits(8)?;
        if aspect_ratio_idc == 255 {
            let _sar_width = r.read_bits(16)?;
            let _sar_height = r.read_bits(16)?;
        }
    }
    if r.read_bit()? == 1 {
        let _overscan_appropriate = r.read_bit()?;
    }

    let vst_pos = r.pos();
    let vst_present = r.read_bit()? == 1;
    let color = if vst_present {
        let _video_format = r.read_bits(3)?;
        let video_full_range_flag = r.read_bit()? == 1;
        let colour_desc_present = r.read_bit()? == 1;
        if colour_desc_present {
            let colour_primaries = Some(r.read_bits(8)? as u8);
            let transfer_characteristics = Some(r.read_bits(8)? as u8);
            let matrix_coefficients = Some(r.read_bits(8)? as u8);
            Some(SpsColorVui {
                video_full_range_flag,
                colour_primaries,
                transfer_characteristics,
                matrix_coefficients,
            })
        } else {
            Some(SpsColorVui {
                video_full_range_flag,
                colour_primaries: None,
                transfer_characteristics: None,
                matrix_coefficients: None,
            })
        }
    } else {
        None
    };
    let after_vst_pos = r.pos();

    // 继续解析 VUI 剩余字段至 bitstream_restriction_flag，便于注入 max_num_reorder_frames = 0，
    // 消除 Windows WebView2 (D3D11/MFT) 对 macOS VideoToolbox High Profile 流的 4~16 帧 DPB 重排缓冲延迟。
    let (bitstream_restriction_pos, max_num_reorder_frames) = (|| -> Option<(usize, Option<u32>)> {
        if r.read_bit()? == 1 {
            let _chroma_top = r.read_ue()?;
            let _chroma_bot = r.read_ue()?;
        }
        if r.read_bit()? == 1 {
            let _num_units_in_tick = r.read_bits(32)?;
            let _time_scale = r.read_bits(32)?;
            let _fixed_frame_rate = r.read_bit()?;
        }
        let nal_hrd = r.read_bit()? == 1;
        if nal_hrd {
            skip_hrd_parameters(&mut r)?;
        }
        let vcl_hrd = r.read_bit()? == 1;
        if vcl_hrd {
            skip_hrd_parameters(&mut r)?;
        }
        if nal_hrd || vcl_hrd {
            let _low_delay_hrd = r.read_bit()?;
        }
        let _pic_struct_present = r.read_bit()?;
        let br_pos = r.pos();
        let br_flag = r.read_bit()? == 1;
        let reorder = if br_flag {
            let _mv_over_boundaries = r.read_bit()?;
            let _max_bytes_per_pic_denom = r.read_ue()?;
            let _max_bits_per_mb_denom = r.read_ue()?;
            let _log2_max_mv_h = r.read_ue()?;
            let _log2_max_mv_v = r.read_ue()?;
            let max_reorder = r.read_ue()?;
            let _max_dec_buffering = r.read_ue()?;
            Some(max_reorder)
        } else {
            None
        };
        Some((br_pos, reorder))
    })()
    .map_or((None, None), |(pos, reorder)| (Some(pos), reorder));

    Some(ParsedSpsVuiOffsets {
        rbsp,
        stop_bit_pos,
        max_num_ref_frames,
        vui_flag_pos,
        vui_present: true,
        vst_pos,
        after_vst_pos,
        bitstream_restriction_pos,
        max_num_reorder_frames,
        color,
    })
}

/// 解析 SPS VUI 中的 `max_num_reorder_frames`（`Some(Some(0))` 表示显式声明零重排低延迟）。
pub fn parse_sps_reorder_frames(sps_nalu: &[u8]) -> Option<Option<u32>> {
    inspect_sps_rbsp(sps_nalu).map(|parsed| parsed.max_num_reorder_frames)
}

/// 解析单个 H.264 SPS NALU 中的 VUI 色彩描述。
///
/// - 返回 `None`：不是有效或可完整解析的 SPS NALU（例如短测试片段）；
/// - 返回 `Some(None)`：SPS 有效，但未携带 `video_signal_type`；
/// - 返回 `Some(Some(vui))`：已解析出 `SpsColorVui`。
pub fn parse_sps_vui(sps_nalu: &[u8]) -> Option<Option<SpsColorVui>> {
    inspect_sps_rbsp(sps_nalu).map(|parsed| parsed.color)
}

/// 将 SPS 的 VUI 色彩信息补丁为 `BT.709 primaries (1) + sRGB transfer (13) + BT.709 matrix (1) + Limited range (0)`，
/// 并同步写入 `bitstream_restriction_flag = 1` / `max_num_reorder_frames = 0`，避免 Windows 硬件解码器
/// 对无 B 帧流按规范默认缓存 4~16 帧 DPB 造成数百毫秒至数秒交互延迟。
///
/// 若 `sps_nalu` 不可解析（例如短测试向量）或 VUI 色彩与零重排标志均已满足目标值，则返回 `None`。
pub fn patch_sps_vui_srgb_bt709_limited(sps_nalu: &[u8]) -> Option<Vec<u8>> {
    let parsed = inspect_sps_rbsp(sps_nalu)?;
    let color_ok = matches!(
        parsed.color,
        Some(SpsColorVui {
            video_full_range_flag: false,
            colour_primaries: Some(TARGET_COLOUR_PRIMARIES_BT709),
            transfer_characteristics: Some(TARGET_TRANSFER_SRGB),
            matrix_coefficients: Some(TARGET_MATRIX_BT709),
        })
    );
    let can_patch_reorder = !parsed.vui_present || parsed.bitstream_restriction_pos.is_some();
    let reorder_ok = !can_patch_reorder || parsed.max_num_reorder_frames == Some(0);
    if color_ok && reorder_ok {
        return None;
    }

    let max_dec_buffering = parsed.max_num_ref_frames.clamp(1, 16);
    let mut w = BitWriter::new(parsed.rbsp.len() + 12);
    if !parsed.vui_present {
        w.copy_bits_from(&parsed.rbsp, 0, parsed.vui_flag_pos);
        w.push_bit(1); // vui_parameters_present_flag
        w.push_bit(0); // aspect_ratio_info_present_flag
        w.push_bit(0); // overscan_info_present_flag
        write_target_video_signal_type(&mut w);
        w.push_bit(0); // chroma_loc_info_present_flag
        w.push_bit(0); // timing_info_present_flag
        w.push_bit(0); // nal_hrd_parameters_present_flag
        w.push_bit(0); // vcl_hrd_parameters_present_flag
        w.push_bit(0); // pic_struct_present_flag
        write_zero_reorder_bitstream_restriction(&mut w, max_dec_buffering);
    } else if let Some(br_pos) = parsed.bitstream_restriction_pos {
        w.copy_bits_from(&parsed.rbsp, 0, parsed.vst_pos);
        write_target_video_signal_type(&mut w);
        w.copy_bits_from(&parsed.rbsp, parsed.after_vst_pos, br_pos);
        write_zero_reorder_bitstream_restriction(&mut w, max_dec_buffering);
    } else {
        w.copy_bits_from(&parsed.rbsp, 0, parsed.vst_pos);
        write_target_video_signal_type(&mut w);
        w.copy_bits_from(&parsed.rbsp, parsed.after_vst_pos, parsed.stop_bit_pos);
    }

    let patched_rbsp = w.finish_rbsp();
    let escaped = escape_rbsp(&patched_rbsp);
    let mut out = Vec::with_capacity(1 + escaped.len());
    out.push(sps_nalu[0]);
    out.extend_from_slice(&escaped);
    Some(out)
}

fn write_zero_reorder_bitstream_restriction(w: &mut BitWriter, max_dec_frame_buffering: u32) {
    w.push_bit(1); // bitstream_restriction_flag
    w.push_bit(1); // motion_vectors_over_pic_boundaries_flag
    w.push_ue(0); // max_bytes_per_pic_denom
    w.push_ue(0); // max_bits_per_mb_denom
    w.push_ue(16); // log2_max_mv_length_horizontal
    w.push_ue(16); // log2_max_mv_length_vertical
    w.push_ue(0); // max_num_reorder_frames = 0（零 B 帧重排延迟）
    w.push_ue(max_dec_frame_buffering); // max_dec_frame_buffering
}

fn write_target_video_signal_type(w: &mut BitWriter) {
    w.push_bit(1); // video_signal_type_present_flag
    w.push_bits(5, 3); // video_format = 5 (Unspecified)
    w.push_bit(0); // video_full_range_flag = 0 (Limited 16..235)
    w.push_bit(1); // colour_description_present_flag
    w.push_bits(u32::from(TARGET_COLOUR_PRIMARIES_BT709), 8);
    w.push_bits(u32::from(TARGET_TRANSFER_SRGB), 8);
    w.push_bits(u32::from(TARGET_MATRIX_BT709), 8);
}

/// 返回规范化后的 SPS NALU（若需要补丁则返回补丁副本，否则原样拷贝）。
pub fn normalize_sps_color_vui(sps_nalu: &[u8]) -> Vec<u8> {
    patch_sps_vui_srgb_bt709_limited(sps_nalu).unwrap_or_else(|| sps_nalu.to_vec())
}

/// 从 FLV `AVCPacketType = 0` 中提取的 `AVCDecoderConfigurationRecord` 参数集。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvccParameterSets {
    pub nalu_length_size: usize,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub codec_string: String,
}

/// 解析 ISO/IEC 14496-15 `AVCDecoderConfigurationRecord`（avcC）。
pub fn parse_avcc_record(record: &[u8]) -> Result<AvccParameterSets> {
    if record.len() < 7 {
        bail!("avcC 记录长度不足：{} 字节", record.len());
    }
    if record[0] != 1 {
        bail!("不支持的 avcC 版本：{}", record[0]);
    }

    let profile = record[1];
    let compat = record[2];
    let level = record[3];
    let codec_string = format!("avc1.{profile:02X}{compat:02X}{level:02X}");
    let nalu_length_size = usize::from((record[4] & 0x03) + 1);
    let num_sps = usize::from(record[5] & 0x1F);

    let mut pos = 6usize;
    let mut sps = Vec::with_capacity(num_sps);
    for _ in 0..num_sps {
        if pos + 2 > record.len() {
            bail!("avcC SPS 长度字段截断");
        }
        let len = usize::from(u16::from_be_bytes([record[pos], record[pos + 1]]));
        pos += 2;
        if pos + len > record.len() {
            bail!("avcC SPS 数据截断");
        }
        sps.push(normalize_sps_color_vui(&record[pos..pos + len]));
        pos += len;
    }

    if pos >= record.len() {
        bail!("avcC 缺少 PPS 计数");
    }
    let num_pps = usize::from(record[pos]);
    pos += 1;

    let mut pps = Vec::with_capacity(num_pps);
    for _ in 0..num_pps {
        if pos + 2 > record.len() {
            bail!("avcC PPS 长度字段截断");
        }
        let len = usize::from(u16::from_be_bytes([record[pos], record[pos + 1]]));
        pos += 2;
        if pos + len > record.len() {
            bail!("avcC PPS 数据截断");
        }
        pps.push(record[pos..pos + len].to_vec());
        pos += len;
    }

    Ok(AvccParameterSets {
        nalu_length_size,
        sps,
        pps,
        codec_string,
    })
}

/// 将 AVCC 长度前缀格式的一帧（Access Unit）转为标准 Annex-B 字节流。
///
/// 返回 `(annexb_bytes, is_idr)`：若本帧为 IDR 关键帧且自身未包含 SPS/PPS，
/// 则自动在最前面补全缓存的 SPS 与 PPS，确保解码器可随时从该关键帧恢复。
pub fn avcc_to_annexb(
    payload: &[u8],
    nalu_length_size: usize,
    params: Option<&mut AvccParameterSets>,
    keyframe_hint: bool,
) -> Result<(Vec<u8>, bool)> {
    if !(1..=4).contains(&nalu_length_size) {
        bail!("非法 NALU 长度字节数：{nalu_length_size}");
    }

    let mut nalus: Vec<&[u8]> = Vec::new();
    let mut pos = 0usize;
    let mut has_idr = false;
    let mut has_sps = false;
    let mut has_pps = false;

    while pos + nalu_length_size <= payload.len() {
        let mut len = 0usize;
        for &b in &payload[pos..pos + nalu_length_size] {
            len = (len << 8) | usize::from(b);
        }
        pos += nalu_length_size;
        if len == 0 {
            continue;
        }
        if pos + len > payload.len() {
            bail!("AVCC NALU 数据截断：需要 {len} 字节，剩余 {} 字节", payload.len() - pos);
        }
        let nalu = &payload[pos..pos + len];
        pos += len;

        let nalu_type = nalu[0] & 0x1F;
        match nalu_type {
            NALU_IDR => has_idr = true,
            NALU_SPS => has_sps = true,
            NALU_PPS => has_pps = true,
            NALU_AUD => continue,
            _ => {}
        }
        nalus.push(nalu);
    }

    let is_keyframe = has_idr || keyframe_hint;

    let mut out = Vec::with_capacity(payload.len() + 64);

    if let Some(cached) = params {
        // 若帧内携带了新的内联 SPS/PPS，顺手刷新缓存。
        if has_sps {
            cached.sps = nalus
                .iter()
                .filter(|n| (n[0] & 0x1F) == NALU_SPS)
                .map(|n| normalize_sps_color_vui(n))
                .collect();
        }
        if has_pps {
            cached.pps = nalus
                .iter()
                .filter(|n| (n[0] & 0x1F) == NALU_PPS)
                .map(|n| n.to_vec())
                .collect();
        }
        if is_keyframe && !has_sps {
            for sps in &cached.sps {
                out.extend_from_slice(&ANNEXB_START_CODE);
                out.extend_from_slice(sps);
            }
        }
        if is_keyframe && !has_pps {
            for pps in &cached.pps {
                out.extend_from_slice(&ANNEXB_START_CODE);
                out.extend_from_slice(pps);
            }
        }
    }

    for nalu in nalus {
        out.extend_from_slice(&ANNEXB_START_CODE);
        if (nalu[0] & 0x1F) == NALU_SPS {
            out.extend_from_slice(&normalize_sps_color_vui(nalu));
        } else {
            out.extend_from_slice(nalu);
        }
    }

    Ok((out, is_keyframe))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_avcc() -> Vec<u8> {
        let sps = [0x67u8, 0x4D, 0x40, 0x29, 0x9A, 0x64];
        let pps = [0x68u8, 0xEE, 0x3C, 0x80];
        let mut rec = vec![
            0x01, 0x4D, 0x40, 0x29, // version + Main Profile L4.1
            0xFF, // 4-byte length prefix
            0xE1, // 1 SPS
            0x00, sps.len() as u8,
        ];
        rec.extend_from_slice(&sps);
        rec.push(0x01); // 1 PPS
        rec.extend_from_slice(&[0x00, pps.len() as u8]);
        rec.extend_from_slice(&pps);
        rec
    }

    #[test]
    fn parses_avcc_record_and_builds_codec_string() {
        let parsed = parse_avcc_record(&sample_avcc()).unwrap();
        assert_eq!(parsed.nalu_length_size, 4);
        assert_eq!(parsed.codec_string, "avc1.4D4029");
        assert_eq!(parsed.sps.len(), 1);
        assert_eq!(parsed.pps.len(), 1);
        assert_eq!(parsed.sps[0][0] & 0x1F, NALU_SPS);
        assert_eq!(parsed.pps[0][0] & 0x1F, NALU_PPS);
    }

    #[test]
    fn prepends_sps_and_pps_on_idr_frame() {
        let mut params = parse_avcc_record(&sample_avcc()).unwrap();
        let idr = [0x65u8, 0x88, 0x84, 0x00];
        let mut avcc_frame = Vec::new();
        avcc_frame.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        avcc_frame.extend_from_slice(&idr);

        let (annexb, is_key) = avcc_to_annexb(&avcc_frame, 4, Some(&mut params), true).unwrap();
        assert!(is_key);
        // 起始应为 start code + SPS (0x67)
        assert_eq!(&annexb[0..5], &[0, 0, 0, 1, 0x67]);
        // 结尾应包含 IDR slice
        assert!(annexb.ends_with(&idr));
    }

    #[test]
    fn does_not_prepend_params_on_delta_frame() {
        let mut params = parse_avcc_record(&sample_avcc()).unwrap();
        let p_slice = [0x41u8, 0x9A, 0x11];
        let mut avcc_frame = Vec::new();
        avcc_frame.extend_from_slice(&(p_slice.len() as u32).to_be_bytes());
        avcc_frame.extend_from_slice(&p_slice);

        let (annexb, is_key) = avcc_to_annexb(&avcc_frame, 4, Some(&mut params), false).unwrap();
        assert!(!is_key);
        assert_eq!(annexb, vec![0, 0, 0, 1, 0x41, 0x9A, 0x11]);
    }

    fn write_ue(w: &mut BitWriter, val: u32) {
        let code = val + 1;
        let bits = 32 - code.leading_zeros() as usize;
        for _ in 0..(bits - 1) {
            w.push_bit(0);
        }
        w.push_bits(code, bits);
    }

    fn build_high_profile_sps(
        with_vui: bool,
        with_aspect_ratio: bool,
        with_video_signal_type: bool,
        full_range: bool,
        primaries_transfer_matrix: Option<(u8, u8, u8)>,
        tail_bits: &[u8],
    ) -> Vec<u8> {
        let mut w = BitWriter::new(32);
        w.push_bits(100, 8); // High profile
        w.push_bits(0x00, 8);
        w.push_bits(41, 8); // L4.1
        write_ue(&mut w, 0); // seq_parameter_set_id
        write_ue(&mut w, 1); // chroma_format_idc = 4:2:0
        write_ue(&mut w, 0); // bit_depth_luma_minus8
        write_ue(&mut w, 0); // bit_depth_chroma_minus8
        w.push_bit(0); // qpprime_y_zero_transform_bypass_flag
        w.push_bit(0); // seq_scaling_matrix_present_flag
        write_ue(&mut w, 0); // log2_max_frame_num_minus4
        write_ue(&mut w, 2); // pic_order_cnt_type = 2
        write_ue(&mut w, 1); // max_num_ref_frames
        w.push_bit(0); // gaps_in_frame_num_value_allowed_flag
        write_ue(&mut w, 119); // pic_width_in_mbs_minus1 (1920)
        write_ue(&mut w, 67); // pic_height_in_map_units_minus1 (1088)
        w.push_bit(1); // frame_mbs_only_flag
        w.push_bit(1); // direct_8x8_inference_flag
        w.push_bit(1); // frame_cropping_flag
        write_ue(&mut w, 0);
        write_ue(&mut w, 0);
        write_ue(&mut w, 0);
        write_ue(&mut w, 4); // crop bottom 8px -> 1080

        if !with_vui {
            w.push_bit(0);
        } else {
            w.push_bit(1);
            if with_aspect_ratio {
                w.push_bit(1); // aspect_ratio_info_present_flag
                w.push_bits(1, 8); // 1:1
            } else {
                w.push_bit(0);
            }
            w.push_bit(0); // overscan_info_present_flag
            if with_video_signal_type {
                w.push_bit(1);
                w.push_bits(5, 3);
                w.push_bit(if full_range { 1 } else { 0 });
                if let Some((p, t, m)) = primaries_transfer_matrix {
                    w.push_bit(1);
                    w.push_bits(u32::from(p), 8);
                    w.push_bits(u32::from(t), 8);
                    w.push_bits(u32::from(m), 8);
                } else {
                    w.push_bit(0);
                }
            } else {
                w.push_bit(0);
            }
            for &b in tail_bits {
                w.push_bit(b);
            }
        }

        let rbsp = w.finish_rbsp();
        let escaped = escape_rbsp(&rbsp);
        let mut sps = Vec::with_capacity(1 + escaped.len());
        sps.push(0x67);
        sps.extend_from_slice(&escaped);
        sps
    }

    #[test]
    fn patches_sps_without_vui_to_bt709_srgb_limited() {
        let sps = build_high_profile_sps(false, false, false, false, None, &[]);
        assert_eq!(parse_sps_vui(&sps), Some(None));

        let patched = patch_sps_vui_srgb_bt709_limited(&sps).expect("应注入 VUI");
        assert_eq!(
            parse_sps_vui(&patched),
            Some(Some(SpsColorVui {
                video_full_range_flag: false,
                colour_primaries: Some(1),
                transfer_characteristics: Some(13),
                matrix_coefficients: Some(1),
            }))
        );
        assert!(
            patch_sps_vui_srgb_bt709_limited(&patched).is_none(),
            "二次补丁应幂等直通"
        );
    }

    #[test]
    fn patches_existing_vui_and_preserves_aspect_ratio_and_tail_bits() {
        let tail = [0, 1, 0, 1, 1, 0, 0, 0, 1];
        let sps = build_high_profile_sps(true, true, true, true, Some((1, 1, 1)), &tail);
        assert_eq!(
            parse_sps_vui(&sps),
            Some(Some(SpsColorVui {
                video_full_range_flag: true,
                colour_primaries: Some(1),
                transfer_characteristics: Some(1),
                matrix_coefficients: Some(1),
            }))
        );

        let patched = patch_sps_vui_srgb_bt709_limited(&sps).expect("应重写为 sRGB + limited");
        assert_eq!(
            parse_sps_vui(&patched),
            Some(Some(SpsColorVui {
                video_full_range_flag: false,
                colour_primaries: Some(1),
                transfer_characteristics: Some(13),
                matrix_coefficients: Some(1),
            }))
        );

        let parsed = inspect_sps_rbsp(&patched).unwrap();
        let mut r = BitReader::new(&parsed.rbsp, parsed.stop_bit_pos);
        r.bit_pos = parsed.vui_flag_pos + 1;
        assert_eq!(r.read_bit(), Some(1), "应保留 aspect_ratio_info_present_flag");
        assert_eq!(r.read_bits(8), Some(1), "应保留 aspect_ratio_idc");
        assert_eq!(r.read_bit(), Some(0), "应保留 overscan_info_present_flag");

        let mut extracted_tail = Vec::new();
        for pos in parsed.after_vst_pos..parsed.stop_bit_pos {
            extracted_tail.push((parsed.rbsp[pos >> 3] >> (7 - (pos & 7))) & 1);
        }
        assert_eq!(extracted_tail, tail, "应逐 bit 保留 VUI 尾部字段");
        assert!(patch_sps_vui_srgb_bt709_limited(&patched).is_none());
    }

    #[test]
    fn rbsp_emulation_prevention_roundtrips() {
        let raw = vec![0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x03, 0x04];
        let escaped = escape_rbsp(&raw);
        assert_ne!(escaped, raw);
        let unescaped = unescape_rbsp(&escaped);
        assert_eq!(unescaped, raw);
    }
}
