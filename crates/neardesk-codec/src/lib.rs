//! 视频编码层。
//!
//! 优先使用硬件 H.264 编码（macOS VideoToolbox / Windows AMF·NVENC·QSV·MF），
//! 当主控端不支持 WebCodecs 或本机未检测到 H.264 编码环境时，自动无缝回落到软件 JPEG。

pub mod annexb;
pub mod flv;
#[cfg(feature = "hw-encode")]
pub mod h264;
#[cfg(all(feature = "hw-encode", target_os = "macos"))]
pub mod videotoolbox;
pub mod yuv;
pub use crate::yuv::nv12_to_rgb;

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder};
use neardesk_capture::{expected_frame_bytes, PixelFormat, RawFrame};
pub use neardesk_protocol::VideoCodecPreference;
use neardesk_protocol::VideoFormat;

/// 编码参数。
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// 目标帧率，仅用于推流侧节流与 Welcome 消息。
    pub fps: u32,
    /// 输出宽度上限，超过则等比缩放。
    pub max_width: u32,
    /// JPEG 质量（20-95）。
    pub jpeg_quality: u8,
    /// H.264 目标码率（kbps），局域网默认 20000 kbps（20 Mbps）。
    pub bitrate_kbps: u32,
    /// 编码格式偏好。
    pub codec: VideoCodecPreference,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            fps: 60,
            max_width: 2560,
            jpeg_quality: 78,
            bitrate_kbps: 20_000,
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
        self.bitrate_kbps = self.bitrate_kbps.clamp(500, 100_000);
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

    /// 若编码器内部管线仍有在途帧未吐出（例如异步硬件 H.264 编码器），返回 true。
    fn needs_flush(&self) -> bool {
        false
    }

    /// 排空编码器已产出但尚未取走的额外数据包，防止输出队列积压。
    fn drain_pending(&mut self) -> Result<Vec<EncodedFrame>> {
        Ok(Vec::new())
    }

    /// 当已编码的帧间参考链断裂（例如极端拥塞导致已编码 H.264 包被迫丢弃）时调用，
    /// 通知编码器尽快重置参考链并在下一帧产出新的 IDR 关键帧。
    fn notify_reference_lost(&mut self) {}
}

/// 软件 JPEG 编码器。
pub struct JpegFrameEncoder {
    config: EncoderConfig,
    sequence: u32,
    rgb_buf: Vec<u8>,
    native_scratch: Vec<u8>,
}

impl JpegFrameEncoder {
    pub fn new(config: EncoderConfig) -> Self {
        Self {
            config: config.sanitized(),
            sequence: 0,
            rgb_buf: Vec::new(),
            native_scratch: Vec::new(),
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

        let expected = expected_frame_bytes(frame.width, frame.height, frame.pixel_format)
            .context("画面尺寸溢出")?;
        let pixels = frame.resolve_pixels(&mut self.native_scratch)?;
        if pixels.len() < expected {
            anyhow::bail!(
                "帧缓冲长度不足：{} < {}（{}x{}）",
                pixels.len(),
                expected,
                frame.width,
                frame.height
            );
        }

        let (target_w, target_h) =
            Self::scaled_size(frame.width, frame.height, self.config.max_width);

        if frame.pixel_format == PixelFormat::Nv12 {
            yuv::nv12_to_rgb(
                &pixels[..expected],
                frame.width,
                frame.height,
                target_w,
                target_h,
                &mut self.rgb_buf,
            );
        } else {
            // 单遍 RGBA/BGRA -> RGB 缩放写入复用缓冲，避免 image::resize 的多份临时分配。
            downscale_to_rgb(
                &pixels[..expected],
                frame.pixel_format,
                frame.width,
                frame.height,
                target_w,
                target_h,
                &mut self.rgb_buf,
            );
        }

        let est_cap = ((target_w as usize) * (target_h as usize) / 4).max(4096);
        let mut out = Vec::with_capacity(est_cap);
        let encoder = JpegEncoder::new_with_quality(&mut out, self.config.jpeg_quality);
        encoder
            .write_image(&self.rgb_buf, target_w, target_h, ExtendedColorType::Rgb8)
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

/// 单遍 RGBA8 到 RGB8 的双线性缩放器（支持原尺寸快速拷贝），复用目标缓冲区。
pub fn downscale_rgba_to_rgb(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) {
    downscale_to_rgb(src, PixelFormat::Rgba, src_w, src_h, dst_w, dst_h, dst);
}

/// 并行 RGBA8 / BGRA8 到 RGB8 的双线性缩放器（支持原尺寸快速拷贝），复用目标缓冲区。
pub fn downscale_to_rgb(
    src: &[u8],
    format: PixelFormat,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) {
    let dst_len = (dst_w as usize) * (dst_h as usize) * 3;
    dst.resize(dst_len, 0);
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }

    let (r_idx, b_idx) = match format {
        PixelFormat::Rgba => (0usize, 2usize),
        PixelFormat::Bgra => (2usize, 0usize),
        PixelFormat::Nv12 => {
            nv12_to_rgb(src, src_w, src_h, dst_w, dst_h, dst);
            return;
        }
    };

    if dst_w == src_w && dst_h == src_h {
        for (px, out) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
            out[0] = px[r_idx];
            out[1] = px[1];
            out[2] = px[b_idx];
        }
        return;
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let src_stride = sw * 4;

    let step_x_fp = if dw > 1 {
        (((sw - 1) as u64) << 16) / ((dw - 1) as u64)
    } else {
        0
    };
    let step_y_fp = if dh > 1 {
        (((sh - 1) as u64) << 16) / ((dh - 1) as u64)
    } else {
        0
    };

    let mut x_map = Vec::with_capacity(dw);
    for dx in 0..dw {
        let sx_fp = (dx as u64) * step_x_fp;
        let x0 = ((sx_fp >> 16) as usize).min(sw - 1);
        let x1 = (x0 + 1).min(sw - 1);
        let wx1 = (sx_fp & 0xFFFF) as u32;
        let wx0 = 65536 - wx1;
        x_map.push((x0 * 4, x1 * 4, wx0, wx1));
    }

    let workers = if dw * dh >= 640 * 480 && dh >= 8 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 4)
    } else {
        1
    };

