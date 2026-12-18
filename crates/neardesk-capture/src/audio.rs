//! 系统音频采集抽象与 PCM 转换工具。
//!
//! 统一向 [`AudioSource`] 消费者输出交错立体声 16 位小端有符号 PCM（`pcm_s16le`）。
//! macOS 通过 ScreenCaptureKit 采集系统音频，Windows 通过 WASAPI Loopback 采集默认播放设备回环音频。

use anyhow::Result;
use std::time::Duration;

#[cfg(target_os = "macos")]
#[path = "audio_macos.rs"]
mod platform;

#[cfg(target_os = "windows")]
#[path = "audio_windows.rs"]
mod platform;

/// 音频流参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormatInfo {
    pub sample_rate: u32,
    pub channels: u8,
}

/// 一段系统音频采样数据（固定交错 `pcm_s16le`）。
#[derive(Debug, Clone)]
pub struct AudioChunk {
    pub sample_rate: u32,
    pub channels: u8,
    pub pcm_s16le: Vec<u8>,
    /// 相对采集启动时刻的毫秒数。
    pub pts_ms: u64,
}

/// 音频采集源。与 [`crate::FrameSource`] 类似，跑在独立的阻塞线程上。
pub trait AudioSource: Send {
    fn format(&self) -> AudioFormatInfo;
    fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk>>;
}

/// 真实系统音频采集源。
pub struct SystemAudioSource {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    inner: platform::PlatformAudioSource,
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    _phantom: (),
}

impl SystemAudioSource {
    pub fn new() -> Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            Ok(Self {
                inner: platform::PlatformAudioSource::new()?,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            anyhow::bail!("当前平台暂不支持系统音频采集")
        }
    }
}

impl AudioSource for SystemAudioSource {
    fn format(&self) -> AudioFormatInfo {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.inner.format()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            AudioFormatInfo {
                sample_rate: 48_000,
                channels: 2,
            }
        }
    }

    fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk>> {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.inner.next_chunk(timeout)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = timeout;
            anyhow::bail!("当前平台暂不支持系统音频采集")
        }
    }
}

/// 会话期间静音被控端本机扬声器的 RAII 守卫。
///
/// 仅在远控连接期间生效；断开连接、停止服务或退出应用时自动恢复连接前的静音/音量状态
/// （若连接前本机原本就是静音状态，断开后不会误解除静音）。
pub struct HostAudioMuteGuard {
    active: bool,
}

impl HostAudioMuteGuard {
    pub fn mute() -> Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            platform::mute_host_output()?;
            Ok(Self { active: true })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Ok(Self { active: false })
        }
    }
}

impl Drop for HostAudioMuteGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            restore_host_audio_if_muted();
        }
    }
}

/// 进程级兜底恢复：窗口关闭或退出前调用，确保被控端扬声器不会残留静音状态。
pub fn restore_host_audio_if_muted() {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        platform::restore_host_output();
    }
}

/// 显式取消被控端本机扬声器静音（主控端底部栏切换为「声音在远程端 / 两端均播放」时使用）。
pub fn unmute_host_audio() -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        platform::unmute_host_output()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Ok(())
    }
}

/// 把 `[-1.0, 1.0]` 浮点采样裁剪并量化到 `i16`。
#[inline]
pub fn f32_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let clamped = sample.clamp(-1.0, 1.0);
    (clamped * 32767.0).round() as i16
}

/// 把多声道平面 `f32`（`planes[ch][frame]`）混缩为交错立体声 `pcm_s16le`。
pub fn mix_planar_f32_to_stereo_s16le(planes: &[&[f32]], out: &mut Vec<u8>) {
    if planes.is_empty() {
        return;
    }
    let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
    if frames == 0 {
        return;
    }
    out.reserve(frames * 4);
    let left_plane = planes[0];
    let right_plane = if planes.len() >= 2 { planes[1] } else { planes[0] };
    for i in 0..frames {
        let l = f32_to_i16(left_plane[i]);
        let r = f32_to_i16(right_plane[i]);
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
    }
}

