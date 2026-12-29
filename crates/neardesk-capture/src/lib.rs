//! 屏幕采集层。
//!
//! 抽象出 [`FrameSource`]，上层（net / core）只认这一层，
//! 因此集成测试可以用 [`MockFrameSource`] 在没有任何录屏权限的机器上跑通整条推流管线。
//! 真实实现基于 `xcap`：macOS 走 ScreenCaptureKit（`SCStream`），Windows 优先走 DXGI 流式录制并在不可用时回落 `capture_image()`。

use anyhow::{Context, Result};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::time::Duration;
use std::time::Instant;

#[cfg(target_os = "windows")]
mod dxgi_windows;
mod hdr;
#[cfg(target_os = "macos")]
mod sck_macos;
#[cfg(target_os = "macos")]
pub use sck_macos::MacPixelBuffer;
#[cfg(target_os = "windows")]
mod service_capture_windows;
#[cfg(target_os = "windows")]
mod wgc_windows;

#[cfg(feature = "test-util")]
mod mock;
#[cfg(feature = "test-util")]
pub use mock::{MockAudioSource, MockFrameSource};

mod audio;
pub use audio::{
    f32_to_i16, is_silent_s16le, mix_interleaved_f32_to_stereo_s16le,
    mix_interleaved_i16_to_stereo_s16le, mix_planar_f32_to_stereo_s16le,
    restore_host_audio_if_muted, unmute_host_audio, AudioChunk, AudioFormatInfo, AudioSource,
    HostAudioMuteGuard, SystemAudioSource,
};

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

/// 查询当前系统鼠标光标是否可见（用于 3D 游戏视角锁定与设置/背包菜单界面自动切换指针）。
///
/// - Windows：检查 `GetCursorInfo` 的 `CURSOR_SHOWING` 与有效 `hCursor`，并排除被游戏锁定到极小区域（`<= 4×4`）的中心锁屏框。
/// - macOS：查询 `CGCursorIsVisible()`。
/// - 其他平台返回 `None`。
pub fn is_system_cursor_visible() -> Option<bool> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetClipCursor, GetCursorInfo, CURSORINFO, CURSOR_SHOWING,
        };

        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetCursorInfo(&mut ci) }.is_err() {
            return None;
        }
        let showing = (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
        if !showing {
            return Some(false);
        }
        let mut clip = RECT::default();
        if unsafe { GetClipCursor(&mut clip) }.is_ok() {
            let clip_w = clip.right - clip.left;
            let clip_h = clip.bottom - clip.top;
            if clip_w > 0 && clip_h > 0 && clip_w <= 4 && clip_h <= 4 {
                return Some(false);
            }
        }
        Some(true)
    }

    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGCursorIsVisible() -> i32;
        }
        Some(unsafe { CGCursorIsVisible() != 0 })
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        None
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

/// 原始帧像素格式（RGBA8 / BGRA8 / NV12 紧致排列）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PixelFormat {
    #[default]
    Rgba,
    Bgra,
    Nv12,
}

/// 根据宽高与像素格式计算原始缓冲区所需最少字节数。
pub fn expected_frame_bytes(width: u32, height: u32, format: PixelFormat) -> Option<usize> {
    let pixels = (width as usize).checked_mul(height as usize)?;
    match format {
        PixelFormat::Rgba | PixelFormat::Bgra => pixels.checked_mul(4),
        PixelFormat::Nv12 => pixels.checked_mul(3)?.checked_div(2),
    }
}

/// 按 `max_width` 等比缩放并向下对齐到偶数尺寸（至少 2×2），用于 GPU 下采样与 NV12/H.264。
pub fn scaled_capture_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (2, 2);
    }
    let cap_w = max_width.max(320);
    let (raw_w, raw_h) = if width <= cap_w {
        (width, height)
    } else {
        let scaled_h = ((u64::from(height) * u64::from(cap_w)) as f64 / f64::from(width)).round() as u32;
        (cap_w, scaled_h)
    };
    ((raw_w & !1).max(2), (raw_h & !1).max(2))
}

/// 一帧原始画面，RGBA8/BGRA8 或 NV12 紧密排列（无行对齐填充）。
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub pixel_format: PixelFormat,
    /// macOS ScreenCaptureKit 零拷贝 IOSurface 像素缓冲；存在时 `rgba` 为空，
    /// 下游 VideoToolbox 直接在 GPU/IOSurface 侧硬转编码，仅在软件 JPEG/FFmpeg 兜底时按需读回。
    #[cfg(target_os = "macos")]
    pub native_buffer: Option<MacPixelBuffer>,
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
            pixel_format: PixelFormat::Rgba,
            #[cfg(target_os = "macos")]
            native_buffer: None,
            pts_ms,
            unchanged: false,
        }
    }

    pub fn new_bgra(width: u32, height: u32, bgra: Vec<u8>, pts_ms: u64) -> Self {
        Self {
            width,
            height,
            rgba: bgra,
            pixel_format: PixelFormat::Bgra,
            #[cfg(target_os = "macos")]
            native_buffer: None,
            pts_ms,
            unchanged: false,
        }
    }

    pub fn new_nv12(width: u32, height: u32, nv12: Vec<u8>, pts_ms: u64) -> Self {
        Self {
            width,
            height,
            rgba: nv12,
            pixel_format: PixelFormat::Nv12,
            #[cfg(target_os = "macos")]
            native_buffer: None,
            pts_ms,
            unchanged: false,
        }
    }

    #[cfg(target_os = "macos")]
    pub fn new_mac_pixel_buffer(
        width: u32,
        height: u32,
        buffer: MacPixelBuffer,
        pts_ms: u64,
    ) -> Self {
        Self {
            width,
            height,
            rgba: Vec::new(),
            pixel_format: PixelFormat::Bgra,
            native_buffer: Some(buffer),
            pts_ms,
            unchanged: false,
        }
    }

    pub fn unchanged(width: u32, height: u32, pts_ms: u64) -> Self {
        Self {
            width,
            height,
            rgba: Vec::new(),
            pixel_format: PixelFormat::Rgba,
            #[cfg(target_os = "macos")]
            native_buffer: None,
            pts_ms,
            unchanged: true,
        }
    }

    /// 本帧是否携带真实图像数据（CPU 像素缓冲或零拷贝原生 GPU/IOSurface 缓冲）。
    pub fn has_pixels(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            !self.rgba.is_empty() || self.native_buffer.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            !self.rgba.is_empty()
        }
    }

    /// 获取 CPU 可读像素切片：常规帧直接返回 `&self.rgba`；若仅携带 macOS 零拷贝 IOSurface，
    /// 则按需读回 BGRA 到调用方复用的 `scratch`（仅软件 JPEG / FFmpeg 兜底编码器会走此路径）。
    pub fn resolve_pixels<'a>(&'a self, scratch: &'a mut Vec<u8>) -> Result<&'a [u8]> {
        if !self.rgba.is_empty() {
            return Ok(&self.rgba);
        }
        #[cfg(target_os = "macos")]
        if let Some(ref native) = self.native_buffer {
            native.copy_bgra_into(scratch)?;
            return Ok(scratch.as_slice());
        }
        let _ = scratch;
        Ok(&self.rgba)
    }

    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }
}