    let process_band = |dy_start: usize, out_band: &mut [u8]| {
        let rows = out_band.len() / (dw * 3);
        for local_y in 0..rows {
            let dy = dy_start + local_y;
            let sy_fp = (dy as u64) * step_y_fp;
            let y0 = ((sy_fp >> 16) as usize).min(sh - 1);
            let y1 = (y0 + 1).min(sh - 1);
            let wy1 = (sy_fp & 0xFFFF) as u64;
            let wy0 = 65536 - wy1;

            let row0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
            let row1 = &src[y1 * src_stride..(y1 + 1) * src_stride];
            let out_row = &mut out_band[local_y * dw * 3..(local_y + 1) * dw * 3];

            for (dx, &(x0_off, x1_off, wx0, wx1)) in x_map.iter().enumerate() {
                let out_off = dx * 3;
                for (c_out, c_in) in [(0usize, r_idx), (1usize, 1usize), (2usize, b_idx)] {
                    let p00 = row0[x0_off + c_in] as u32;
                    let p10 = row0[x1_off + c_in] as u32;
                    let p01 = row1[x0_off + c_in] as u32;
                    let p11 = row1[x1_off + c_in] as u32;
                    let top = (p00 * wx0 + p10 * wx1) as u64;
                    let bot = (p01 * wx0 + p11 * wx1) as u64;
                    out_row[out_off + c_out] =
                        (((top * wy0 + bot * wy1) + (1u64 << 31)) >> 32) as u8;
                }
            }
        }
    };

    if workers == 1 {
        process_band(0, dst);
    } else {
        let rows_per_band = dh.div_ceil(workers).max(1);
        let row_bytes = dw * 3;
        std::thread::scope(|scope| {
            for (idx, chunk) in dst.chunks_mut(rows_per_band * row_bytes).enumerate() {
                let dy_start = idx * rows_per_band;
                scope.spawn(move || process_band(dy_start, chunk));
            }
        });
    }
}

/// 返回本机探测到的 H.264 编码后端名（用于前端状态展示）。
///
/// 注意：应用启动阶段会立刻调用本函数，因此这里**绝不**拉起 FFmpeg 探测 GPU 编码器，
/// 避免开机自启时并发初始化 AMD AMF / D3D11 编码上下文与 WebView2 触发显卡驱动 TDR 崩溃；
/// 真实编码器探测推迟到首次有主控端连接、调用 [`select_encoder`] 时执行。
pub fn detected_h264_backend_name() -> Option<&'static str> {
    #[cfg(all(feature = "hw-encode", target_os = "macos"))]
    if videotoolbox::VideoToolboxEncoder::is_available() {
        return Some("h264_videotoolbox");
    }
    #[cfg(feature = "hw-encode")]
    {
        if let Some(resolved) = h264::cached_backend() {
            return Some(resolved.backend.ffmpeg_name());
        }
        if h264::has_ffmpeg_binary_fast() {
            return Some("h264_auto");
        }
        None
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

    #[cfg(all(feature = "hw-encode", target_os = "macos"))]
    if client_accepts_h264 && config.codec != VideoCodecPreference::Jpeg {
        if let Some(vt) = videotoolbox::VideoToolboxEncoder::try_new(config.clone()) {
            return Box::new(vt);
        }
    }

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
        let mut frame = RawFrame::new(width, height, vec![128u8; (width * height * 4) as usize], 16);
        frame.unchanged = unchanged;
        frame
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
        let broken = RawFrame::new(100, 100, vec![0u8; 16], 0);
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

    #[test]
    fn downscale_rgba_to_rgb_handles_identity_and_scaling() {
        let src = vec![
            10, 20, 30, 255, 50, 60, 70, 255, 90, 100, 110, 255, 130, 140, 150, 255,
        ];
        let mut dst = Vec::new();
        downscale_rgba_to_rgb(&src, 2, 2, 2, 2, &mut dst);
        assert_eq!(dst, vec![10, 20, 30, 50, 60, 70, 90, 100, 110, 130, 140, 150]);

        let solid = vec![42u8; 8 * 6 * 4];
        downscale_rgba_to_rgb(&solid, 8, 6, 5, 3, &mut dst);
        assert_eq!(dst.len(), 5 * 3 * 3);
        assert!(dst.iter().all(|&b| b == 42));
    }

    #[test]
    fn jpeg_encoder_skips_empty_unchanged_frame() {
        let mut encoder = JpegFrameEncoder::new(EncoderConfig::default());
        let empty_unchanged = RawFrame::unchanged(64, 64, 33);
        assert!(encoder.encode(&empty_unchanged, false).unwrap().is_none());
    }
}