/// 把交错 `f32`（每帧 `src_channels` 个采样）混缩为交错立体声 `pcm_s16le`。
pub fn mix_interleaved_f32_to_stereo_s16le(
    samples: &[f32],
    src_channels: usize,
    out: &mut Vec<u8>,
) {
    if src_channels == 0 || samples.is_empty() {
        return;
    }
    let frames = samples.len() / src_channels;
    if frames == 0 {
        return;
    }
    out.reserve(frames * 4);
    for frame in samples.chunks_exact(src_channels) {
        let l = f32_to_i16(frame[0]);
        let r = f32_to_i16(if src_channels >= 2 { frame[1] } else { frame[0] });
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
    }
}

/// 把交错 `i16`（每帧 `src_channels` 个采样）混缩为交错立体声 `pcm_s16le`。
pub fn mix_interleaved_i16_to_stereo_s16le(
    samples: &[i16],
    src_channels: usize,
    out: &mut Vec<u8>,
) {
    if src_channels == 0 || samples.is_empty() {
        return;
    }
    let frames = samples.len() / src_channels;
    if frames == 0 {
        return;
    }
    out.reserve(frames * 4);
    for frame in samples.chunks_exact(src_channels) {
        let l = frame[0];
        let r = if src_channels >= 2 { frame[1] } else { frame[0] };
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
    }
}

/// 判断一段 `pcm_s16le` 是否几乎静音（最大绝对振幅 <= 2）。
pub fn is_silent_s16le(pcm: &[u8]) -> bool {
    for pair in pcm.chunks_exact(2) {
        let sample = i16::from_le_bytes([pair[0], pair[1]]);
        if sample.unsigned_abs() > 2 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f32_to_i16_clamps_and_handles_nan() {
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), 32767);
        assert_eq!(f32_to_i16(2.5), 32767);
        assert_eq!(f32_to_i16(-1.0), -32767);
        assert_eq!(f32_to_i16(-2.5), -32767);
        assert_eq!(f32_to_i16(f32::NAN), 0);
        assert_eq!(f32_to_i16(f32::INFINITY), 0);
    }

    #[test]
    fn mix_planar_f32_mono_duplicates_to_stereo() {
        let mono = [0.5f32, -0.5];
        let mut out = Vec::new();
        mix_planar_f32_to_stereo_s16le(&[&mono], &mut out);
        assert_eq!(out.len(), 8);
        let l0 = i16::from_le_bytes([out[0], out[1]]);
        let r0 = i16::from_le_bytes([out[2], out[3]]);
        let l1 = i16::from_le_bytes([out[4], out[5]]);
        let r1 = i16::from_le_bytes([out[6], out[7]]);
        assert_eq!(l0, r0);
        assert_eq!(l1, r1);
        assert!(l0 > 16000);
        assert!(l1 < -16000);
    }

    #[test]
    fn mix_interleaved_f32_downmixes_multichannel() {
        // 4 声道帧：取前两声道
        let samples = [0.5f32, -0.5, 0.25, 0.25];
        let mut out = Vec::new();
        mix_interleaved_f32_to_stereo_s16le(&samples, 4, &mut out);
        assert_eq!(out.len(), 4);
        let l = i16::from_le_bytes([out[0], out[1]]);
        let r = i16::from_le_bytes([out[2], out[3]]);
        assert!(l > 16000);
        assert!(r < -16000);
    }

    #[test]
    fn mix_interleaved_i16_copies_stereo() {
        let samples = [100i16, -200, 300, -400];
        let mut out = Vec::new();
        mix_interleaved_i16_to_stereo_s16le(&samples, 2, &mut out);
        assert_eq!(out.len(), 8);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 100);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), -200);
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), 300);
        assert_eq!(i16::from_le_bytes([out[6], out[7]]), -400);
    }

    #[test]
    fn silence_detection_allows_tiny_dither() {
        let mut pcm = Vec::new();
        for s in [0i16, 1, -2, 2, -1] {
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        assert!(is_silent_s16le(&pcm));
        pcm.extend_from_slice(&3i16.to_le_bytes());
        assert!(!is_silent_s16le(&pcm));
    }
}