/// 采集源。所有实现都必须能跨线程移动，因为采集跑在独立的阻塞线程上。
pub trait FrameSource: Send {
    fn display(&self) -> &DisplayInfo;
    fn next_frame(&mut self) -> Result<RawFrame>;

    /// 采集源内部是否已自控帧率节拍（如 DXGI / ScreenCaptureKit 流式采集）。
    ///
    /// 返回 `true` 时，上层采集循环不再补 `sleep`，防止 144Hz 交替产生的 13.89ms 快帧被二次睡慢。
    /// 默认返回 `false`（适用于 `MockFrameSource` 及轮询采集源）。
    fn is_self_paced(&self) -> bool {
        false
    }

    /// 归还已消费完毕的 [`RawFrame`]，供底层流式采集器（如 Windows DXGI / WGC）复用其 CPU 像素缓冲，
    /// 避免 4K 画面每秒 60 次分配与释放大块内存造成缺页与 TLB 抖动。默认空实现。
    fn recycle_frame(&mut self, _frame: RawFrame) {}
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

fn pick_display_index(displays: &[DisplayInfo], display_id: Option<u32>) -> Option<usize> {
    if displays.is_empty() {
        return None;
    }
    if let Some(wanted) = display_id {
        if let Some(idx) = displays.iter().position(|d| d.id == wanted) {
            return Some(idx);
        }
    }
    displays
        .iter()
        .position(|d| d.is_primary)
        .or(Some(0))
}

fn select_monitor(display_id: Option<u32>) -> Result<(xcap::Monitor, DisplayInfo)> {
    let monitors = xcap::Monitor::all().context("枚举显示器失败，请检查录屏权限")?;
    if monitors.is_empty() {
        anyhow::bail!("没有检测到任何显示器");
    }

    let mut pairs = Vec::with_capacity(monitors.len());
    let mut infos = Vec::with_capacity(monitors.len());
    for monitor in monitors {
        let info = describe(&monitor)?;
        infos.push(info.clone());
        pairs.push((monitor, info));
    }

    let idx = pick_display_index(&infos, display_id).context("没有找到可用的显示器")?;
    Ok(pairs.swap_remove(idx))
}

#[cfg(target_os = "windows")]
enum WindowsStream {
    Dxgi(dxgi_windows::DxgiRecorder),
    Wgc(wgc_windows::WgcRecorder),
}

#[cfg(target_os = "windows")]
impl WindowsStream {
    fn wait_next(&self, last_seq: u64, wait: Duration) -> Result<dxgi_windows::DxgiWaitResult> {
        match self {
            WindowsStream::Dxgi(rec) => rec.wait_next(last_seq, wait),
            WindowsStream::Wgc(rec) => rec.wait_next(last_seq, wait),
        }
    }

    fn recycle_buffer(&self, buf: Vec<u8>) {
        match self {
            WindowsStream::Dxgi(rec) => rec.recycle_buffer(buf),
            WindowsStream::Wgc(rec) => rec.recycle_buffer(buf),
        }
    }

    fn is_dxgi(&self) -> bool {
        matches!(self, WindowsStream::Dxgi(_))
    }
}

#[cfg(any(target_os = "windows", test))]
fn is_secure_desktop_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case("winlogon")
        || trimmed.eq_ignore_ascii_case("screen-saver")
        || trimmed.eq_ignore_ascii_case("disconnect")
}

