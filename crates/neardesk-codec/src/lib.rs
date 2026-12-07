//! 视频编码层。
//!
//! 优先使用硬件 H.264 编码（macOS VideoToolbox / Windows AMF·NVENC·QSV·MF），
//! 当主控端不支持 WebCodecs 或本机未检测到 H.264 编码环境时，自动无缝回落到软件 JPEG。

pub mod annexb;
pub mod flv;
#[cfg(feature = "hw-encode")]
pub mod h264;

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ExtendedColorType, ImageBuffer, ImageEncoder, Rgba};
use neardesk_capture::RawFrame;
use neardesk_protocol::VideoFormat;
use serde::{Deserialize, Serialize};

/// 编码策略偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecPreference {
    /// 自动协商：主控端支持 H.264 且本机硬件编码可用时走 H.264，否则回落 JPEG。
    #[default]
    Auto,
    /// 优先使用 H.264（若两端协商失败仍会安全回落 JPEG）。
    H264,
    /// 强制使用软件 JPEG。
    Jpeg,
}

/// 编码参数。
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// 目标帧率，仅用于推流侧节流与 Welcome 消息。
    pub fps: u32,
    /// 输出宽度上限，超过则等比缩放。
    pub max_width: u32,
    /// JPEG 质量（20-95）。
    pub jpeg_quality: u8,
    /// H.264 目标码率（kbps），局域网默认 8000 kbps（8 Mbps）。
    pub bitrate_kbps: u32,
    /// 编码格式偏好。
    pub codec: VideoCodecPreference,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            fps: 30,
            max_width: 1600,
            jpeg_quality: 72,
            bitrate_kbps: 8000,
            codec: VideoCodecPreference::Auto,
        }
    }
}

impl EncoderConfig {
    /// 把非法值夹到安全区间，避免前端传入 0 或 999 这种参数。
    pub fn sanitized(mut self) -> Self {
        self.fps = self.fps.clamp(1, 60);
        self.max_width = self.max_width.clamp(320, 3840);
        self.jpeg_quality = self.jpeg_quality.clamp(20, 95);
        self.bitrate_kbps = self.bitrate_kbps.clamp(500, 50_000);
        self
    }
}

/// 编码后的一帧。
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub format: VideoFormat,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
    pub pts_ms: u64,
    pub sequence: u32,
    pub data: Vec<u8>,
}

pub trait VideoEncoder: Send {
    fn config(&self) -> &EncoderConfig;

    fn format(&self) -> VideoFormat;

    fn backend_name(&self) -> &'static str;

    /// 编码一帧。返回 `None` 表示这一帧被主动跳过（画面没变化且未强制关键帧）。
    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<Option<EncodedFrame>>;
}

/// 软件 JPEG 编码器。
pub struct JpegFrameEncoder {
    config: EncoderConfig,
    sequence: u32,
}

impl JpegFrameEncoder {
    pub fn new(config: EncoderConfig) -> Self {
        Self {
            config: config.sanitized(),
            sequence: 0,
        }
    }

    /// 按 `max_width` 等比缩放，返回目标尺寸；不需要缩放时原样返回。
    pub fn scaled_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
        if width <= max_width || width == 0 {
            return (width.max(1), height.max(1));
        }
        let ratio = max_width as f32 / width as f32;
        let scaled_height = ((height as f32 * ratio).round() as u32).max(1);
        (max_width, scaled_height)
    }
}

impl VideoEncoder for JpegFrameEncoder {
    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn format(&self) -> VideoFormat {
        VideoFormat::Jpeg
    }

    fn backend_name(&self) -> &'static str {
        "jpeg"
    }

    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<Option<EncodedFrame>> {
        if frame.unchanged && !force_keyframe {
            return Ok(None);
        }

        let expected = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|px| px.checked_mul(4))
            .context("画面尺寸溢出")?;
        if frame.rgba.len() < expected {
            anyhow::bail!(
                "RGBA 缓冲长度不足：{} < {}（{}x{}）",
                frame.rgba.len(),
                expected,
                frame.width,
                frame.height
            );
        }

        let (target_w, target_h) =
            Self::scaled_size(frame.width, frame.height, self.config.max_width);

        // 零拷贝借用原始 RGBA 切片，避免 Retina 屏每帧复制数十 MB 内存。
        let rgb = if (target_w, target_h) != (frame.width, frame.height) {
            let view = ImageBuffer::<Rgba<u8>, &[u8]>::from_raw(
                frame.width,
                frame.height,
                &frame.rgba[..expected],
            )
            .context("构造 RGBA 视图失败")?;
            let resized = image::imageops::resize(
                &view,
                target_w,
                target_h,
                image::imageops::FilterType::Triangle,
            );
            DynamicImage::ImageRgba8(resized).to_rgb8().into_raw()
        } else {
            let mut rgb = Vec::with_capacity((target_w as usize) * (target_h as usize) * 3);
            for px in frame.rgba[..expected].chunks_exact(4) {
                rgb.extend_from_slice(&px[..3]);
            }
            rgb
        };

        let mut out = Vec::new();
        let encoder = JpegEncoder::new_with_quality(&mut out, self.config.jpeg_quality);
        encoder
            .write_image(&rgb, target_w, target_h, ExtendedColorType::Rgb8)
            .context("JPEG 编码失败")?;

        self.sequence = self.sequence.wrapping_add(1);
        Ok(Some(EncodedFrame {
            format: VideoFormat::Jpeg,
            // JPEG 每帧都是完整图像，天然可作为关键帧。
            keyframe: true,
            width: target_w,
            height: target_h,
            pts_ms: frame.pts_ms,
            sequence: self.sequence,
            data: out,
        }))
    }
}

