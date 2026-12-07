//! 极简 FLV 流式解复用器。
//!
//! 让 FFmpeg 硬件编码器以 `-f flv -flush_packets 1` 输出到 stdout 管道，
//! 可以借助 FLV Tag 的显式长度字段实现**零前瞻延迟（0-frame lookahead）**切帧：
//! 硬件编码器刚吐出第 N 帧，读取线程立刻拿到精确字节数并转换成 Annex-B 发出，
//! 无需像裸 Annex-B 流那样等待第 N+1 帧的起始码到来。

use crate::annexb::{avcc_to_annexb, parse_avcc_record, AvccParameterSets};
use anyhow::{bail, Context, Result};
use std::io::{self, Read};

const TAG_TYPE_VIDEO: u8 = 9;
const CODEC_ID_AVC: u8 = 7;
const AVC_PACKET_SEQ_HEADER: u8 = 0;
const AVC_PACKET_NALU: u8 = 1;
const AVC_PACKET_END_OF_SEQ: u8 = 2;

/// 从 FLV 流中解出的一帧 H.264（Annex-B）数据包。
#[derive(Debug, Clone)]
pub struct FlvVideoPacket {
    pub annexb: Vec<u8>,
    pub keyframe: bool,
    pub pts_ms: u64,
}

/// 面向任意 [`Read`]（如 FFmpeg stdout 管道）的逐帧 FLV 解复用器。
pub struct FlvTagReader<R: Read> {
    reader: R,
    header_read: bool,
    params: Option<AvccParameterSets>,
}