/// 判断当前交互输入桌面是否为可由普通/管理员桌面进程采集的常规桌面（非 UAC `Winlogon` / 锁屏）。
///
/// Windows 切入 UAC 或锁屏安全桌面时，`OpenInputDesktop` 会返回 `NULL (ERROR_ACCESS_DENIED)`，
/// 或在特权上下文下返回名称为 `"Winlogon"` / `"Screen-saver"` 的桌面句柄。
#[cfg(target_os = "windows")]
fn is_input_desktop_accessible() -> bool {
    use std::ffi::c_void;

    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    extern "system" {
        fn OpenInputDesktop(
            dw_flags: u32,
            f_inherit: i32,
            dw_desired_access: u32,
        ) -> *mut c_void;
        fn GetUserObjectInformationW(
            h_obj: *mut c_void,
            n_index: i32,
            pv_info: *mut c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
    }

    unsafe {
        let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desk.is_null() {
            return false;
        }
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            desk,
            UOI_NAME,
            buf.as_mut_ptr().cast::<c_void>(),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            &mut needed,
        );
        let _ = CloseDesktop(desk);
        if ok == 0 {
            return true;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let name = String::from_utf16_lossy(&buf[..len]);
        !is_secure_desktop_name(&name)
    }
}

#[cfg(any(target_os = "windows", test))]
fn stream_restart_retry_interval(failures: u32, post_secure_grace: bool) -> Duration {
    if post_secure_grace {
        return Duration::from_millis(120);
    }
    match failures {
        0 => Duration::from_millis(500),
        1 => Duration::from_secs(1),
        _ => Duration::from_secs(2),
    }
}

#[cfg(target_os = "windows")]
fn start_dxgi_only(info: &DisplayInfo, fps: u32, max_width: u32) -> Option<WindowsStream> {
    match dxgi_windows::DxgiRecorder::start(info, fps, max_width) {
        Ok(rec) => Some(WindowsStream::Dxgi(rec)),
        Err(err) => {
            tracing::debug!(
                display_id = info.id,
                display_name = %info.name,
                error = %err,
                "安全桌面恢复窗口内 DXGI 暂未就绪，稍后重试"
            );
            None
        }
    }
}

#[cfg(target_os = "windows")]
fn start_windows_stream(
    info: &DisplayInfo,
    fps: u32,
    max_width: u32,
    prefer_dxgi: bool,
) -> Option<WindowsStream> {
    if prefer_dxgi {
        match dxgi_windows::DxgiRecorder::start(info, fps, max_width) {
            Ok(rec) => return Some(WindowsStream::Dxgi(rec)),
            Err(err) => {
                tracing::warn!(
                    display_id = info.id,
                    display_name = %info.name,
                    error = %err,
                    "DXGI 采集初始化失败，立即尝试切换 WGC (Windows Graphics Capture) 60fps GPU 采集"
                );
            }
        }
    }
    match wgc_windows::WgcRecorder::start(info, fps, max_width) {
        Ok(rec) => Some(WindowsStream::Wgc(rec)),
        Err(err) => {
            tracing::warn!(
                display_id = info.id,
                display_name = %info.name,
                error = %err,
                "WGC 采集初始化失败，将回退到该显示器的轮询抓图"
            );
            None
        }
    }
}

/// 计算自控节拍流式采集源（DXGI / WGC / ScreenCaptureKit）的 Condvar 等待超时。
///
/// - 活跃推流期（距上一真实帧 <= 120ms）：以 `last_real_frame_at + active_grace` 为绝对截止时刻，
///   其中 `active_grace = (frame_budget * 2).clamp(28ms, 60ms)`（60fps 下约 33.3ms）。
///   这既能完整覆盖 144Hz 显示器 60fps 下的 3-VSync 间隔（20.83ms）与轻微编码/渲染抖动、
///   避免误判静止注入 `RawFrame::unchanged` 触发冗余 `needs_flush()`，又锚定在真实帧到达时刻，
///   不因编码耗时叠长相对超时而推迟静止尾帧的及时刷出。
/// - 若编码耗时本身已超过 `active_grace`，保留至少 `(frame_budget / 2).max(8ms)` 的尾窗以接住下一 VSync。
/// - 静止态（> 120ms 无新帧）：回落到 `frame_budget`，保持重配、退出与关键帧请求响应灵敏。
#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn self_paced_wait_timeout(
    now: Instant,
    last_real_frame_at: Option<Instant>,
    frame_budget: Duration,
) -> Duration {
    const ACTIVE_WINDOW: Duration = Duration::from_millis(120);
    let active_grace = frame_budget
        .saturating_mul(2)
        .clamp(Duration::from_millis(28), Duration::from_millis(60));
    let min_tail = (frame_budget / 2).max(Duration::from_millis(8));
    match last_real_frame_at {
        Some(last_at) => {
            let elapsed = now.saturating_duration_since(last_at);
            if elapsed <= ACTIVE_WINDOW {
                active_grace.saturating_sub(elapsed).max(min_tail)
            } else {
                frame_budget
            }
        }
        None => frame_budget,
    }
}

/// 基于 `xcap` / 原生系统采集 API 的真实采集源。
///
/// - macOS：原生 ScreenCaptureKit（`SCStream`，强制 sRGB 输出）流式采集；
/// - Windows：优先 DXGI Desktop Duplication 流式采集（支持 HDR FP16 色调映射 + NV12 缩放），
///   DXGI 不可用或因独占全屏中断时立刻切换至 WGC（Windows Graphics Capture）60fps GPU 流式采集，
///   仅在两者均不可用（如 UAC 安全桌面）时回落到轮询抓图/占位帧；
/// - Linux：轮询 `Monitor::capture_image()`。
#[cfg(target_os = "macos")]
pub struct XcapSource {
    info: DisplayInfo,
    started: Instant,
    last_seq: u64,
    last_width: u32,
    last_height: u32,
    last_real_frame_at: Option<Instant>,
    frame_budget: Duration,
    stream: sck_macos::SckVideoRecorder,
}

#[cfg(target_os = "windows")]
pub struct XcapSource {
    monitor: xcap::Monitor,
    display_id: Option<u32>,
    info: DisplayInfo,
    fps: u32,
    max_width: u32,
    started: Instant,
    last_seq: u64,
    last_real_frame_at: Option<Instant>,
    stream_started_at: Option<Instant>,
    stream_delivered_frame: bool,
    post_restart_fallback_sent: bool,
    last_desktop_check: Instant,
    was_on_secure_desktop: bool,
    post_secure_dxgi_until: Option<Instant>,
    last_stream_retry: Option<Instant>,
    stream_retry_failures: u32,
    last_poll_at: Option<Instant>,
    frame_budget: Duration,
    stream: Option<WindowsStream>,
    service_capture: service_capture_windows::ServiceCaptureClient,
    state: CaptureFallbackState,
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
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
        let (_monitor, info) = select_monitor(opts.display_id)?;

