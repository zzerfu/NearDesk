//! 屏幕采集层。
//!
//! 抽象出 [`FrameSource`]，上层（net / core）只认这一层，
//! 因此集成测试可以用 [`MockFrameSource`] 在没有任何录屏权限的机器上跑通整条推流管线。
//! 真实实现基于 `xcap`：macOS 走 ScreenCaptureKit（`SCStream`），Windows 走 DXGI/GDI。

use anyhow::{Context, Result};
#[cfg(target_os = "macos")]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::RecvTimeoutError,
    Arc, Condvar, Mutex,
};
#[cfg(target_os = "macos")]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(feature = "test-util")]
mod mock;
#[cfg(feature = "test-util")]
pub use mock::MockFrameSource;

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

/// 检测当前进程是否已授予录屏权限（非 macOS 平台恒为 true）。
pub fn has_screen_capture_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { CGPreflightScreenCaptureAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// 触发系统录屏权限申请（macOS 会将应用注册到「录屏与系统录音」列表中）。
pub fn request_screen_capture_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { CGRequestScreenCaptureAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// 采集会话配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureOptions {
    pub display_id: Option<u32>,
    pub fps: u32,
    pub max_width: u32,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            display_id: None,
            fps: 60,
            max_width: 2560,
        }
    }
}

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

    pub fn unchanged(width: u32, height: u32, pts_ms: u64) -> Self {
        Self {
            width,
            height,
            rgba: Vec::new(),
            pts_ms,
            unchanged: true,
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
    let scale_factor = monitor.scale_factor().unwrap_or(1.0).max(0.1);
    let raw_w = monitor.width().context("读取显示器宽度失败")?;
    let raw_h = monitor.height().context("读取显示器高度失败")?;
    // xcap 在 macOS 上返回的是 CGDisplayBounds 逻辑点，而 DisplayInfo / ScreenInfo 统一存物理像素。
    #[cfg(target_os = "macos")]
    let (width, height) = (
        ((raw_w as f32) * scale_factor).round().max(1.0) as u32,
        ((raw_h as f32) * scale_factor).round().max(1.0) as u32,
    );
    #[cfg(not(target_os = "macos"))]
    let (width, height) = (raw_w, raw_h);

    Ok(DisplayInfo {
        id: monitor.id().context("读取显示器 id 失败")?,
        name: monitor.name().unwrap_or_else(|_| "Display".to_string()),
        x: monitor.x().unwrap_or(0),
        y: monitor.y().unwrap_or(0),
        width,
        height,
        scale_factor,
        is_primary: monitor.is_primary().unwrap_or(false),
    })
}

fn select_monitor(display_id: Option<u32>) -> Result<(xcap::Monitor, DisplayInfo)> {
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

    chosen.or(fallback).context("没有找到可用的显示器")
}

#[cfg(target_os = "macos")]
struct FrameMailbox {
    latest: Option<xcap::Frame>,
    seq: u64,
    closed: bool,
}

/// 基于 `xcap` 的真实采集源。
///
/// macOS 走 ScreenCaptureKit（`SCStream`）流式采集并在独立邮箱线程里仅保留最新帧；
/// Windows / Linux 走 `Monitor::capture_image()`。
#[cfg(target_os = "macos")]
pub struct XcapSource {
    info: DisplayInfo,
    started: Instant,
    last_signature: u64,
    last_seq: u64,
    last_width: u32,
    last_height: u32,
    frame_budget: Duration,
    recorder: Option<xcap::VideoRecorder>,
    mailbox: Arc<(Mutex<FrameMailbox>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    drainer: Option<JoinHandle<()>>,
}

#[cfg(not(target_os = "macos"))]
pub struct XcapSource {
    monitor: xcap::Monitor,
    info: DisplayInfo,
    started: Instant,
    last_signature: u64,
}

// SAFETY: Windows 上 `xcap::Monitor` 内部仅持有进程级 `HMONITOR`（`*mut c_void`），
// 无线程亲和状态；`XcapSource` 仅在初始化后移动到专属采集线程上独占使用（不实现 `Sync`）。
unsafe impl Send for XcapSource {}

impl XcapSource {
    /// 按 id 选显示器；传 `None` 时优先主屏，没有主屏就取第一块。
    pub fn new(display_id: Option<u32>) -> Result<Self> {
        Self::with_options(CaptureOptions {
            display_id,
            ..Default::default()
        })
    }

    /// 按指定参数初始化采集源。
    pub fn with_options(opts: CaptureOptions) -> Result<Self> {
        let (monitor, info) = select_monitor(opts.display_id)?;

        #[cfg(target_os = "macos")]
        {
            if !has_screen_capture_permission() {
                let _ = request_screen_capture_permission();
            }

            let fps = opts.fps.clamp(1, 60);
            let logical_w = info.logical_width().round().max(1.0) as u32;
            // 若目标最大宽度不超过逻辑宽度，让 ScreenCaptureKit 在合成器侧直接下采样到逻辑分辨率，
            // Retina 屏幕像素量直接降为 1/4。
            let output_size = if opts.max_width <= logical_w && info.scale_factor > 1.05 {
                xcap::OutputSize::Logical
            } else {
                xcap::OutputSize::Native
            };
            let rec_opts = xcap::VideoRecorderOptions::default()
                .fps(fps)
                .captures_cursor(true)
                .excludes_own_windows(false)
                .output_size(output_size);

            let (recorder, rx) = monitor.video_recorder_with_options(rec_opts).map_err(|err| {
                let _ = request_screen_capture_permission();
                anyhow::anyhow!(
                    "初始化 ScreenCaptureKit 录屏失败（{err}）。请在「系统设置 → 隐私与安全性 → 录屏与系统录音」中勾选 NearDesk 并重启应用"
                )
            })?;

            if let Err(err) = recorder.start() {
                let _ = request_screen_capture_permission();
                anyhow::bail!(
                    "启动 ScreenCaptureKit 录屏失败（{err}）。请在「系统设置 → 隐私与安全性 → 录屏与系统录音」中勾选 NearDesk 并重启应用"
                );
            }

            let mailbox = Arc::new((
                Mutex::new(FrameMailbox {
                    latest: None,
                    seq: 0,
                    closed: false,
                }),
                Condvar::new(),
            ));
            let stop_flag = Arc::new(AtomicBool::new(false));
            let mailbox_bg = mailbox.clone();
            let stop_bg = stop_flag.clone();

            let drainer = std::thread::Builder::new()
                .name("neardesk-sck-drain".into())
                .spawn(move || {
                    loop {
                        match rx.recv_timeout(Duration::from_millis(50)) {
                            Ok(frame) => {
                                let (lock, cvar) = &*mailbox_bg;
                                if let Ok(mut guard) = lock.lock() {
                                    guard.latest = Some(frame);
                                    guard.seq = guard.seq.wrapping_add(1);
                                    cvar.notify_one();
                                }
                            }
                            Err(RecvTimeoutError::Timeout) => {
                                if stop_bg.load(Ordering::Acquire) {
                                    break;
                                }
                            }
                            Err(RecvTimeoutError::Disconnected) => {
                                let (lock, cvar) = &*mailbox_bg;
                                if let Ok(mut guard) = lock.lock() {
                                    guard.closed = true;
                                    cvar.notify_all();
                                }
                                break;
                            }
                        }
                    }
                })
                .context("创建 ScreenCaptureKit 接收线程失败")?;

            let frame_budget = Duration::from_micros(1_000_000 / u64::from(fps))
                .clamp(Duration::from_millis(8), Duration::from_millis(50));

            Ok(Self {
                info,
                started: Instant::now(),
                last_signature: 0,
                last_seq: 0,
                last_width: 0,
                last_height: 0,
                frame_budget,
                recorder: Some(recorder),
                mailbox,
                stop_flag,
                drainer: Some(drainer),
            })
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (opts.fps, opts.max_width);
            Ok(Self {
                monitor,
                info,
                started: Instant::now(),
                last_signature: 0,
            })
        }
    }

    pub fn info(&self) -> &DisplayInfo {
        &self.info
    }
}

#[cfg(target_os = "macos")]
impl Drop for XcapSource {
    fn drop(&mut self) {
        // 必须先停止并释放 VideoRecorder（此时 drainer 仍在消费 rx，避免 SCStream 回调卡死在 sync_channel(0)），
        // 然后再通知 drainer 退出并 join。
        if let Some(recorder) = self.recorder.take() {
            let _ = recorder.stop();
            drop(recorder);
        }
        self.stop_flag.store(true, Ordering::Release);
        let (_, cvar) = &*self.mailbox;
        cvar.notify_all();
        if let Some(handle) = self.drainer.take() {
            let _ = handle.join();
        }
    }
}

impl FrameSource for XcapSource {
    fn display(&self) -> &DisplayInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<RawFrame> {
        #[cfg(target_os = "macos")]
        {
            let is_first = self.last_seq == 0;
            let wait = if is_first {
                Duration::from_secs(2)
            } else {
                self.frame_budget
            };
            let deadline = Instant::now() + wait;
            let (lock, cvar) = &*self.mailbox;
            let mut guard = lock
                .lock()
                .map_err(|_| anyhow::anyhow!("ScreenCaptureKit 帧邮箱锁异常"))?;

            while guard.seq == self.last_seq && !guard.closed {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next_guard, timeout) = cvar
                    .wait_timeout(guard, deadline - now)
                    .map_err(|_| anyhow::anyhow!("ScreenCaptureKit 条件变量等待异常"))?;
                guard = next_guard;
                if timeout.timed_out() {
                    break;
                }
            }

            if let Some(frame) = guard.latest.take() {
                self.last_seq = guard.seq;
                drop(guard);

                self.last_width = frame.width;
                self.last_height = frame.height;
                let signature = frame_signature(&frame.raw);
                let unchanged = !is_first && signature == self.last_signature;
                self.last_signature = signature;

                return Ok(RawFrame {
                    width: frame.width,
                    height: frame.height,
                    rgba: frame.raw,
                    pts_ms: self.started.elapsed().as_millis() as u64,
                    unchanged,
                });
            }

            if guard.closed {
                anyhow::bail!("ScreenCaptureKit 录屏流已中断");
            }

            if is_first {
                let _ = request_screen_capture_permission();
                anyhow::bail!(
                    "等待 ScreenCaptureKit 首帧超时，请确认已在「系统设置 → 隐私与安全性 → 录屏与系统录音」中授权 NearDesk 并重启应用"
                );
            }

            Ok(RawFrame::unchanged(
                self.last_width,
                self.last_height,
                self.started.elapsed().as_millis() as u64,
            ))
        }

        #[cfg(not(target_os = "macos"))]
        {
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

    #[test]
    fn raw_frame_unchanged_has_empty_buffer() {
        let frame = RawFrame::unchanged(1600, 900, 123);
        assert!(frame.unchanged);
        assert!(frame.rgba.is_empty());
        assert_eq!((frame.width, frame.height, frame.pts_ms), (1600, 900, 123));
    }

    #[test]
    fn capture_options_default_matches_expected_defaults() {
        let opts = CaptureOptions::default();
        assert_eq!(opts.display_id, None);
        assert_eq!(opts.fps, 60);
        assert_eq!(opts.max_width, 2560);
    }
}
