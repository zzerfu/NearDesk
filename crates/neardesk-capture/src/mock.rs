//! 测试用的假采集源：生成一块会缓慢变化的渐变色画面。
//!
//! 只在 `test-util` feature 下编译，用来验证「采集 → 编码 → 推流」管线，
//! 不依赖任何系统录屏权限，CI 里也能跑。

use crate::{AudioChunk, AudioFormatInfo, AudioSource, DisplayInfo, FrameSource, RawFrame};
use anyhow::Result;
use std::time::{Duration, Instant};

pub struct MockFrameSource {
    info: DisplayInfo,
    started: Instant,
    tick: u32,
    width: u32,
    height: u32,
}

impl MockFrameSource {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            info: DisplayInfo {
                id: 1,
                name: "Mock Display".into(),
                x: 0,
                y: 0,
                width,
                height,
                scale_factor: 1.0,
                is_primary: true,
            },
            started: Instant::now(),
            tick: 0,
            width,
            height,
        }
    }
}

impl FrameSource for MockFrameSource {
    fn display(&self) -> &DisplayInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<RawFrame> {
        self.tick = self.tick.wrapping_add(1);
        let mut rgba = vec![0u8; (self.width * self.height * 4) as usize];
        // 每帧整体加一，保证指纹一定变化，同时让 JPEG 编码有真实的渐变可压缩。
        let base = (self.tick % 255) as u8;
        for pixel in rgba.chunks_exact_mut(4) {
            pixel[0] = base;
            pixel[1] = 128;
            pixel[2] = 255u8.wrapping_sub(base);
            pixel[3] = 255;
        }
        Ok(RawFrame {
            width: self.width,
            height: self.height,
            rgba,
            pts_ms: self.started.elapsed().as_millis() as u64,
            unchanged: false,
        })
    }
}

/// 测试用的假音频采集源：每 20ms 生成一段 48kHz 立体声正弦/方波 PCM。
pub struct MockAudioSource {
    started: Instant,
    next_tick: Instant,
    sample_index: u64,
}

impl Default for MockAudioSource {
    fn default() -> Self {
        Self::new()
    }
}

impl MockAudioSource {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            next_tick: now,
            sample_index: 0,
        }
    }
}

impl AudioSource for MockAudioSource {
    fn format(&self) -> AudioFormatInfo {
        AudioFormatInfo {
            sample_rate: 48_000,
            channels: 2,
        }
    }

    fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk>> {
        let now = Instant::now();
        if self.next_tick > now {
            let wait = self.next_tick - now;
            if wait > timeout {
                std::thread::sleep(timeout);
                return Ok(None);
            }
            std::thread::sleep(wait);
        }
        self.next_tick += Duration::from_millis(20);

        let frames = 960usize;
        let mut pcm = Vec::with_capacity(frames * 4);
        for _ in 0..frames {
            let val: i16 = if (self.sample_index / 55) % 2 == 0 {
                1500
            } else {
                -1500
            };
            self.sample_index = self.sample_index.wrapping_add(1);
            pcm.extend_from_slice(&val.to_le_bytes());
            pcm.extend_from_slice(&val.to_le_bytes());
        }

        Ok(Some(AudioChunk {
            sample_rate: 48_000,
            channels: 2,
            pcm_s16le: pcm,
            pts_ms: self.started.elapsed().as_millis() as u64,
        }))
    }
}