        #[cfg(target_os = "macos")]
        {
            if !has_screen_capture_permission() {
                let _ = request_screen_capture_permission();
            }

            let fps = opts.fps.clamp(1, 60);
            let stream =
                sck_macos::SckVideoRecorder::start(&info, fps, opts.max_width).map_err(|err| {
                    let _ = request_screen_capture_permission();
                    anyhow::anyhow!(
                        "{err}。请在「系统设置 → 隐私与安全性 → 录屏与系统录音」中勾选 NearDesk 并重启应用"
                    )
                })?;

            let frame_budget = Duration::from_micros(1_000_000 / u64::from(fps))
                .clamp(Duration::from_millis(8), Duration::from_millis(50));

            Ok(Self {
                info,
                started: Instant::now(),
                last_seq: 0,
                last_width: 0,
                last_height: 0,
                last_real_frame_at: None,
                frame_budget,
                stream,
            })
        }

        #[cfg(target_os = "windows")]
        {
            let monitor = _monitor;
            let fps = opts.fps.clamp(1, 60);
            let max_width = opts.max_width;
            let now = Instant::now();
            let accessible = is_input_desktop_accessible();
            // 安全桌面（UAC / 锁屏）期间绝不启动 DXGI 或 WGC：WGC 在安全桌面切换期间可能成功启动
            // 但永久输出黑屏且不触发 Closed 事件；直接走 SYSTEM 安全桌面抓屏，等切回常规桌面再重建 DXGI。
            let stream = if accessible {
                start_windows_stream(&info, fps, max_width, true)
            } else {
                tracing::info!("初始化时当前位于安全桌面（UAC/锁屏），暂不启动 DXGI/WGC 流");
                None
            };
            let frame_budget = Duration::from_micros(1_000_000 / u64::from(fps))
                .clamp(Duration::from_millis(8), Duration::from_millis(50));

            Ok(Self {
                monitor,
                display_id: opts.display_id,
                info,
                fps,
                max_width,
                started: now,
                last_seq: 0,
                last_real_frame_at: None,
                stream_started_at: stream.as_ref().map(|_| now),
                stream_delivered_frame: false,
                post_restart_fallback_sent: false,
                last_desktop_check: now,
                was_on_secure_desktop: !accessible,
                post_secure_dxgi_until: None,
                last_stream_retry: Some(now),
                stream_retry_failures: 0,
                last_poll_at: None,
                frame_budget,
                stream,
                service_capture: service_capture_windows::ServiceCaptureClient::new(),
                state: CaptureFallbackState::new(max_width),
            })
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (opts.fps, opts.max_width);
            Ok(Self {
                monitor: _monitor,
                info,
                started: Instant::now(),
                last_signature: 0,
            })
        }
    }

    pub fn info(&self) -> &DisplayInfo {
        &self.info
    }

    #[cfg(target_os = "windows")]
    fn drop_active_stream(&mut self) {
        self.stream = None;
        self.last_seq = 0;
        self.last_real_frame_at = None;
        self.stream_started_at = None;
        self.stream_delivered_frame = false;
        self.post_restart_fallback_sent = false;
        self.state.on_stream_closed();
    }

    #[cfg(target_os = "windows")]
    fn enter_secure_desktop(&mut self) {
        if self.stream.is_some() || !self.was_on_secure_desktop {
            tracing::info!(
                had_stream = self.stream.is_some(),
                "检测到 Windows 安全桌面（UAC/锁屏），释放 DXGI/WGC 流并切入安全桌面抓屏"
            );
        }
        self.drop_active_stream();
        self.stream_retry_failures = 0;
        self.was_on_secure_desktop = true;
        self.post_secure_dxgi_until = None;
    }

    /// 检查当前是否处于 UAC / 锁屏安全桌面。
    ///
    /// 返回 `true` 表示当前处于安全桌面（已自动释放活动 DXGI/WGC 流，防止 WGC 跨桌面切换后永久黑屏）；
    /// 当检测到从安全桌面切回常规桌面时，会清除退避并开启 1.5s 仅尝试 DXGI 的快速恢复窗口。
    #[cfg(target_os = "windows")]
    fn check_secure_desktop(&mut self, force: bool) -> bool {
        const DESKTOP_CHECK_INTERVAL: Duration = Duration::from_millis(80);
        if !force && self.last_desktop_check.elapsed() < DESKTOP_CHECK_INTERVAL {
            return self.was_on_secure_desktop;
        }
        self.last_desktop_check = Instant::now();
        if !is_input_desktop_accessible() {
            self.enter_secure_desktop();
            return true;
        }
        if self.was_on_secure_desktop {
            tracing::info!("Windows 安全桌面（UAC/锁屏）已退出，立即触发 DXGI 快速恢复");
            self.was_on_secure_desktop = false;
            self.stream_retry_failures = 0;
            self.last_stream_retry = None;
            // 刚切回 Default 桌面后约 50~200ms 内 DWM 正在移交输出；此窗口内只重试 DXGI，
            // 避免误切入 WGC 导致卡死黑屏或丢失 HDR 色调映射。
            self.post_secure_dxgi_until = Some(Instant::now() + Duration::from_millis(1500));
        }
        false
    }

    #[cfg(target_os = "windows")]
    fn attach_stream(&mut self, stream: WindowsStream) {
        self.service_capture.disconnect();
        self.stream = Some(stream);
        self.last_seq = 0;
        self.last_real_frame_at = None;
        self.stream_started_at = Some(Instant::now());
        self.stream_delivered_frame = false;
        self.post_restart_fallback_sent = false;
        self.stream_retry_failures = 0;
        self.post_secure_dxgi_until = None;
        self.last_poll_at = None;
        self.state.on_stream_closed();
    }

    #[cfg(target_os = "windows")]
    fn try_restart_stream(&mut self) {
        if self.check_secure_desktop(true) {
            return;
        }

        let post_secure_grace = self
            .post_secure_dxgi_until
            .is_some_and(|until| Instant::now() < until);
        let retry_interval =
            stream_restart_retry_interval(self.stream_retry_failures, post_secure_grace);
        if self
            .last_stream_retry
            .is_some_and(|prev| prev.elapsed() < retry_interval)
        {
            return;
        }
        self.last_stream_retry = Some(Instant::now());

        let try_start = |info: &DisplayInfo, fps: u32, max_width: u32| {
            if post_secure_grace {
                start_dxgi_only(info, fps, max_width)
            } else {
                start_windows_stream(info, fps, max_width, true)
            }
        };

        let restarted = match try_start(&self.info, self.fps, self.max_width) {
            Some(stream) => Some(stream),
            None => {
                if let Ok((monitor, info)) = select_monitor(self.display_id) {
                    self.monitor = monitor;
                    self.info = info;
                    try_start(&self.info, self.fps, self.max_width)
                } else {
                    None
                }
            }
        };

        if let Some(stream) = restarted {
            self.attach_stream(stream);
        } else {
            self.stream_retry_failures = self.stream_retry_failures.saturating_add(1);
        }
    }

    #[cfg(target_os = "windows")]
    fn capture_polling(&mut self) -> Result<RawFrame> {
        let min_poll_interval = self.frame_budget.max(Duration::from_millis(20));
        if let Some(prev) = self.last_poll_at {
            let elapsed = prev.elapsed();
            if elapsed < min_poll_interval {
                std::thread::sleep(min_poll_interval - elapsed);
            }
        }
        self.last_poll_at = Some(Instant::now());

        if let Ok((out_w, out_h, pixels)) =
            self.service_capture.capture_frame(&self.info, self.max_width)
        {
            return Ok(self.state.on_polling_frame_with_format(
                out_w,
                out_h,
                pixels,
                PixelFormat::Bgra,
                self.started.elapsed().as_millis() as u64,
            ));
        }

        match self.monitor.capture_image() {
            Ok(image) => Ok(self.state.on_polling_frame(
                image.width(),
                image.height(),
                image.into_raw(),
                self.started.elapsed().as_millis() as u64,
            )),
            Err(_) => {
                // UAC / 锁屏等安全桌面会暂时拒绝普通进程读取屏幕，睡眠节流并保活占位/静止帧。
                std::thread::sleep(Duration::from_millis(80));
                Ok(self.state.on_capture_unavailable(
                    self.info.width,
                    self.info.height,
                    self.started.elapsed().as_millis() as u64,
                ))
            }
        }
    }
}