impl<R: Read> FlvTagReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            header_read: false,
            params: None,
        }
    }

    /// 读取下一帧完整的 H.264 视频数据。返回 `Ok(None)` 表示对端正常 EOF。
    pub fn next_video_frame(&mut self) -> Result<Option<FlvVideoPacket>> {
        if !self.header_read {
            let mut header = [0u8; 13];
            match read_exact_or_eof(&mut self.reader, &mut header)? {
                false => return Ok(None),
                true => {}
            }
            if &header[0..3] != b"FLV" {
                bail!("无效 FLV 流头：{:?}", &header[0..3]);
            }
            let data_offset =
                u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
            if data_offset > 9 {
                let extra = data_offset - 9;
                let mut skip = vec![0u8; extra];
                self.reader
                    .read_exact(&mut skip)
                    .context("跳过 FLV 扩展头失败")?;
            }
            self.header_read = true;
        }

        loop {
            let mut tag_header = [0u8; 11];
            if !read_exact_or_eof(&mut self.reader, &mut tag_header)? {
                return Ok(None);
            }

            let tag_type = tag_header[0] & 0x1F;
            let data_size =
                ((tag_header[1] as usize) << 16) | ((tag_header[2] as usize) << 8) | (tag_header[3] as usize);
            let ts_low =
                ((tag_header[4] as u32) << 16) | ((tag_header[5] as u32) << 8) | (tag_header[6] as u32);
            let ts_ext = (tag_header[7] as u32) << 24;
            let timestamp_ms = u64::from(ts_ext | ts_low);

            let mut body = vec![0u8; data_size];
            if data_size > 0 {
                self.reader
                    .read_exact(&mut body)
                    .context("读取 FLV Tag 载荷失败")?;
            }

            // 每个 Tag 末尾固定跟 4 字节 PreviousTagSize。
            let mut prev_size = [0u8; 4];
            if !read_exact_or_eof(&mut self.reader, &mut prev_size)? {
                return Ok(None);
            }

            if tag_type != TAG_TYPE_VIDEO || body.len() < 5 {
                continue;
            }

            let frame_type = (body[0] >> 4) & 0x0F;
            let codec_id = body[0] & 0x0F;
            if codec_id != CODEC_ID_AVC {
                continue;
            }

            let avc_packet_type = body[1];
            let avc_data = &body[5..];

            match avc_packet_type {
                AVC_PACKET_SEQ_HEADER => {
                    let parsed = parse_avcc_record(avc_data)?;
                    self.params = Some(parsed);
                }
                AVC_PACKET_NALU => {
                    let nalu_len_size = self
                        .params
                        .as_ref()
                        .map(|p| p.nalu_length_size)
                        .unwrap_or(4);
                    let keyframe_hint = frame_type == 1;
                    let (annexb, keyframe) =
                        avcc_to_annexb(avc_data, nalu_len_size, self.params.as_mut(), keyframe_hint)?;
                    if !annexb.is_empty() {
                        return Ok(Some(FlvVideoPacket {
                            annexb,
                            keyframe,
                            pts_ms: timestamp_ms,
                        }));
                    }
                }
                AVC_PACKET_END_OF_SEQ => return Ok(None),
                _ => {}
            }
        }
    }
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<bool> {
    let mut offset = 0;
    while offset < buf.len() {
        match reader.read(&mut buf[offset..]) {
            Ok(0) => {
                if offset == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "FLV 流提前截断").into());
            }
            Ok(n) => offset += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn push_tag(out: &mut Vec<u8>, tag_type: u8, ts_ms: u32, payload: &[u8]) {
        let len = payload.len();
        out.push(tag_type);
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
        out.push(((ts_ms >> 16) & 0xFF) as u8);
        out.push(((ts_ms >> 8) & 0xFF) as u8);
        out.push((ts_ms & 0xFF) as u8);
        out.push(((ts_ms >> 24) & 0xFF) as u8);
        out.extend_from_slice(&[0, 0, 0]); // StreamID
        out.extend_from_slice(payload);
        let prev_size = (11 + len) as u32;
        out.extend_from_slice(&prev_size.to_be_bytes());
    }

    #[test]
    fn demuxes_flv_sequence_header_idr_and_p_frames() {
        let mut stream = Vec::new();
        // FLV header (video only) + PreviousTagSize0
        stream.extend_from_slice(&[b'F', b'L', b'V', 1, 0x01, 0, 0, 0, 9, 0, 0, 0, 0]);

        // Tag 1: AVC sequence header (avcC)
        let sps = [0x67u8, 0x42, 0xE0, 0x28];
        let pps = [0x68u8, 0xCE, 0x3C, 0x80];
        let mut seq_body = vec![0x17, 0x00, 0, 0, 0];
        seq_body.extend_from_slice(&[0x01, 0x42, 0xE0, 0x28, 0xFF, 0xE1, 0x00, sps.len() as u8]);
        seq_body.extend_from_slice(&sps);
        seq_body.extend_from_slice(&[0x01, 0x00, pps.len() as u8]);
        seq_body.extend_from_slice(&pps);
        push_tag(&mut stream, TAG_TYPE_VIDEO, 0, &seq_body);

        // Tag 2: IDR frame
        let idr = [0x65u8, 0x88, 0x80];
        let mut idr_body = vec![0x17, 0x01, 0, 0, 0];
        idr_body.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        idr_body.extend_from_slice(&idr);
        push_tag(&mut stream, TAG_TYPE_VIDEO, 33, &idr_body);

        // Tag 3: P frame
        let p = [0x41u8, 0x9A, 0x22];
        let mut p_body = vec![0x27, 0x01, 0, 0, 0];
        p_body.extend_from_slice(&(p.len() as u32).to_be_bytes());
        p_body.extend_from_slice(&p);
        push_tag(&mut stream, TAG_TYPE_VIDEO, 66, &p_body);

        let mut reader = FlvTagReader::new(Cursor::new(stream));

        let f1 = reader.next_video_frame().unwrap().unwrap();
        assert!(f1.keyframe);
        assert_eq!(f1.pts_ms, 33);
        assert_eq!(&f1.annexb[0..5], &[0, 0, 0, 1, 0x67]);
        assert!(f1.annexb.ends_with(&idr));

        let f2 = reader.next_video_frame().unwrap().unwrap();
        assert!(!f2.keyframe);
        assert_eq!(f2.pts_ms, 66);
        assert_eq!(f2.annexb, vec![0, 0, 0, 1, 0x41, 0x9A, 0x22]);

        assert!(reader.next_video_frame().unwrap().is_none());
    }
}