/// 返回本机探测到的 H.264 编码后端名（用于前端状态展示）。
pub fn detected_h264_backend_name() -> Option<&'static str> {
    #[cfg(feature = "hw-encode")]
    {
        h264::probe_best_backend().map(|r| r.backend.ffmpeg_name())
    }
    #[cfg(not(feature = "hw-encode"))]
    {
        None
    }
}

/// 按两端协商结果与本机硬件能力挑选最佳编码器。
pub fn select_encoder(config: EncoderConfig, client_codecs: &[VideoFormat]) -> Box<dyn VideoEncoder> {
    let config = config.sanitized();
    let client_accepts_h264 = client_codecs.contains(&VideoFormat::H264);

    #[cfg(feature = "hw-encode")]
    if client_accepts_h264 && config.codec != VideoCodecPreference::Jpeg {
        if let Some(hw) = h264::FfmpegH264Encoder::try_from_probe(config.clone()) {
            return Box::new(hw);
        }
    }

    let _ = client_accepts_h264;
    Box::new(JpegFrameEncoder::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_frame(width: u32, height: u32, unchanged: bool) -> RawFrame {
        let rgba = vec![128u8; (width * height * 4) as usize];
        RawFrame {
            width,
            height,
            rgba,
            pts_ms: 16,
            unchanged,
        }
    }

    #[test]
    fn skips_unchanged_frames_unless_keyframe_requested() {
        let mut encoder = JpegFrameEncoder::new(EncoderConfig::default());
        assert!(encoder
            .encode(&solid_frame(64, 64, true), false)
            .unwrap()
            .is_none());
        assert!(encoder
            .encode(&solid_frame(64, 64, true), true)
            .unwrap()
            .is_some());
    }

    #[test]
    fn produces_decodable_jpeg_payload() {
        let mut encoder = JpegFrameEncoder::new(EncoderConfig::default());
        let frame = encoder.encode(&solid_frame(64, 48, false), true).unwrap().unwrap();
        assert_eq!(frame.format, VideoFormat::Jpeg);
        assert_eq!((frame.width, frame.height), (64, 48));
        assert!(frame.keyframe);
        assert_eq!(&frame.data[..2], &[0xFF, 0xD8], "JPEG SOI 标记");
        assert_eq!(&frame.data[frame.data.len() - 2..], &[0xFF, 0xD9], "JPEG EOI 标记");
        assert_eq!(frame.sequence, 1);
    }

    #[test]
    fn downscales_to_max_width_keeping_aspect_ratio() {
        assert_eq!(JpegFrameEncoder::scaled_size(2560, 1600, 1600), (1600, 1000));
        assert_eq!(JpegFrameEncoder::scaled_size(1280, 720, 1600), (1280, 720));
        assert_eq!(JpegFrameEncoder::scaled_size(4, 3, 1600), (4, 3));
    }

    #[test]
    fn rejects_truncated_rgba_buffer() {
        let mut encoder = JpegFrameEncoder::new(EncoderConfig::default());
        let broken = RawFrame {
            width: 100,
            height: 100,
            rgba: vec![0u8; 16],
            pts_ms: 0,
            unchanged: false,
        };
        assert!(encoder.encode(&broken, true).is_err());
    }

    #[test]
    fn sanitizes_out_of_range_config() {
        let config = EncoderConfig {
            fps: 0,
            max_width: 99_999,
            jpeg_quality: 255,
            bitrate_kbps: 10,
            codec: VideoCodecPreference::Auto,
        }
        .sanitized();
        assert_eq!(config.fps, 1);
        assert_eq!(config.max_width, 3840);
        assert_eq!(config.jpeg_quality, 95);
        assert_eq!(config.bitrate_kbps, 500);
    }

    #[test]
    fn select_encoder_honors_jpeg_preference_and_legacy_clients() {
        let enc = select_encoder(
            EncoderConfig {
                codec: VideoCodecPreference::Jpeg,
                ..Default::default()
            },
            &[VideoFormat::H264, VideoFormat::Jpeg],
        );
        assert_eq!(enc.format(), VideoFormat::Jpeg);
        assert_eq!(enc.backend_name(), "jpeg");

        let legacy = select_encoder(EncoderConfig::default(), &[]);
        assert_eq!(legacy.format(), VideoFormat::Jpeg);
    }
}