impl FrameSource for XcapSource {
    fn display(&self) -> &DisplayInfo {
        &self.info
    }

    fn is_self_paced(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            true
        }
        #[cfg(target_os = "windows")]
        {
            self.stream.is_some()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            false
        }
    }

    fn recycle_frame(&mut self, frame: RawFrame) {
        #[cfg(target_os = "windows")]
        if !frame.rgba.is_empty() {
            if let Some(stream) = self.stream.as_ref() {
                stream.recycle_buffer(frame.rgba);
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = frame;
    }

    fn next_frame(&mut self) -> Result<RawFrame> {
        #[cfg(target_os = "macos")]
        {
            let is_first = self.last_seq == 0;
            let wait = if is_first {
                Duration::from_secs(2)
            } else {
                self_paced_wait_timeout(Instant::now(), self.last_real_frame_at, self.frame_budget)
            };

            match self.stream.wait_next(self.last_seq, wait)? {
                sck_macos::SckWaitResult::Frame { frame, seq } => {
                    self.last_seq = seq;
                    self.last_width = frame.width;
                    self.last_height = frame.height;
                    self.last_real_frame_at = Some(Instant::now());
                    // ScreenCaptureKit 已在硬件侧输出 sRGB 32BGRA IOSurface；零拷贝传递给 VideoToolbox。
                    Ok(RawFrame::new_mac_pixel_buffer(
                        frame.width,
                        frame.height,
                        frame.pixel_buffer,
                        self.started.elapsed().as_millis() as u64,
                    ))
                }
                sck_macos::SckWaitResult::Closed => {
                    anyhow::bail!("ScreenCaptureKit 录屏流已中断");
                }
                sck_macos::SckWaitResult::Timeout => {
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
            }
        }

        #[cfg(target_os = "windows")]
        {
            if self.check_secure_desktop(false) {
                return self.capture_polling();
            }

            if self.stream.is_none() {
                self.try_restart_stream();
            }

            if let Some(stream) = self.stream.as_ref() {
                let wait = if !self.state.has_first_frame() {
                    Duration::from_millis(500)
                } else if !self.stream_delivered_frame {
                    Duration::from_millis(80)
                } else {
                    self_paced_wait_timeout(
                        Instant::now(),
                        self.last_real_frame_at,
                        self.frame_budget,
                    )
                };

                match stream.wait_next(self.last_seq, wait) {
                    Ok(dxgi_windows::DxgiWaitResult::Frame { frame, seq }) => {
                        self.last_seq = seq;
                        self.last_real_frame_at = Some(Instant::now());
                        if !self.stream_delivered_frame {
                            self.stream_delivered_frame = true;
                            if self.post_restart_fallback_sent {
                                self.post_restart_fallback_sent = false;
                                self.service_capture.disconnect();
                            }
                        }
                        // DXGI / WGC 已在 GPU 侧完成缩放与 NV12 打包，直接透传给编码器零拷贝写入。
                        return Ok(self.state.on_stream_frame_with_format(
                            frame.width,
                            frame.height,
                            frame.data,
                            frame.pixel_format,
                            self.started.elapsed().as_millis() as u64,
                        ));
                    }
                    Ok(dxgi_windows::DxgiWaitResult::Closed) | Err(_) => {
                        let was_dxgi = stream.is_dxgi();
                        self.drop_active_stream();

                        // 立即确认是否为 UAC / 锁屏安全桌面：安全桌面期间绝不启动 WGC，
                        // 直接走 SYSTEM 安全桌面抓屏，否则 WGC 会卡死在黑屏且退出 UAC 后永不恢复。
                        if self.check_secure_desktop(true) {
                            return self.capture_polling();
                        }

                        self.last_stream_retry = Some(Instant::now());

                        // 仅在常规桌面下 DXGI 原地重试失败（如独占全屏游戏 / MPO 切换）时切入 WGC。
                        if was_dxgi {
                            if let Some(wgc_stream) =
                                start_windows_stream(&self.info, self.fps, self.max_width, false)
                            {
                                self.attach_stream(wgc_stream);
                                if let Some(active) = self.stream.as_ref() {
                                    if let Ok(dxgi_windows::DxgiWaitResult::Frame { frame, seq }) =
                                        active.wait_next(0, Duration::from_millis(120))
                                    {
                                        self.last_seq = seq;
                                        self.last_real_frame_at = Some(Instant::now());
                                        self.stream_delivered_frame = true;
                                        return Ok(self.state.on_stream_frame_with_format(
                                            frame.width,
                                            frame.height,
                                            frame.data,
                                            frame.pixel_format,
                                            self.started.elapsed().as_millis() as u64,
                                        ));
                                    }
                                }
                                if self.state.has_first_frame() {
                                    return Ok(RawFrame::unchanged(
                                        self.state.last_width().max(self.info.width),
                                        self.state.last_height().max(self.info.height),
                                        self.started.elapsed().as_millis() as u64,
                                    ));
                                }
                            }
                        }

                        return self.capture_polling();
                    }
                    Ok(dxgi_windows::DxgiWaitResult::Timeout) => {
                        let is_dxgi = stream.is_dxgi();
                        if self.check_secure_desktop(true) {
                            return self.capture_polling();
                        }
                        if !is_dxgi
                            && !self.stream_delivered_frame
                            && self
                                .stream_started_at
                                .is_some_and(|at| at.elapsed() >= Duration::from_millis(1500))
                        {
                            tracing::warn!(
                                "WGC 采集启动后 1.5s 未产出任何有效帧，释放异常流并尝试恢复 DXGI"
                            );
                            self.drop_active_stream();
                            self.stream_retry_failures = 0;
                            self.last_stream_retry = None;
                            return self.capture_polling();
                        }
                        if !self.state.has_first_frame() {
                            // 刚连接时若桌面完全静止，流式采集可能尚未产生脏帧，先用单帧抓图吐出首帧。
                            return self.capture_polling();
                        }
                        if !self.stream_delivered_frame
                            && !self.post_restart_fallback_sent
                            && self
                                .stream_started_at
                                .is_some_and(|at| at.elapsed() >= Duration::from_millis(300))
                        {
                            // UAC 退出后重建 DXGI 但桌面完全静止时，DWM 可能暂不提交新帧；
                            // 补抓一帧真实画面覆盖旧 UAC 画面，同时保留 DXGI 流等待下一次桌面更新。
                            self.post_restart_fallback_sent = true;
                            return self.capture_polling();
                        }
                        return Ok(RawFrame::unchanged(
                            self.state.last_width().max(self.info.width),
                            self.state.last_height().max(self.info.height),
                            self.started.elapsed().as_millis() as u64,
                        ));
                    }
                }
            }

            self.capture_polling()
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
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
                pixel_format: PixelFormat::Rgba,
                #[cfg(target_os = "macos")]
                native_buffer: None,
                pts_ms: self.started.elapsed().as_millis() as u64,
                unchanged,
            })
        }
    }
}

