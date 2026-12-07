//! 屏幕采集层。
//!
//! 抽象出 [`FrameSource`]，上层（net / core）只认这一层，
//! 因此集成测试可以用 [`MockFrameSource`] 在没有任何录屏权限的机器上跑通整条推流管线。
//! 真实实现基于 `xcap`：macOS 走 ScreenCaptureKit，Windows 走 DXGI/GDI。

use anyhow::{Context, Result};
use std::time::Instant;

#[cfg(feature = "test-util")]
mod mock;
#[cfg(feature = "test-util")]
pub use mock::MockFrameSource;

/// 显示器描述。
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    /// 显示器在虚拟桌面中的原点 X（macOS 为逻辑点，Windows 为物理像素）。
    pub x: i32,
    /// 显示器在虚拟桌面中的原点 Y。
    pub y: i32,
    /// 物理像素宽度（Retina 屏幕是逻辑点数的 2 倍）。
    pub width: u32,
    /// 物理像素高度。
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

impl DisplayInfo {
    pub fn logical_width(&self) -> f32 {
        self.width as f32 / self.scale_factor.max(0.1)
    }

    pub fn logical_height(&self) -> f32 {
        self.height as f32 / self.scale_factor.max(0.1)
    }
}

/// 一帧原始画面，RGBA8 紧密排列（无行对齐填充）。
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// 相对采集会话启动时刻的毫秒数。
    pub pts_ms: u64,
    /// 与上一帧相比是否没有变化。静止桌面时跳过编码可以省掉大量 CPU 与带宽。
    pub unchanged: bool,
}

impl RawFrame {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>, pts_ms: u64) -> Self {
        Self {
            width,
            height,
            rgba,
            pts_ms,
            unchanged: false,
        }
    }

    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }
}

/// 采集源。所有实现都必须能跨线程移动，因为采集跑在独立的阻塞线程上。
pub trait FrameSource: Send {
    fn display(&self) -> &DisplayInfo;
    fn next_frame(&mut self) -> Result<RawFrame>;
}

/// 枚举当前机器的所有显示器。
pub fn list_displays() -> Result<Vec<DisplayInfo>> {
    let monitors = xcap::Monitor::all().context("枚举显示器失败，请检查录屏权限")?;
    let mut out = Vec::with_capacity(monitors.len());
    for monitor in monitors {
        out.push(describe(&monitor)?);
    }
    if out.is_empty() {
        anyhow::bail!("没有检测到任何显示器");
    }
    Ok(out)
}

fn describe(monitor: &xcap::Monitor) -> Result<DisplayInfo> {
    Ok(DisplayInfo {
        id: monitor.id().context("读取显示器 id 失败")?,
        name: monitor.name().unwrap_or_else(|_| "Display".to_string()),
        x: monitor.x().unwrap_or(0),
        y: monitor.y().unwrap_or(0),
        width: monitor.width().context("读取显示器宽度失败")?,
        height: monitor.height().context("读取显示器高度失败")?,
        scale_factor: monitor.scale_factor().unwrap_or(1.0),
        is_primary: monitor.is_primary().unwrap_or(false),
    })
}

/// 基于 `xcap` 的真实采集源。
pub struct XcapSource {
    monitor: xcap::Monitor,
    info: DisplayInfo,
    started: Instant,
    last_signature: u64,
}

impl XcapSource {
    /// 按 id 选显示器；传 `None` 时优先主屏，没有主屏就取第一块。
    pub fn new(display_id: Option<u32>) -> Result<Self> {
        let monitors = xcap::Monitor::all().context("枚举显示器失败，请检查录屏权限")?;
        if monitors.is_empty() {
            anyhow::bail!("没有检测到任何显示器");
        }

        let mut chosen: Option<(xcap::Monitor, DisplayInfo)> = None;
        let mut fallback: Option<(xcap::Monitor, DisplayInfo)> = None;
        for monitor in monitors {
            let info = describe(&monitor)?;
            if let Some(wanted) = display_id {
                if info.id == wanted {
                    chosen = Some((monitor, info));
                    break;
                }
            } else if info.is_primary {
                chosen = Some((monitor, info));
                break;
            } else if fallback.is_none() {
                fallback = Some((monitor, info));
            }
        }

        let (monitor, info) = chosen
            .or(fallback)
            .context("没有找到可用的显示器")?;
        Ok(Self {
            monitor,
            info,
            started: Instant::now(),
            last_signature: 0,
        })
    }

    pub fn info(&self) -> &DisplayInfo {
        &self.info
    }
}

impl FrameSource for XcapSource {
    fn display(&self) -> &DisplayInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<RawFrame> {
        let image = self
            .monitor
            .capture_image()
            .context("抓取屏幕失败，请确认已授予录屏权限")?;

        let width = image.width();
        let height = image.height();
        let rgba = image.into_raw();
        let signature = frame_signature(&rgba);
        let unchanged = signature == self.last_signature;
        self.last_signature = signature;

        Ok(RawFrame {
            width,
            height,
            rgba,
            pts_ms: self.started.elapsed().as_millis() as u64,
            unchanged,
        })
    }
}

/// 计算整帧指纹，用来判断「这一帧和上一帧是否一样」。
///
/// 按 8 字节一组做乘加混合：1080p RGBA 约 8MB，实测 1ms 左右，
/// 比 JPEG 编码便宜一个量级，因此可以对整帧做精确比对，不会漏掉局部变化。
pub fn frame_signature(rgba: &[u8]) -> u64 {
    const PRIME: u64 = 0x9E37_79B1_85EB_CA87;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut chunks = rgba.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("chunks_exact(8) 保证长度"));
        hash = (hash ^ word).wrapping_mul(PRIME);
        hash ^= hash >> 29;
    }
    for &byte in chunks.remainder() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_is_stable_for_identical_frames() {
        let frame = vec![7u8; 64 * 64 * 4];
        assert_eq!(frame_signature(&frame), frame_signature(&frame.clone()));
    }

    #[test]
    fn signature_changes_on_any_single_byte_change() {
        let mut frame = vec![0u8; 64 * 64 * 4];
        for index in [0usize, 3, 100, 4095, frame.len() - 1] {
            let before = frame_signature(&frame);
            frame[index] = 255;
            assert_ne!(before, frame_signature(&frame), "第 {index} 字节变化未被发现");
            frame[index] = 0;
        }
    }

    #[test]
    fn signature_handles_empty_input() {
        assert_eq!(frame_signature(&[]), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn display_info_converts_to_logical_size() {
        let info = DisplayInfo {
            id: 1,
            name: "Built-in".into(),
            x: 0,
            y: 0,
            width: 3024,
            height: 1964,
            scale_factor: 2.0,
            is_primary: true,
        };
        assert!((info.logical_width() - 1512.0).abs() < f32::EPSILON);
    }
}
