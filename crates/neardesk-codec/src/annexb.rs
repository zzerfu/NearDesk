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
        sps.push(record[pos..pos + len].to_vec());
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
                .map(|n| n.to_vec())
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
        out.extend_from_slice(nalu);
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
}