/// 为安全桌面（如 Windows UAC / 锁屏）等暂时无法读取像素的场景生成深色占位帧。
///
/// 尺寸等比缩放到 `max_width` 内并向下取偶数（至少 16×16），确保 H.264 / JPEG 编码器均可直接接收。
pub fn secure_desktop_placeholder(
    display_width: u32,
    display_height: u32,
    max_width: u32,
    pts_ms: u64,
) -> RawFrame {
    let src_w = display_width.max(16);
    let src_h = display_height.max(16);
    let cap_w = max_width.max(320);

    let (raw_w, raw_h) = if src_w > cap_w {
        let scaled_h = ((u64::from(src_h) * u64::from(cap_w)) / u64::from(src_w)) as u32;
        (cap_w, scaled_h.max(16))
    } else {
        (src_w, src_h)
    };

    let width = (raw_w & !1).max(16);
    let height = (raw_h & !1).max(16);
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    for pixel in rgba.chunks_exact_mut(4) {
        pixel[0] = 18;
        pixel[1] = 22;
        pixel[2] = 30;
        pixel[3] = 255;
    }
    RawFrame::new(width, height, rgba, pts_ms)
}

/// 跨平台的采集降级与安全桌面恢复状态机（供 Windows 采集源与单元测试共用）。
#[derive(Debug, Clone)]
pub struct CaptureFallbackState {
    max_width: u32,
    last_signature: Option<u64>,
    last_width: u32,
    last_height: u32,
    has_first_frame: bool,
    capture_blocked: bool,
}

