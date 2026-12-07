//! 视频编码层。
//!
//! 初始版本只实现软件 JPEG：任何 WebView 都能零依赖解码，适合先把链路跑通。
//! H.264 硬件编码（VideoToolbox / NVENC / AMF）按同样的 [`VideoEncoder`] 接口接入，
//! 打开 `hw-encode` feature 后由 [`select_encoder`] 优先选用，失败再回落到 JPEG。

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ExtendedColorType, ImageBuffer, ImageEncoder, Rgba};
use neardesk_capture::RawFrame;
use neardesk_protocol::VideoFormat;

/// 编码参数。
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// 目标帧率，仅用于推流侧节流与 Welcome 消息，编码器本身不做匀速控制。
    pub fps: u32,
    /// 输出宽度上限，超过则等比缩放。局域网带宽有限，1080p 以内的观感最稳。
    pub max_width: u32,
    /// JPEG 质量（1-100）。
    pub jpeg_quality: u8,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            fps: 30,
            max_width: 1600,
            jpeg_quality: 72,
        }
    }
}

impl EncoderConfig {
    /// 把非法值夹到安全区间，避免前端传入 0 或 999 这种参数。
    pub fn sanitized(mut self) -> Self {
        self.fps = self.fps.clamp(1, 60);
        self.max_width = self.max_width.clamp(320, 3840);
        self.jpeg_quality = self.jpeg_quality.clamp(20, 95);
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

/// 按当前编译特性挑选编码器。
///
/// 现阶段恒定返回 JPEG：硬件编码后端尚未接入，这里保留成函数是为了后续
/// 只改一处就能切换实现，调用方无需改动。
pub fn select_encoder(config: EncoderConfig) -> Box<dyn VideoEncoder> {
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
        }
        .sanitized();
        assert_eq!(config.fps, 1);
        assert_eq!(config.max_width, 3840);
        assert_eq!(config.jpeg_quality, 95);
    }
}