impl CaptureFallbackState {
    pub fn new(max_width: u32) -> Self {
        Self {
            max_width,
            last_signature: None,
            last_width: 0,
            last_height: 0,
            has_first_frame: false,
            capture_blocked: false,
        }
    }

    pub fn has_first_frame(&self) -> bool {
        self.has_first_frame
    }

    pub fn last_width(&self) -> u32 {
        self.last_width
    }

    pub fn last_height(&self) -> u32 {
        self.last_height
    }

    pub fn is_blocked(&self) -> bool {
        self.capture_blocked
    }

    pub fn on_stream_frame(
        &mut self,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        pts_ms: u64,
    ) -> RawFrame {
        self.on_stream_frame_with_format(width, height, rgba, PixelFormat::Rgba, pts_ms)
    }

    pub fn on_stream_frame_with_format(
        &mut self,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        pixel_format: PixelFormat,
        pts_ms: u64,
    ) -> RawFrame {
        self.has_first_frame = true;
        self.capture_blocked = false;
        self.last_width = width;
        self.last_height = height;
        self.last_signature = None;
        match pixel_format {
            PixelFormat::Rgba => RawFrame::new(width, height, pixels, pts_ms),
            PixelFormat::Bgra => RawFrame::new_bgra(width, height, pixels, pts_ms),
            PixelFormat::Nv12 => RawFrame::new_nv12(width, height, pixels, pts_ms),
        }
    }

    pub fn on_stream_closed(&mut self) {
        self.last_signature = None;
    }

    pub fn on_polling_frame(
        &mut self,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        pts_ms: u64,
    ) -> RawFrame {
        self.on_polling_frame_with_format(width, height, rgba, PixelFormat::Rgba, pts_ms)
    }

    pub fn on_polling_frame_with_format(
        &mut self,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        pixel_format: PixelFormat,
        pts_ms: u64,
    ) -> RawFrame {
        let sig = frame_signature(&pixels);
        let unchanged =
            self.has_first_frame && !self.capture_blocked && self.last_signature == Some(sig);
        self.capture_blocked = false;
        self.last_signature = Some(sig);
        self.last_width = width;
        self.last_height = height;
        self.has_first_frame = true;
        if unchanged {
            RawFrame::unchanged(width, height, pts_ms)
        } else {
            match pixel_format {
                PixelFormat::Rgba => RawFrame::new(width, height, pixels, pts_ms),
                PixelFormat::Bgra => RawFrame::new_bgra(width, height, pixels, pts_ms),
                PixelFormat::Nv12 => RawFrame::new_nv12(width, height, pixels, pts_ms),
            }
        }
    }

    pub fn on_capture_unavailable(
        &mut self,
        display_width: u32,
        display_height: u32,
        pts_ms: u64,
    ) -> RawFrame {
        self.capture_blocked = true;
        self.last_signature = None;
        if self.has_first_frame {
            RawFrame::unchanged(
                self.last_width.max(display_width),
                self.last_height.max(display_height),
                pts_ms,
            )
        } else {
            let frame = secure_desktop_placeholder(display_width, display_height, self.max_width, pts_ms);
            self.has_first_frame = true;
            self.last_width = frame.width;
            self.last_height = frame.height;
            frame
        }
    }
}

/// 计算整帧抽样指纹，用来判断「这一帧和上一帧是否一样」。
///
/// 每 64 字节（16 像素）采样 8 字节做乘加混合，并强制纳入尾部 8 字节与长度：
/// 2K/4K RGBA 帧耗时压到 0.1~0.2ms，比全量扫描降低约 8 倍 CPU 开销，同时对局部变化依然敏感。
pub fn frame_signature(rgba: &[u8]) -> u64 {
    const PRIME: u64 = 0x9E37_79B1_85EB_CA87;
    const STEP: usize = 64;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ (rgba.len() as u64);
    let mut offset = 0usize;
    while offset + 8 <= rgba.len() {
        let word = u64::from_le_bytes(
            rgba[offset..offset + 8]
                .try_into()
                .expect("slice length checked"),
        );
        hash = (hash ^ word).wrapping_mul(PRIME);
        hash ^= hash >> 29;
        offset += STEP;
    }
    if rgba.len() >= 8 {
        let tail = u64::from_le_bytes(
            rgba[rgba.len() - 8..]
                .try_into()
                .expect("len >= 8"),
        );
        hash = (hash ^ tail).wrapping_mul(PRIME);
        hash ^= hash >> 29;
    } else {
        for &byte in rgba {
            hash = (hash ^ u64::from(byte)).wrapping_mul(PRIME);
        }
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
    fn signature_changes_on_sampled_regions() {
        let mut frame = vec![0u8; 64 * 64 * 4];
        for index in [0usize, 3, 64, 4096, frame.len() - 1] {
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

    #[test]
    fn secure_desktop_placeholder_is_even_and_respects_max_width() {
        let frame = secure_desktop_placeholder(3841, 2161, 1920, 42);
        assert_eq!(frame.width, 1920);
        assert_eq!(frame.height % 2, 0);
        assert!(frame.height >= 16);
        assert!(!frame.unchanged);
        assert_eq!(frame.pts_ms, 42);
        assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
        assert_eq!(&frame.rgba[..4], &[18, 22, 30, 255]);
    }

    #[test]
    fn fallback_state_handles_connect_during_uac_and_recovers() {
        let mut state = CaptureFallbackState::new(1920);

        // 1. 刚连接时若正处于 UAC 桌面：首帧返回占位画面，避免采集报错断开。
        let first = state.on_capture_unavailable(2560, 1440, 10);
        assert!(!first.unchanged);
        assert!(state.has_first_frame());
        assert!(state.is_blocked());
        assert_eq!((first.width, first.height), (1920, 1080));

        // 2. UAC 持续期间后续轮询返回 unchanged，避免重复编码占位帧。
        let hold = state.on_capture_unavailable(2560, 1440, 90);
        assert!(hold.unchanged);
        assert!(hold.rgba.is_empty());

        // 3. 退出 UAC 后恢复抓屏，必须立即输出完整新帧。
        let pixels = vec![120u8; 32 * 32 * 4];
        let recovered = state.on_polling_frame(32, 32, pixels.clone(), 170);
        assert!(!recovered.unchanged);
        assert!(!state.is_blocked());
        assert_eq!(recovered.rgba.len(), pixels.len());

        // 4. 恢复后画面未再变化才判定为 unchanged。
        let idle = state.on_polling_frame(32, 32, pixels, 250);
        assert!(idle.unchanged);
    }

    #[test]
    fn fallback_state_handles_mid_session_uac_and_identical_recovery_frame() {
        let mut state = CaptureFallbackState::new(2560);
        let desktop_pixels = vec![44u8; 64 * 64 * 4];

        let f1 = state.on_polling_frame(64, 64, desktop_pixels.clone(), 10);
        assert!(!f1.unchanged);

        // DXGI 中断 + 安全桌面阻止抓图：不应清空 has_first_frame，保持 unchanged 保活连接。
        state.on_stream_closed();
        let hold = state.on_capture_unavailable(64, 64, 50);
        assert!(state.has_first_frame());
        assert!(hold.unchanged);

        // 关掉 UAC 后即使桌面像素和打开前完全一致，恢复首帧也必须重发以覆盖占位/旧帧。
        let f2 = state.on_polling_frame(64, 64, desktop_pixels, 120);
        assert!(!f2.unchanged);
        assert!(!state.is_blocked());
    }

    #[test]
    fn scaled_capture_size_keeps_aspect_ratio_and_even_bounds() {
        assert_eq!(scaled_capture_size(3840, 2160, 1920), (1920, 1080));
        assert_eq!(scaled_capture_size(3840, 2160, 2560), (2560, 1440));
        assert_eq!(scaled_capture_size(1921, 1081, 3840), (1920, 1080));
        assert_eq!(scaled_capture_size(2560, 1440, 100), (320, 180));
        assert_eq!(
            expected_frame_bytes(1920, 1080, PixelFormat::Nv12),
            Some(1920 * 1080 * 3 / 2)
        );
    }

    #[test]
    fn pick_display_index_matches_requested_or_falls_back_to_primary() {
        let displays = vec![
            DisplayInfo {
                id: 101,
                name: r"\\.\DISPLAY2".into(),
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                scale_factor: 1.0,
                is_primary: false,
            },
            DisplayInfo {
                id: 202,
                name: r"\\.\DISPLAY1".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                is_primary: true,
            },
        ];

        assert_eq!(pick_display_index(&displays, Some(101)), Some(0));
        assert_eq!(pick_display_index(&displays, Some(202)), Some(1));
        assert_eq!(pick_display_index(&displays, None), Some(1));
        assert_eq!(pick_display_index(&displays, Some(999)), Some(1));
        assert_eq!(pick_display_index(&[], Some(101)), None);
    }

    #[cfg(feature = "test-util")]
    #[test]
    fn mock_frame_source_is_not_self_paced() {
        let source = MockFrameSource::new(64, 48);
        assert!(!source.is_self_paced());
    }

    #[test]
    fn self_paced_wait_covers_144hz_three_vsync_and_anchors_to_last_frame() {
        let budget_60 = Duration::from_micros(1_000_000 / 60);
        let t0 = Instant::now();

        // 刚收完真实帧、编码耗 1ms：等待窗口截止在 t0 + 33.33ms，完整覆盖 144Hz 的 3-VSync (20.83ms)
        let wait_fast = self_paced_wait_timeout(t0 + Duration::from_millis(1), Some(t0), budget_60);
        assert!(
            wait_fast + Duration::from_millis(1) > Duration::from_micros(20_834),
            "活跃态等待必须覆盖 144Hz 3-VSync 间隔，实际 wait={wait_fast:?}"
        );

        // 编码抖动耗 8ms：截止时刻仍锚定在 t0 + 33.33ms，不会相对叠加成 8 + 33.33ms
        let wait_jitter =
            self_paced_wait_timeout(t0 + Duration::from_millis(8), Some(t0), budget_60);
        assert_eq!(
            wait_jitter + Duration::from_millis(8),
            budget_60 * 2,
            "等待截止应锚定上一真实帧而非相对叠加编码耗时"
        );

        // 屏幕静止超过 120ms：回落到 frame_budget，保持控制指令灵敏
        let wait_idle =
            self_paced_wait_timeout(t0 + Duration::from_millis(150), Some(t0), budget_60);
        assert_eq!(wait_idle, budget_60);
    }

    #[test]
    fn secure_desktop_name_identifies_winlogon_and_screensaver() {
        assert!(is_secure_desktop_name("Winlogon"));
        assert!(is_secure_desktop_name("winlogon"));
        assert!(is_secure_desktop_name("Screen-saver"));
        assert!(is_secure_desktop_name("Disconnect"));
        assert!(!is_secure_desktop_name("Default"));
        assert!(!is_secure_desktop_name(""));
    }

    #[test]
    fn post_secure_desktop_retry_interval_recovers_quickly() {
        assert_eq!(
            stream_restart_retry_interval(0, true),
            Duration::from_millis(120)
        );
        assert_eq!(
            stream_restart_retry_interval(3, true),
            Duration::from_millis(120)
        );
        assert_eq!(
            stream_restart_retry_interval(0, false),
            Duration::from_millis(500)
        );
        assert_eq!(
            stream_restart_retry_interval(1, false),
            Duration::from_secs(1)
        );
        assert_eq!(
            stream_restart_retry_interval(2, false),
            Duration::from_secs(2)
        );
    }
}
