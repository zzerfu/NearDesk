//! 高帧率 Windows DXGI Desktop Duplication 采集器（GPU 缩放 + NV12 读回）。
//!
//! 关键优化：
//! 1. 在 GPU 显存内利用 D3D11 `ID3D11VideoProcessor` 先将桌面纹理下采样到目标 `max_width`
//!    并转换色彩空间为 BT.709 `DXGI_FORMAT_NV12`，再从显存拷贝回 CPU（4K 读回体积从 33 MB
//!    降到 ~3~5.5 MB，PCIe 带宽与内存拷贝降低约 6~10 倍）。
//! 2. `CopyResource` 到显存输入纹理后立刻调用 `ReleaseFrame`，不阻塞 DWM 下一帧合成。
//! 3. 复用全部 GPU 纹理、VideoProcessor 视图与邮箱缓冲，稳态运行零显存分配。

use crate::{scaled_capture_size, DisplayInfo, PixelFormat};
use anyhow::{anyhow, Context, Result};
use std::cell::Cell;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{Interface, PCSTR};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{HMODULE, RECT, WIN32_ERROR};
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_DRIVER_TYPE_UNKNOWN,
};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11DepthStencilView,
    ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11Resource, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_FLAG_DO_NOT_WAIT,
    D3D11_MAP_READ, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RENDER_TARGET_VIEW_DESC_0, D3D11_RTV_DIMENSION_TEXTURE2D,
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_RTV,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_USAGE_IMMUTABLE, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VIEWPORT, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAS_STILL_DRAWING, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput,
    IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};

pub struct DxgiFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub pixel_format: PixelFormat,
}

pub enum DxgiWaitResult {
    Frame { frame: DxgiFrame, seq: u64 },
    Timeout,
    Closed,
}

pub(crate) struct DxgiMailbox {
    pub(crate) latest: Option<DxgiFrame>,
    pub(crate) seq: u64,
    pub(crate) closed: bool,
    /// 已消费帧的 CPU 像素缓冲回收池：避免 4K NV12（12.44 MB）每秒 60 次触发
    /// `VirtualAlloc` + 3000+ 次零页缺页 + `VirtualFree` 跨核 TLB 刷新。
    pub(crate) recycle_pool: Vec<Vec<u8>>,
}

const MAX_RECYCLED_CPU_BUFS: usize = 4;

pub(crate) fn recycle_mailbox_buffer(
    mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>,
    buf: Vec<u8>,
) {
    if buf.capacity() == 0 {
        return;
    }
    let (lock, _) = &**mailbox;
    if let Ok(mut guard) = lock.lock() {
        if !guard.closed && guard.recycle_pool.len() < MAX_RECYCLED_CPU_BUFS {
            guard.recycle_pool.push(buf);
        }
    }
}

pub(crate) fn clear_mailbox_recycle_pool(mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>) {
    let (lock, _) = &**mailbox;
    if let Ok(mut guard) = lock.lock() {
        guard.recycle_pool.clear();
    }
}

fn take_cpu_buffer(
    mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>,
    cpu_bufs: &mut Vec<Vec<u8>>,
    expected_bytes: usize,
) -> Vec<u8> {
    if cpu_bufs.is_empty() {
        let (lock, _) = &**mailbox;
        if let Ok(mut guard) = lock.lock() {
            cpu_bufs.append(&mut guard.recycle_pool);
        }
    }
    let max_acceptable = expected_bytes.saturating_mul(2).max(4096);
    while let Some(buf) = cpu_bufs.pop() {
        if buf.capacity() >= expected_bytes && buf.capacity() <= max_acceptable {
            return buf;
        }
    }
    Vec::with_capacity(expected_bytes)
}

pub(crate) fn wait_mailbox(
    mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>,
    last_seq: u64,
    wait: Duration,
) -> Result<DxgiWaitResult> {
    let deadline = Instant::now() + wait;
    let (lock, cvar) = &**mailbox;
    let mut guard = lock.lock().map_err(|_| anyhow!("视频采集帧邮箱锁异常"))?;

    while guard.seq == last_seq && !guard.closed {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let (next_guard, timeout) = cvar
            .wait_timeout(guard, deadline - now)
            .map_err(|_| anyhow!("视频采集条件变量等待异常"))?;
        guard = next_guard;
        if timeout.timed_out() {
            break;
        }
    }

    if let Some(frame) = guard.latest.take() {
        let seq = guard.seq;
        return Ok(DxgiWaitResult::Frame { frame, seq });
    }

    if guard.closed {
        return Ok(DxgiWaitResult::Closed);
    }

    Ok(DxgiWaitResult::Timeout)
}

pub struct DxgiRecorder {
    mailbox: Arc<(Mutex<DxgiMailbox>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

struct SendOutput(IDXGIOutput);
struct SendDxgiDevice(IDXGIDevice);
struct SendOutputDuplication(IDXGIOutputDuplication);
struct SendDevice(ID3D11Device);
struct SendContext(ID3D11DeviceContext);

// SAFETY: D3D11 设备/上下文和 DXGI 输出/duplication 接口仅在初始化后移交到专用采集线程内独占调用。
unsafe impl Send for SendOutput {}
unsafe impl Send for SendDxgiDevice {}
unsafe impl Send for SendOutputDuplication {}
unsafe impl Send for SendDevice {}
unsafe impl Send for SendContext {}

/// 适度提升采集工作线程的 Windows CPU 优先级为 `THREAD_PRIORITY_ABOVE_NORMAL`（1）。
///
/// 不再使用 `THREAD_PRIORITY_HIGHEST` 或 MMCSS `"Capture"` 实时多媒体类别，
/// 避免在 CPU 满载的 3D 游戏中抢占游戏渲染/音频主线程导致 frametime 恶化。
pub(crate) struct CaptureThreadPriorityGuard {
    prev_priority: Option<i32>,
}

impl CaptureThreadPriorityGuard {
    pub(crate) fn acquire() -> Self {
        use std::ffi::c_void;

        const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;
        const THREAD_PRIORITY_ERROR_RETURN: i32 = 0x7FFF_FFFF;

        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThread() -> *mut c_void;
            fn GetThreadPriority(h_thread: *mut c_void) -> i32;
            fn SetThreadPriority(h_thread: *mut c_void, n_priority: i32) -> i32;
        }

        let prev_priority = unsafe {
            let thread = GetCurrentThread();
            let prev = GetThreadPriority(thread);
            if prev != THREAD_PRIORITY_ERROR_RETURN
                && SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL) != 0
            {
                Some(prev)
            } else {
                None
            }
        };

        Self { prev_priority }
    }
}

impl Drop for CaptureThreadPriorityGuard {
    fn drop(&mut self) {
        use std::ffi::c_void;

        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThread() -> *mut c_void;
            fn SetThreadPriority(h_thread: *mut c_void, n_priority: i32) -> i32;
        }

        if let Some(prev) = self.prev_priority {
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), prev);
            }
        }
    }
}

pub(crate) fn create_d3d_device_for_adapter(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter_base: IDXGIAdapter = adapter.cast().context("转换 IDXGIAdapter 失败")?;
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        // D3D11 规范要求：显式传入非空 pAdapter 时，DriverType 必须为 D3D_DRIVER_TYPE_UNKNOWN。
        D3D11CreateDevice(
            Some(&adapter_base),
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(D3D11_CREATE_DEVICE_BGRA_SUPPORT.0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice 失败")?;

        let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice 未返回设备"))?;
        let context = context.unwrap_or_else(|| {
            device
                .GetImmediateContext()
                .expect("GetImmediateContext 失败")
        });
        Ok((device, context))
    }
}

fn device_name_matches_str(device_name: &[u16], target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return false;
    }
    let len = device_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(device_name.len());
    if len == 0 {
        return false;
    }
    String::from_utf16_lossy(&device_name[..len]).eq_ignore_ascii_case(trimmed)
}

/// 在所有 DXGI 显卡适配器上查找与 `info` 对应的显示输出。
///
/// 匹配优先级：
/// 1. GDI 设备名精确匹配（如 `\\.\DISPLAY2`，不受 DPI 缩放或屏幕旋转影响）；
/// 2. 桌面坐标与宽高匹配（兼容旋转屏宽高互换）；
/// 3. 目标显示器中心点落在输出矩形内。
///
/// 绝不静默回落到主显示器，避免多显卡 / 多屏场景下选了副屏却始终采到主屏。
pub(crate) fn find_matching_adapter_and_output(
    info: &DisplayInfo,
) -> Result<(IDXGIAdapter1, IDXGIOutput, [u16; 32])> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 失败")?;

    let mut rect_match: Option<(IDXGIAdapter1, IDXGIOutput, [u16; 32])> = None;
    let mut center_match: Option<(IDXGIAdapter1, IDXGIOutput, [u16; 32])> = None;
    let center_x = info.x.saturating_add((info.width / 2) as i32);
    let center_y = info.y.saturating_add((info.height / 2) as i32);

    let mut adapter_idx = 0u32;
    loop {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_idx) }) else {
            break;
        };
        adapter_idx += 1;

        let mut output_idx = 0u32;
        loop {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_idx) }) else {
                break;
            };
            output_idx += 1;

            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }

            if device_name_matches_str(&desc.DeviceName, &info.name) {
                return Ok((adapter, output, desc.DeviceName));
            }

            let r = desc.DesktopCoordinates;
            let w = (r.right - r.left).max(0) as u32;
            let h = (r.bottom - r.top).max(0) as u32;
            let dims_match = (w == info.width && h == info.height)
                || (w == info.height && h == info.width);
            if rect_match.is_none() && r.left == info.x && r.top == info.y && dims_match {
                rect_match = Some((adapter.clone(), output, desc.DeviceName));
                continue;
            }

            if center_match.is_none()
                && info.width > 0
                && info.height > 0
                && center_x >= r.left
                && center_x < r.right
                && center_y >= r.top
                && center_y < r.bottom
            {
                center_match = Some((adapter.clone(), output, desc.DeviceName));
            }
        }
    }

    rect_match.or(center_match).ok_or_else(|| {
        anyhow!(
            "未在任何 DXGI 显卡适配器上找到目标显示器 {} ({},{} {}x{})",
            info.name,
            info.x,
            info.y,
            info.width,
            info.height
        )
    })
}

fn device_name_matches(a: &[u16], b: &[u16]) -> bool {
    let len_a = a.iter().position(|&c| c == 0).unwrap_or(a.len());
    let len_b = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    len_a > 0 && a[..len_a] == b[..len_b]
}

/// 查询当前显示器在 Windows HDR 模式下的 SDR 内容白点倍率（`SDRWhiteLevel / 1000.0`）。
///
/// 例如 Windows「SDR 内容亮度」设在约 200 nits 时，系统返回 `2500`，对应 2.5 倍线性亮度。
fn query_sdr_white_scale(device_name: &[u16; 32]) -> f32 {
    if device_name[0] == 0 {
        return 1.0;
    }
    let mut num_paths = 0u32;
    let mut num_modes = 0u32;
    let size_res = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
    };
    if size_res != WIN32_ERROR(0) || num_paths == 0 {
        return 1.0;
    }

    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); num_paths as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); num_modes as usize];
    let query_res = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut num_paths,
            paths.as_mut_ptr(),
            &mut num_modes,
            modes.as_mut_ptr(),
            None,
        )
    };
    if query_res != WIN32_ERROR(0) {
        return 1.0;
    }

    for path in &paths[..num_paths as usize] {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        src_name.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } != 0 {
            continue;
        }
        if !device_name_matches(&src_name.viewGdiDeviceName, device_name) {
            continue;
        }

        let mut white_level = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            SDRWhiteLevel: 1000,
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut white_level.header) } == 0
            && white_level.SDRWhiteLevel > 0
        {
            return (white_level.SDRWhiteLevel as f32 / 1000.0).clamp(1.0, 12.5);
        }
        continue;
    }
    1.0
}

fn duplicate_output_hdr_aware(
    output: &IDXGIOutput,
    dxgi_device: &IDXGIDevice,
) -> Result<IDXGIOutputDuplication> {
    if let Ok(output5) = output.cast::<IDXGIOutput5>() {
        let formats = [
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        ];
        if let Ok(dup) = unsafe { output5.DuplicateOutput1(dxgi_device, 0, &formats) } {
            return Ok(dup);
        }
    }
    let output1: IDXGIOutput1 = output.cast().context("转换 IDXGIOutput1 失败")?;
    unsafe { output1.DuplicateOutput(dxgi_device) }.context("DXGI DuplicateOutput 失败")
}

impl DxgiRecorder {
    pub fn start(info: &DisplayInfo, fps: u32, max_width: u32) -> Result<Self> {
        let (adapter, output, device_name) = find_matching_adapter_and_output(info)?;
        let (d3d_device, d3d_context) = create_d3d_device_for_adapter(&adapter)?;
        let dxgi_device: IDXGIDevice = d3d_device.cast().context("转换 IDXGIDevice 失败")?;
        // 仅使用温和的 GPU 优先级 1（而非 7），避免采集命令过度抢占前台 3D 游戏的渲染队列。
        if unsafe { dxgi_device.SetGPUThreadPriority(1) }.is_ok() {
            tracing::debug!(gpu_priority = 1, "DXGI GPU 队列优先级已设置为温和档位");
        }
        let duplication = duplicate_output_hdr_aware(&output, &dxgi_device)?;
        tracing::info!(
            display_id = info.id,
            display_name = %info.name,
            x = info.x,
            y = info.y,
            width = info.width,
            height = info.height,
            "DXGI 采集已绑定目标显示器"
        );

        let mailbox = Arc::new((
            Mutex::new(DxgiMailbox {
                latest: None,
                seq: 0,
                closed: false,
                recycle_pool: Vec::with_capacity(MAX_RECYCLED_CPU_BUFS),
            }),
            Condvar::new(),
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mailbox_bg = mailbox.clone();
        let stop_bg = stop_flag.clone();
        let clamped_fps = fps.clamp(1, 60);
        let min_interval = Duration::from_micros(1_000_000 / u64::from(clamped_fps));

        let send_output = SendOutput(output);
        let send_dxgi_dev = SendDxgiDevice(dxgi_device);
        let send_dup = SendOutputDuplication(duplication);
        let send_dev = SendDevice(d3d_device);
        let send_ctx = SendContext(d3d_context);

        let worker = std::thread::Builder::new()
            .name("neardesk-dxgi-cap".into())
            .spawn(move || {
                capture_loop(
                    send_dev,
                    send_ctx,
                    send_output,
                    send_dxgi_dev,
                    send_dup,
                    device_name,
                    clamped_fps,
                    max_width,
                    min_interval,
                    mailbox_bg,
                    stop_bg,
                );
            })
            .context("创建 DXGI 采集线程失败")?;

        Ok(Self {
            mailbox,
            stop_flag,
            worker: Some(worker),
        })
    }

    pub fn wait_next(&self, last_seq: u64, wait: Duration) -> Result<DxgiWaitResult> {
        wait_mailbox(&self.mailbox, last_seq, wait)
    }

    pub fn recycle_buffer(&self, buf: Vec<u8>) {
        recycle_mailbox_buffer(&self.mailbox, buf);
    }
}

impl Drop for DxgiRecorder {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let (_, cvar) = &*self.mailbox;
        cvar.notify_all();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct VideoProcessorShared {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    enumerator: ID3D11VideoProcessorEnumerator,
    dxgi_out_format: DXGI_FORMAT,
    out_format: PixelFormat,
}

fn copy_texture_resource(
    context: &ID3D11DeviceContext,
    dst: &ID3D11Texture2D,
    src: &ID3D11Texture2D,
) -> bool {
    let (Ok(dst_r), Ok(src_r)) = (dst.cast::<ID3D11Resource>(), src.cast::<ID3D11Resource>())
    else {
        return false;
    };
    unsafe {
        context.CopyResource(Some(&dst_r), Some(&src_r));
    }
    true
}

impl VideoProcessorShared {
    fn create_slot_surfaces(
        &self,
        device: &ID3D11Device,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> Result<(
        ID3D11Texture2D,
        ID3D11VideoProcessorInputView,
        ID3D11Texture2D,
        ID3D11VideoProcessorOutputView,
    )> {
        let input_tex = create_gpu_texture(
            device,
            in_w,
            in_h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET.0 as u32,
        )?;
        let output_tex = create_gpu_texture(
            device,
            out_w,
            out_h,
            self.dxgi_out_format,
            D3D11_BIND_RENDER_TARGET.0 as u32,
        )?;

        let in_res: ID3D11Resource = input_tex.cast()?;
        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    &in_res,
                    &self.enumerator,
                    &in_desc,
                    Some(&mut input_view),
                )
                .context("CreateVideoProcessorInputView 失败")?;
        }
        let input_view = input_view.ok_or_else(|| anyhow!("未返回 VideoProcessorInputView"))?;

        let out_res: ID3D11Resource = output_tex.cast()?;
        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorOutputView(
                    &out_res,
                    &self.enumerator,
                    &out_desc,
                    Some(&mut output_view),
                )
                .context("CreateVideoProcessorOutputView 失败")?;
        }
        let output_view = output_view.ok_or_else(|| anyhow!("未返回 VideoProcessorOutputView"))?;

        Ok((input_tex, input_view, output_tex, output_view))
    }

    fn run_blt(
        &self,
        context: &ID3D11DeviceContext,
        input_view: &ID3D11VideoProcessorInputView,
        output_tex: &ID3D11Texture2D,
        output_view: &ID3D11VideoProcessorOutputView,
        staging_tex: &ID3D11Texture2D,
    ) -> bool {
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input_view.clone())),
            ..Default::default()
        }];
        let blt_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, output_view, 0, &streams)
        };
        // SAFETY: D3D11_VIDEO_PROCESSOR_STREAM 内部使用 ManuallyDrop，必须在 VideoProcessorBlt 后显式释放以防 COM 引用泄漏。
        unsafe {
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
        }
        blt_res.is_ok() && copy_texture_resource(context, staging_tex, output_tex)
    }
}

const HDR_TONEMAP_VS_HLSL: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};
VSOut vs_main(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}
"#;

const HDR_TONEMAP_PS_HLSL: &str = r#"
cbuffer Params : register(b0) {
    float invSdrWhite;
    float3 _pad;
};
Texture2D<float4> srcTex : register(t0);

float linearChannelToSrgb(float c) {
    return (c <= 0.0031308) ? (12.92 * c) : (1.055 * pow(c, 1.0 / 2.4) - 0.055);
}

// 必须按 1:1 源分辨率逐像素 Load 还原到 sRGB，再由 VideoProcessor 在 sRGB 空间执行多抽头下采样：
// 若在线性光 FP16 空间直接双线性缩放，白底黑字边缘会按线性均值抬高（0.5 -> sRGB 188/255）出现白边覆盖，
// 且 Windows ClearType 次像素彩边会被放大并混叠为彩色字边。
float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float3 sampled = srcTex.Load(int3(int2(pos.xy), 0)).rgb;
    float3 raw = clamp(isfinite(sampled) ? sampled : 0.0, 0.0, 100.0);
    float3 rgb = raw * invSdrWhite;
    float peak = max(rgb.r, max(rgb.g, rgb.b));
    if (peak > 1.0) {
        rgb /= peak;
    }
    rgb = saturate(rgb);
    return float4(
        linearChannelToSrgb(rgb.r),
        linearChannelToSrgb(rgb.g),
        linearChannelToSrgb(rgb.b),
        1.0
    );
}
"#;

fn compile_hlsl(source: &str, entry: &[u8], target: &[u8]) -> Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR::from_raw(entry.as_ptr()),
            PCSTR::from_raw(target.as_ptr()),
            1 << 15, // D3DCOMPILE_OPTIMIZATION_LEVEL3
            0,
            &mut code,
            Some(&mut err),
        )
        .with_context(|| {
            let msg = err
                .as_ref()
                .map(|b| {
                    let bytes = std::slice::from_raw_parts(
                        b.GetBufferPointer().cast::<u8>(),
                        b.GetBufferSize(),
                    );
                    String::from_utf8_lossy(bytes).into_owned()
                })
                .unwrap_or_default();
            format!("D3DCompile 失败: {msg}")
        })?;
    }
    code.ok_or_else(|| anyhow!("D3DCompile 未返回字节码"))
}

struct HdrGpuTonemapper {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    rasterizer: ID3D11RasterizerState,
    cb: ID3D11Buffer,
    last_inv_sdr_white: Cell<f32>,
}

impl HdrGpuTonemapper {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let vs_blob = compile_hlsl(HDR_TONEMAP_VS_HLSL, b"vs_main\0", b"vs_4_0\0")?;
        let ps_blob = compile_hlsl(HDR_TONEMAP_PS_HLSL, b"ps_main\0", b"ps_4_0\0")?;

        let mut vs: Option<ID3D11VertexShader> = None;
        let mut ps: Option<ID3D11PixelShader> = None;
        unsafe {
            let vs_bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer().cast::<u8>(),
                vs_blob.GetBufferSize(),
            );
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .context("CreateVertexShader 失败")?;
            let ps_bytes = std::slice::from_raw_parts(
                ps_blob.GetBufferPointer().cast::<u8>(),
                ps_blob.GetBufferSize(),
            );
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                .context("CreatePixelShader 失败")?;
        }

        let rast_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        };
        let mut rasterizer: Option<ID3D11RasterizerState> = None;
        unsafe {
            device
                .CreateRasterizerState(&rast_desc, Some(&mut rasterizer))
                .context("CreateRasterizerState 失败")?;
        }

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut cb: Option<ID3D11Buffer> = None;
        unsafe {
            device
                .CreateBuffer(&cb_desc, None, Some(&mut cb))
                .context("CreateBuffer 失败")?;
        }

        Ok(Self {
            vs: vs.ok_or_else(|| anyhow!("未返回 VertexShader"))?,
            ps: ps.ok_or_else(|| anyhow!("未返回 PixelShader"))?,
            rasterizer: rasterizer.ok_or_else(|| anyhow!("未返回 RasterizerState"))?,
            cb: cb.ok_or_else(|| anyhow!("未返回 ConstantBuffer"))?,
            last_inv_sdr_white: Cell::new(-1.0),
        })
    }

    fn render(
        &self,
        context: &ID3D11DeviceContext,
        src_srv: &ID3D11ShaderResourceView,
        dst_rtv: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
        inv_sdr_white: f32,
    ) -> Result<()> {
        if (self.last_inv_sdr_white.get() - inv_sdr_white).abs() > 1e-5 {
            let cb_res: ID3D11Resource = self.cb.cast()?;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                context
                    .Map(Some(&cb_res), 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                    .context("映射 HDR 常量缓冲失败")?;
                let data = [inv_sdr_white, 0.0f32, 0.0, 0.0];
                std::ptr::copy_nonoverlapping(
                    data.as_ptr().cast::<u8>(),
                    mapped.pData.cast::<u8>(),
                    std::mem::size_of_val(&data),
                );
                context.Unmap(Some(&cb_res), 0);
            }
            self.last_inv_sdr_white.set(inv_sdr_white);
        }

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            context.RSSetViewports(Some(&[viewport]));
            context.RSSetState(&self.rasterizer);
            context.OMSetRenderTargets(
                Some(&[Some(dst_rtv.clone())]),
                None::<&ID3D11DepthStencilView>,
            );
            context.IASetInputLayout(None::<&ID3D11InputLayout>);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetShaderResources(0, Some(&[Some(src_srv.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            context.Draw(3, 0);
            context.OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
            context.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(())
    }
}

// 直接在 GPU 侧将 sRGB BGRA8 转换为 BT.709 Limited NV12（Y -> R8_UNORM RTV，UV -> R8G8_UNORM RTV）。
//
// 相比 ID3D11VideoProcessor 默认的 MPEG-2 左对齐色度采样与驱动滤波：
// 1. 1:1 模式下亮度平面使用精确逐像素 Load，绝不模糊或产生振铃光晕；
// 2. 色度平面使用严格的居中 2x2 盒式均值，将 Windows ClearType 左右红/蓝次像素彩边相互抵消为中性灰，
//    彻底消除白底黑字彩边，并与 H.264 默认居中 4:2:0 解码位置严格对齐；
// 3. 缩小时亮度采用 4-tap 对称区域过滤，色度对目标 2x2 像素块四中心求均值，文字依然锐利干净。
const NV12_DIRECT_PS_HLSL: &str = r#"
cbuffer Nv12Params : register(b0) {
    float2 invOutSize;
    float2 lumaTapOffset;
    uint2  srcSize;
    uint   isOneToOne;
    uint   _pad;
};
Texture2D<float4> srcTex : register(t0);
SamplerState linearSamp : register(s0);

static const float3 BT709_Y  = float3(46.5594, 156.6288, 15.8118);
static const float3 BT709_CB = float3(-25.664152, -86.335848, 112.0);
static const float3 BT709_CR = float3(112.0, -101.730251, -10.269749);

float4 ps_luma(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float3 rgb;
    if (isOneToOne != 0u) {
        int2 p = min(int2(pos.xy), int2(srcSize) - int2(1, 1));
        rgb = srcTex.Load(int3(p, 0)).rgb;
    } else {
        float2 c = pos.xy;
        float2 o = lumaTapOffset;
        float3 s00 = srcTex.SampleLevel(linearSamp, (c + float2(-o.x, -o.y)) * invOutSize, 0.0).rgb;
        float3 s10 = srcTex.SampleLevel(linearSamp, (c + float2( o.x, -o.y)) * invOutSize, 0.0).rgb;
        float3 s01 = srcTex.SampleLevel(linearSamp, (c + float2(-o.x,  o.y)) * invOutSize, 0.0).rgb;
        float3 s11 = srcTex.SampleLevel(linearSamp, (c + float2( o.x,  o.y)) * invOutSize, 0.0).rgb;
        rgb = (s00 + s10 + s01 + s11) * 0.25;
    }
    float y = clamp((dot(rgb, BT709_Y) + 16.0) / 255.0, 16.0 / 255.0, 235.0 / 255.0);
    return float4(y, 0.0, 0.0, 1.0);
}

float4 ps_chroma(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float3 rgb;
    if (isOneToOne != 0u) {
        int2 base = int2(pos.xy) * 2;
        int2 maxCoord = int2(srcSize) - int2(1, 1);
        float3 p00 = srcTex.Load(int3(min(base, maxCoord), 0)).rgb;
        float3 p10 = srcTex.Load(int3(min(base + int2(1, 0), maxCoord), 0)).rgb;
        float3 p01 = srcTex.Load(int3(min(base + int2(0, 1), maxCoord), 0)).rgb;
        float3 p11 = srcTex.Load(int3(min(base + int2(1, 1), maxCoord), 0)).rgb;
        rgb = (p00 + p10 + p01 + p11) * 0.25;
    } else {
        float2 base = pos.xy * 2.0;
        float3 s00 = srcTex.SampleLevel(linearSamp, (base + float2(-0.5, -0.5)) * invOutSize, 0.0).rgb;
        float3 s10 = srcTex.SampleLevel(linearSamp, (base + float2( 0.5, -0.5)) * invOutSize, 0.0).rgb;
        float3 s01 = srcTex.SampleLevel(linearSamp, (base + float2(-0.5,  0.5)) * invOutSize, 0.0).rgb;
        float3 s11 = srcTex.SampleLevel(linearSamp, (base + float2( 0.5,  0.5)) * invOutSize, 0.0).rgb;
        rgb = (s00 + s10 + s01 + s11) * 0.25;
    }
    float cb = clamp((dot(rgb, BT709_CB) + 128.0) / 255.0, 16.0 / 255.0, 240.0 / 255.0);
    float cr = clamp((dot(rgb, BT709_CR) + 128.0) / 255.0, 16.0 / 255.0, 240.0 / 255.0);
    return float4(cb, cr, 0.0, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Nv12ShaderParams {
    inv_out_size: [f32; 2],
    luma_tap_offset: [f32; 2],
    src_size: [u32; 2],
    is_one_to_one: u32,
    _pad: u32,
}

struct Nv12DirectShader {
    vs: ID3D11VertexShader,
    ps_luma: ID3D11PixelShader,
    ps_chroma: ID3D11PixelShader,
    rasterizer: ID3D11RasterizerState,
    linear_sampler: ID3D11SamplerState,
    cb: ID3D11Buffer,
}

impl Nv12DirectShader {
    fn new(device: &ID3D11Device, src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> Result<Self> {
        let vs_blob = compile_hlsl(HDR_TONEMAP_VS_HLSL, b"vs_main\0", b"vs_4_0\0")?;
        let ps_luma_blob = compile_hlsl(NV12_DIRECT_PS_HLSL, b"ps_luma\0", b"ps_4_0\0")?;
        let ps_chroma_blob = compile_hlsl(NV12_DIRECT_PS_HLSL, b"ps_chroma\0", b"ps_4_0\0")?;

        let mut vs: Option<ID3D11VertexShader> = None;
        let mut ps_luma: Option<ID3D11PixelShader> = None;
        let mut ps_chroma: Option<ID3D11PixelShader> = None;
        unsafe {
            let vs_bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer().cast::<u8>(),
                vs_blob.GetBufferSize(),
            );
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .context("CreateVertexShader(NV12) 失败")?;

            let luma_bytes = std::slice::from_raw_parts(
                ps_luma_blob.GetBufferPointer().cast::<u8>(),
                ps_luma_blob.GetBufferSize(),
            );
            device
                .CreatePixelShader(luma_bytes, None, Some(&mut ps_luma))
                .context("CreatePixelShader(ps_luma) 失败")?;

            let chroma_bytes = std::slice::from_raw_parts(
                ps_chroma_blob.GetBufferPointer().cast::<u8>(),
                ps_chroma_blob.GetBufferSize(),
            );
            device
                .CreatePixelShader(chroma_bytes, None, Some(&mut ps_chroma))
                .context("CreatePixelShader(ps_chroma) 失败")?;
        }

        let rast_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        };
        let mut rasterizer: Option<ID3D11RasterizerState> = None;
        unsafe {
            device
                .CreateRasterizerState(&rast_desc, Some(&mut rasterizer))
                .context("CreateRasterizerState(NV12) 失败")?;
        }

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut linear_sampler: Option<ID3D11SamplerState> = None;
        unsafe {
            device
                .CreateSamplerState(&samp_desc, Some(&mut linear_sampler))
                .context("CreateSamplerState(NV12) 失败")?;
        }

        let scale_x = (src_w as f32) / (out_w.max(1) as f32);
        let scale_y = (src_h as f32) / (out_h.max(1) as f32);
        let params = Nv12ShaderParams {
            inv_out_size: [1.0 / (out_w.max(1) as f32), 1.0 / (out_h.max(1) as f32)],
            luma_tap_offset: [
                0.25 * (scale_x - 1.0).clamp(0.0, 1.0),
                0.25 * (scale_y - 1.0).clamp(0.0, 1.0),
            ],
            src_size: [src_w, src_h],
            is_one_to_one: u32::from(src_w == out_w && src_h == out_h),
            _pad: 0,
        };
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<Nv12ShaderParams>() as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&params as *const Nv12ShaderParams).cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut cb: Option<ID3D11Buffer> = None;
        unsafe {
            device
                .CreateBuffer(&cb_desc, Some(&init_data), Some(&mut cb))
                .context("CreateBuffer(NV12) 失败")?;
        }

        Ok(Self {
            vs: vs.ok_or_else(|| anyhow!("未返回 NV12 VertexShader"))?,
            ps_luma: ps_luma.ok_or_else(|| anyhow!("未返回 ps_luma"))?,
            ps_chroma: ps_chroma.ok_or_else(|| anyhow!("未返回 ps_chroma"))?,
            rasterizer: rasterizer.ok_or_else(|| anyhow!("未返回 NV12 RasterizerState"))?,
            linear_sampler: linear_sampler.ok_or_else(|| anyhow!("未返回 NV12 SamplerState"))?,
            cb: cb.ok_or_else(|| anyhow!("未返回 NV12 ConstantBuffer"))?,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_to_staging(
        &self,
        context: &ID3D11DeviceContext,
        src_srv: &ID3D11ShaderResourceView,
        y_rtv: &ID3D11RenderTargetView,
        uv_rtv: &ID3D11RenderTargetView,
        nv12_tex: &ID3D11Texture2D,
        staging_tex: &ID3D11Texture2D,
        out_w: u32,
        out_h: u32,
    ) -> bool {
        let y_vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: out_w as f32,
            Height: out_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let uv_vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: (out_w / 2).max(1) as f32,
            Height: (out_h / 2).max(1) as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            context.RSSetState(&self.rasterizer);
            context.IASetInputLayout(None::<&ID3D11InputLayout>);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.PSSetShaderResources(0, Some(&[Some(src_srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.linear_sampler.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));

            // Pass 1: 全分辨率 Y 亮度平面 (R8_UNORM)
            context.RSSetViewports(Some(&[y_vp]));
            context.OMSetRenderTargets(
                Some(&[Some(y_rtv.clone())]),
                None::<&ID3D11DepthStencilView>,
            );
            context.PSSetShader(&self.ps_luma, None);
            context.Draw(3, 0);

            // Pass 2: 居中 2x2 盒式均值 UV 色度平面 (R8G8_UNORM)
            context.RSSetViewports(Some(&[uv_vp]));
            context.OMSetRenderTargets(
                Some(&[Some(uv_rtv.clone())]),
                None::<&ID3D11DepthStencilView>,
            );
            context.PSSetShader(&self.ps_chroma, None);
            context.Draw(3, 0);

            context.OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
            context.PSSetShaderResources(0, Some(&[None]));
        }
        copy_texture_resource(context, staging_tex, nv12_tex)
    }
}

fn create_nv12_rtv_pair(
    device: &ID3D11Device,
    out_w: u32,
    out_h: u32,
) -> Result<(ID3D11Texture2D, ID3D11RenderTargetView, ID3D11RenderTargetView)> {
    let nv12_tex = create_gpu_texture(
        device,
        out_w,
        out_h,
        DXGI_FORMAT_NV12,
        D3D11_BIND_RENDER_TARGET.0 as u32,
    )?;

    let y_desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: DXGI_FORMAT_R8_UNORM,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
        },
    };
    let mut y_rtv: Option<ID3D11RenderTargetView> = None;
    unsafe {
        device
            .CreateRenderTargetView(&nv12_tex, Some(&y_desc), Some(&mut y_rtv))
            .context("CreateRenderTargetView(NV12 Y R8_UNORM) 失败")?;
    }

    let uv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8_UNORM,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
        },
    };
    let mut uv_rtv: Option<ID3D11RenderTargetView> = None;
    unsafe {
        device
            .CreateRenderTargetView(&nv12_tex, Some(&uv_desc), Some(&mut uv_rtv))
            .context("CreateRenderTargetView(NV12 UV R8G8_UNORM) 失败")?;
    }

    Ok((
        nv12_tex,
        y_rtv.ok_or_else(|| anyhow!("未返回 NV12 Y RTV"))?,
        uv_rtv.ok_or_else(|| anyhow!("未返回 NV12 UV RTV"))?,
    ))
}

enum GpuReadbackMode {
    DirectNv12Shader(Nv12DirectShader),
    HdrDirectNv12Shader {
        tonemapper: HdrGpuTonemapper,
        nv12: Nv12DirectShader,
    },
    VideoProcessor(VideoProcessorShared),
    HdrVideoProcessor {
        tonemapper: HdrGpuTonemapper,
        vp: VideoProcessorShared,
    },
    HdrBgraStaging {
        tonemapper: HdrGpuTonemapper,
    },
    DirectStaging {
        is_hdr_fp16: bool,
    },
}

/// 每个三缓冲槽位独享一整套 GPU 中间纹理与视图，消除连续帧之间共享
/// `input_tex`/`output_tex`/`hdr_input_tex` 造成的 WAW/WAR 串行依赖。
enum SlotGpuTargets {
    DirectNv12Shader {
        input_tex: ID3D11Texture2D,
        input_srv: ID3D11ShaderResourceView,
        nv12_tex: ID3D11Texture2D,
        y_rtv: ID3D11RenderTargetView,
        uv_rtv: ID3D11RenderTargetView,
    },
    HdrDirectNv12Shader {
        hdr_input_tex: ID3D11Texture2D,
        hdr_srv: ID3D11ShaderResourceView,
        _srgb_tex: ID3D11Texture2D,
        tonemap_rtv: ID3D11RenderTargetView,
        srgb_srv: ID3D11ShaderResourceView,
        nv12_tex: ID3D11Texture2D,
        y_rtv: ID3D11RenderTargetView,
        uv_rtv: ID3D11RenderTargetView,
    },
    VideoProcessor {
        input_tex: ID3D11Texture2D,
        input_view: ID3D11VideoProcessorInputView,
        output_tex: ID3D11Texture2D,
        output_view: ID3D11VideoProcessorOutputView,
    },
    HdrVideoProcessor {
        hdr_input_tex: ID3D11Texture2D,
        hdr_srv: ID3D11ShaderResourceView,
        tonemap_rtv: ID3D11RenderTargetView,
        _vp_input_tex: ID3D11Texture2D,
        vp_input_view: ID3D11VideoProcessorInputView,
        vp_output_tex: ID3D11Texture2D,
        vp_output_view: ID3D11VideoProcessorOutputView,
    },
    HdrBgraStaging {
        hdr_input_tex: ID3D11Texture2D,
        hdr_srv: ID3D11ShaderResourceView,
        bgra_tex: ID3D11Texture2D,
        bgra_rtv: ID3D11RenderTargetView,
    },
    DirectStaging,
}

struct ReadbackSlot {
    staging_tex: ID3D11Texture2D,
    targets: SlotGpuTargets,
}

struct GpuReadbackPipeline {
    src_w: u32,
    src_h: u32,
    src_format: DXGI_FORMAT,
    out_w: u32,
    out_h: u32,
    staging_format: DXGI_FORMAT,
    ring_capacity: usize,
    mode: GpuReadbackMode,
}

impl GpuReadbackPipeline {
    fn mode_name(&self) -> &'static str {
        match self.mode {
            GpuReadbackMode::DirectNv12Shader(_) => "direct_nv12_shader",
            GpuReadbackMode::HdrDirectNv12Shader { .. } => "hdr_direct_nv12_shader",
            GpuReadbackMode::VideoProcessor(_) => "video_processor",
            GpuReadbackMode::HdrVideoProcessor { .. } => "hdr_video_processor",
            GpuReadbackMode::HdrBgraStaging { .. } => "hdr_bgra_staging",
            GpuReadbackMode::DirectStaging { .. } => "direct_staging",
        }
    }

    fn pending_readback(&self, slot: usize, inv_sdr_white: f32) -> PendingReadback {
        let (pixel_format, is_fp16) = match &self.mode {
            GpuReadbackMode::DirectNv12Shader(_) | GpuReadbackMode::HdrDirectNv12Shader { .. } => {
                (PixelFormat::Nv12, false)
            }
            GpuReadbackMode::DirectStaging { is_hdr_fp16 } => {
                (PixelFormat::Bgra, *is_hdr_fp16)
            }
            GpuReadbackMode::HdrBgraStaging { .. } => (PixelFormat::Bgra, false),
            GpuReadbackMode::VideoProcessor(vp) => (vp.out_format, false),
            GpuReadbackMode::HdrVideoProcessor { vp, .. } => (vp.out_format, false),
        };
        PendingReadback {
            slot,
            width: self.out_w,
            height: self.out_h,
            pixel_format,
            is_fp16,
            inv_sdr_white,
        }
    }
}

struct ReadbackRing {
    slots: Vec<ReadbackSlot>,
    free_slots: Vec<usize>,
    pending: VecDeque<PendingReadback>,
}

pub(crate) struct PipelineState {
    pipeline: GpuReadbackPipeline,
    ring: ReadbackRing,
}

impl PipelineState {
    pub(crate) fn has_free_slot(&self) -> bool {
        !self.ring.free_slots.is_empty()
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.ring.pending.is_empty()
    }

    pub(crate) fn pop_free_slot(&mut self) -> Option<usize> {
        self.ring.free_slots.pop()
    }

    pub(crate) fn push_free_slot(&mut self, slot: usize) {
        self.ring.free_slots.push(slot);
    }

    /// 上游源纹理先拷贝到该槽位独享的 GPU 快照纹理，随后立刻可以释放采集帧。
    pub(crate) fn copy_source_to_slot(
        &self,
        context: &ID3D11DeviceContext,
        source_tex: &ID3D11Texture2D,
        slot: usize,
    ) -> bool {
        let entry = &self.ring.slots[slot];
        let target = match &entry.targets {
            SlotGpuTargets::DirectNv12Shader { input_tex, .. }
            | SlotGpuTargets::VideoProcessor { input_tex, .. } => input_tex,
            SlotGpuTargets::HdrDirectNv12Shader { hdr_input_tex, .. }
            | SlotGpuTargets::HdrVideoProcessor { hdr_input_tex, .. }
            | SlotGpuTargets::HdrBgraStaging { hdr_input_tex, .. } => hdr_input_tex,
            SlotGpuTargets::DirectStaging => &entry.staging_tex,
        };
        copy_texture_resource(context, target, source_tex)
    }

    /// 提交该槽位的 GPU 缩放/色调映射/拷贝到 staging；只入队命令，由后续非阻塞 Map 收集结果。
    pub(crate) fn finish_slot_gpu_readback(
        &self,
        context: &ID3D11DeviceContext,
        slot: usize,
        inv_sdr_white: f32,
    ) -> bool {
        let entry = &self.ring.slots[slot];
        match (&self.pipeline.mode, &entry.targets) {
            (
                GpuReadbackMode::DirectNv12Shader(nv12),
                SlotGpuTargets::DirectNv12Shader {
                    input_srv,
                    nv12_tex,
                    y_rtv,
                    uv_rtv,
                    ..
                },
            ) => nv12.render_to_staging(
                context,
                input_srv,
                y_rtv,
                uv_rtv,
                nv12_tex,
                &entry.staging_tex,
                self.pipeline.out_w,
                self.pipeline.out_h,
            ),
            (
                GpuReadbackMode::HdrDirectNv12Shader { tonemapper, nv12 },
                SlotGpuTargets::HdrDirectNv12Shader {
                    hdr_srv,
                    tonemap_rtv,
                    srgb_srv,
                    nv12_tex,
                    y_rtv,
                    uv_rtv,
                    ..
                },
            ) => {
                tonemapper
                    .render(
                        context,
                        hdr_srv,
                        tonemap_rtv,
                        self.pipeline.src_w,
                        self.pipeline.src_h,
                        inv_sdr_white,
                    )
                    .is_ok()
                    && nv12.render_to_staging(
                        context,
                        srgb_srv,
                        y_rtv,
                        uv_rtv,
                        nv12_tex,
                        &entry.staging_tex,
                        self.pipeline.out_w,
                        self.pipeline.out_h,
                    )
            }
            (
                GpuReadbackMode::VideoProcessor(vp),
                SlotGpuTargets::VideoProcessor {
                    input_view,
                    output_tex,
                    output_view,
                    ..
                },
            ) => vp.run_blt(
                context,
                input_view,
                output_tex,
                output_view,
                &entry.staging_tex,
            ),
            (
                GpuReadbackMode::HdrVideoProcessor { tonemapper, vp },
                SlotGpuTargets::HdrVideoProcessor {
                    hdr_srv,
                    tonemap_rtv,
                    vp_input_view,
                    vp_output_tex,
                    vp_output_view,
                    ..
                },
            ) => {
                tonemapper
                    .render(
                        context,
                        hdr_srv,
                        tonemap_rtv,
                        self.pipeline.src_w,
                        self.pipeline.src_h,
                        inv_sdr_white,
                    )
                    .is_ok()
                    && vp.run_blt(
                        context,
                        vp_input_view,
                        vp_output_tex,
                        vp_output_view,
                        &entry.staging_tex,
                    )
            }
            (
                GpuReadbackMode::HdrBgraStaging { tonemapper },
                SlotGpuTargets::HdrBgraStaging {
                    hdr_srv,
                    bgra_tex,
                    bgra_rtv,
                    ..
                },
            ) => {
                tonemapper
                    .render(
                        context,
                        hdr_srv,
                        bgra_rtv,
                        self.pipeline.src_w,
                        self.pipeline.src_h,
                        inv_sdr_white,
                    )
                    .is_ok()
                    && copy_texture_resource(context, &entry.staging_tex, bgra_tex)
            }
            (GpuReadbackMode::DirectStaging { .. }, SlotGpuTargets::DirectStaging) => true,
            _ => false,
        }
    }

    pub(crate) fn enqueue_pending(&mut self, slot: usize, inv_sdr_white: f32) {
        let pending = self.pipeline.pending_readback(slot, inv_sdr_white);
        self.ring.pending.push_back(pending);
    }
}

#[derive(Clone, Copy)]
struct PendingReadback {
    slot: usize,
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    is_fp16: bool,
    inv_sdr_white: f32,
}

fn create_staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .context("创建 Staging 纹理失败")?;
    }
    tex.ok_or_else(|| anyhow!("CreateTexture2D 未返回 Staging 纹理"))
}

fn create_gpu_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind_flags: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind_flags,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .context("创建 GPU 纹理失败")?;
    }
    tex.ok_or_else(|| anyhow!("CreateTexture2D 未返回 GPU 纹理"))
}

fn try_create_video_processor_shared(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
    dxgi_out_format: DXGI_FORMAT,
    pixel_format: PixelFormat,
) -> Result<VideoProcessorShared> {
    let video_device: ID3D11VideoDevice = device.cast().context("获取 ID3D11VideoDevice 失败")?;
    let video_context: ID3D11VideoContext =
        context.cast().context("获取 ID3D11VideoContext 失败")?;

    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        },
        InputWidth: in_w,
        InputHeight: in_h,
        OutputFrameRate: DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        },
        OutputWidth: out_w,
        OutputHeight: out_h,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    };

    let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
        .context("CreateVideoProcessorEnumerator 失败")?;
    let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
        .context("CreateVideoProcessor 失败")?;

    let src_rect = RECT {
        left: 0,
        top: 0,
        right: in_w as i32,
        bottom: in_h as i32,
    };
    let dst_rect = RECT {
        left: 0,
        top: 0,
        right: out_w as i32,
        bottom: out_h as i32,
    };
    unsafe {
        // 关闭驱动默认视频增强/锐化（AutoProcessingMode），防止黑字边缘产生白色振铃光晕。
        video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
        video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
        video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));

        // 输入：RGB 全范围 (0-255, Nominal_Range bit5:4 = 2)
        let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: 2 << 4,
        };
        video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);

        // 输出：NV12 走 BT.709 Studio (YCbCr_Matrix=1 bit2, Nominal_Range=16..235 bit5:4=1)，BGRA 保持 RGB Full
        let out_cs = if pixel_format == PixelFormat::Nv12 {
            D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (1 << 4),
            }
        } else {
            D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: 2 << 4,
            }
        };
        video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);

        if pixel_format == PixelFormat::Nv12 {
            if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            }
        }
    }

    Ok(VideoProcessorShared {
        video_device,
        video_context,
        processor,
        enumerator,
        dxgi_out_format,
        out_format: pixel_format,
    })
}

fn create_hdr_slot_views(
    device: &ID3D11Device,
    src_w: u32,
    src_h: u32,
    target_bgra_tex: &ID3D11Texture2D,
) -> Result<(
    ID3D11Texture2D,
    ID3D11ShaderResourceView,
    ID3D11RenderTargetView,
)> {
    let hdr_input_tex = create_gpu_texture(
        device,
        src_w,
        src_h,
        DXGI_FORMAT_R16G16B16A16_FLOAT,
        D3D11_BIND_SHADER_RESOURCE.0 as u32,
    )?;
    let mut hdr_srv: Option<ID3D11ShaderResourceView> = None;
    unsafe {
        device
            .CreateShaderResourceView(&hdr_input_tex, None, Some(&mut hdr_srv))
            .context("CreateShaderResourceView 失败")?;
    }
    let mut target_rtv: Option<ID3D11RenderTargetView> = None;
    unsafe {
        device
            .CreateRenderTargetView(target_bgra_tex, None, Some(&mut target_rtv))
            .context("CreateRenderTargetView 失败")?;
    }
    Ok((
        hdr_input_tex,
        hdr_srv.ok_or_else(|| anyhow!("未返回 ShaderResourceView"))?,
        target_rtv.ok_or_else(|| anyhow!("未返回 RenderTargetView"))?,
    ))
}

fn pixel_format_to_dxgi(format: PixelFormat) -> DXGI_FORMAT {
    match format {
        PixelFormat::Nv12 => DXGI_FORMAT_NV12,
        PixelFormat::Bgra | PixelFormat::Rgba => DXGI_FORMAT_B8G8R8A8_UNORM,
    }
}

fn create_slot_targets(
    device: &ID3D11Device,
    pipeline: &GpuReadbackPipeline,
) -> Result<SlotGpuTargets> {
    match &pipeline.mode {
        GpuReadbackMode::DirectNv12Shader(_) => {
            let input_tex = create_gpu_texture(
                device,
                pipeline.src_w,
                pipeline.src_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
            )?;
            let mut input_srv: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                device
                    .CreateShaderResourceView(&input_tex, None, Some(&mut input_srv))
                    .context("CreateShaderResourceView(NV12 input) 失败")?;
            }
            let (nv12_tex, y_rtv, uv_rtv) =
                create_nv12_rtv_pair(device, pipeline.out_w, pipeline.out_h)?;
            Ok(SlotGpuTargets::DirectNv12Shader {
                input_tex,
                input_srv: input_srv.ok_or_else(|| anyhow!("未返回 NV12 input SRV"))?,
                nv12_tex,
                y_rtv,
                uv_rtv,
            })
        }
        GpuReadbackMode::HdrDirectNv12Shader { .. } => {
            let srgb_tex = create_gpu_texture(
                device,
                pipeline.src_w,
                pipeline.src_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            )?;
            let (hdr_input_tex, hdr_srv, tonemap_rtv) =
                create_hdr_slot_views(device, pipeline.src_w, pipeline.src_h, &srgb_tex)?;
            let mut srgb_srv: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                device
                    .CreateShaderResourceView(&srgb_tex, None, Some(&mut srgb_srv))
                    .context("CreateShaderResourceView(HDR sRGB) 失败")?;
            }
            let (nv12_tex, y_rtv, uv_rtv) =
                create_nv12_rtv_pair(device, pipeline.out_w, pipeline.out_h)?;
            Ok(SlotGpuTargets::HdrDirectNv12Shader {
                hdr_input_tex,
                hdr_srv,
                _srgb_tex: srgb_tex,
                tonemap_rtv,
                srgb_srv: srgb_srv.ok_or_else(|| anyhow!("未返回 HDR sRGB SRV"))?,
                nv12_tex,
                y_rtv,
                uv_rtv,
            })
        }
        GpuReadbackMode::VideoProcessor(vp) => {
            let (input_tex, input_view, output_tex, output_view) = vp.create_slot_surfaces(
                device,
                pipeline.src_w,
                pipeline.src_h,
                pipeline.out_w,
                pipeline.out_h,
            )?;
            Ok(SlotGpuTargets::VideoProcessor {
                input_tex,
                input_view,
                output_tex,
                output_view,
            })
        }
        GpuReadbackMode::HdrVideoProcessor { vp, .. } => {
            let (vp_input_tex, vp_input_view, vp_output_tex, vp_output_view) = vp
                .create_slot_surfaces(
                    device,
                    pipeline.src_w,
                    pipeline.src_h,
                    pipeline.out_w,
                    pipeline.out_h,
                )?;
            let (hdr_input_tex, hdr_srv, tonemap_rtv) =
                create_hdr_slot_views(device, pipeline.src_w, pipeline.src_h, &vp_input_tex)?;
            Ok(SlotGpuTargets::HdrVideoProcessor {
                hdr_input_tex,
                hdr_srv,
                tonemap_rtv,
                _vp_input_tex: vp_input_tex,
                vp_input_view,
                vp_output_tex,
                vp_output_view,
            })
        }
        GpuReadbackMode::HdrBgraStaging { .. } => {
            let bgra_tex = create_gpu_texture(
                device,
                pipeline.src_w,
                pipeline.src_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )?;
            let (hdr_input_tex, hdr_srv, bgra_rtv) =
                create_hdr_slot_views(device, pipeline.src_w, pipeline.src_h, &bgra_tex)?;
            Ok(SlotGpuTargets::HdrBgraStaging {
                hdr_input_tex,
                hdr_srv,
                bgra_tex,
                bgra_rtv,
            })
        }
        GpuReadbackMode::DirectStaging { .. } => Ok(SlotGpuTargets::DirectStaging),
    }
}

fn make_pipeline_state(
    device: &ID3D11Device,
    pipeline: GpuReadbackPipeline,
) -> Result<PipelineState> {
    let capacity = pipeline.ring_capacity.max(1);
    let mut slots = Vec::with_capacity(capacity);
    for _ in 0..capacity {
        let staging_tex = create_staging_texture(
            device,
            pipeline.out_w,
            pipeline.out_h,
            pipeline.staging_format,
        )?;
        let targets = create_slot_targets(device, &pipeline)?;
        slots.push(ReadbackSlot {
            staging_tex,
            targets,
        });
    }
    let ring = ReadbackRing {
        slots,
        free_slots: (0..capacity).rev().collect(),
        pending: VecDeque::with_capacity(capacity),
    };
    Ok(PipelineState { pipeline, ring })
}

pub(crate) fn build_direct_staging_state(
    device: &ID3D11Device,
    src_w: u32,
    src_h: u32,
    src_format: DXGI_FORMAT,
) -> Result<PipelineState> {
    let pipeline = GpuReadbackPipeline {
        src_w,
        src_h,
        src_format,
        out_w: src_w,
        out_h: src_h,
        staging_format: src_format,
        ring_capacity: 2,
        mode: GpuReadbackMode::DirectStaging {
            is_hdr_fp16: src_format == DXGI_FORMAT_R16G16B16A16_FLOAT,
        },
    };
    make_pipeline_state(device, pipeline)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ensure_pipeline(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    cache: &mut Option<PipelineState>,
    src_w: u32,
    src_h: u32,
    src_format: DXGI_FORMAT,
    fps: u32,
    max_width: u32,
    tag: &str,
) -> Result<bool> {
    if let Some(p) = cache.as_ref() {
        let p = &p.pipeline;
        if p.src_w == src_w && p.src_h == src_h && p.src_format == src_format {
            return Ok(false);
        }
    }

    let (out_w, out_h) = scaled_capture_size(src_w, src_h, max_width);
    let is_hdr_fp16 = src_format == DXGI_FORMAT_R16G16B16A16_FLOAT;

    // 按优先级尝试构建整套 per-slot 三缓冲 GPU 管线：
    // 优先使用 Direct HLSL NV12 着色器（全分辨率 Y + 居中 2x2 盒式均值 UV，消除 ClearType 彩边），
    // 若老旧驱动不支持 NV12 R8/R8G8 RTV，则自动顺延回退至 ID3D11VideoProcessor -> DirectStaging。
    let built_state: Option<PipelineState> = if is_hdr_fp16 {
        let try_hdr_direct_nv12 = || -> Result<PipelineState> {
            let tonemapper = HdrGpuTonemapper::new(device)?;
            let nv12 = Nv12DirectShader::new(device, src_w, src_h, out_w, out_h)?;
            let pipeline = GpuReadbackPipeline {
                src_w,
                src_h,
                src_format,
                out_w,
                out_h,
                staging_format: DXGI_FORMAT_NV12,
                ring_capacity: 3,
                mode: GpuReadbackMode::HdrDirectNv12Shader { tonemapper, nv12 },
            };
            make_pipeline_state(device, pipeline)
        };

        let try_hdr_vp = |dxgi_fmt: DXGI_FORMAT, pix_fmt: PixelFormat| -> Result<PipelineState> {
            let vp = try_create_video_processor_shared(
                device, context, src_w, src_h, out_w, out_h, fps, dxgi_fmt, pix_fmt,
            )?;
            let tonemapper = HdrGpuTonemapper::new(device)?;
            let pipeline = GpuReadbackPipeline {
                src_w,
                src_h,
                src_format,
                out_w,
                out_h,
                staging_format: pixel_format_to_dxgi(pix_fmt),
                ring_capacity: 3,
                mode: GpuReadbackMode::HdrVideoProcessor { tonemapper, vp },
            };
            make_pipeline_state(device, pipeline)
        };

        try_hdr_direct_nv12()
            .or_else(|_| try_hdr_vp(DXGI_FORMAT_NV12, PixelFormat::Nv12))
            .or_else(|_| try_hdr_vp(DXGI_FORMAT_B8G8R8A8_UNORM, PixelFormat::Bgra))
            .or_else(|_| {
                let tonemapper = HdrGpuTonemapper::new(device)?;
                let pipeline = GpuReadbackPipeline {
                    src_w,
                    src_h,
                    src_format,
                    out_w: src_w,
                    out_h: src_h,
                    staging_format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    ring_capacity: 3,
                    mode: GpuReadbackMode::HdrBgraStaging { tonemapper },
                };
                make_pipeline_state(device, pipeline)
            })
            .ok()
    } else {
        let try_sdr_direct_nv12 = || -> Result<PipelineState> {
            let nv12 = Nv12DirectShader::new(device, src_w, src_h, out_w, out_h)?;
            let pipeline = GpuReadbackPipeline {
                src_w,
                src_h,
                src_format,
                out_w,
                out_h,
                staging_format: DXGI_FORMAT_NV12,
                ring_capacity: 3,
                mode: GpuReadbackMode::DirectNv12Shader(nv12),
            };
            make_pipeline_state(device, pipeline)
        };

        let try_sdr_vp = |dxgi_fmt: DXGI_FORMAT, pix_fmt: PixelFormat| -> Result<PipelineState> {
            let vp = try_create_video_processor_shared(
                device, context, src_w, src_h, out_w, out_h, fps, dxgi_fmt, pix_fmt,
            )?;
            let pipeline = GpuReadbackPipeline {
                src_w,
                src_h,
                src_format,
                out_w,
                out_h,
                staging_format: pixel_format_to_dxgi(pix_fmt),
                ring_capacity: 3,
                mode: GpuReadbackMode::VideoProcessor(vp),
            };
            make_pipeline_state(device, pipeline)
        };

        try_sdr_direct_nv12()
            .or_else(|_| try_sdr_vp(DXGI_FORMAT_NV12, PixelFormat::Nv12))
            .ok()
            .or_else(|| {
                if (out_w, out_h) != (src_w, src_h) {
                    try_sdr_vp(DXGI_FORMAT_B8G8R8A8_UNORM, PixelFormat::Bgra).ok()
                } else {
                    None
                }
            })
    };

    let state = match built_state {
        Some(s) => s,
        None => build_direct_staging_state(device, src_w, src_h, src_format)?,
    };

    tracing::info!(
        backend = tag,
        src_w,
        src_h,
        out_w = state.pipeline.out_w,
        out_h = state.pipeline.out_h,
        mode = state.pipeline.mode_name(),
        ring_capacity = state.pipeline.ring_capacity,
        "GPU 采集管线已建立（每槽位独立中间纹理）"
    );
    *cache = Some(state);
    Ok(true)
}

fn copy_mapped_nv12(
    src_ptr: *const u8,
    row_pitch: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    let y_len = width * height;
    let uv_rows = height / 2;
    let total = y_len + uv_rows * width;
    dst.resize(total, 0);

    if row_pitch == width {
        unsafe {
            let slice = std::slice::from_raw_parts(src_ptr, total);
            dst.copy_from_slice(slice);
        }
        return;
    }

    for y in 0..height {
        unsafe {
            let src_row = std::slice::from_raw_parts(src_ptr.add(y * row_pitch), width);
            dst[y * width..(y + 1) * width].copy_from_slice(src_row);
        }
    }
    let uv_base = height * row_pitch;
    for y in 0..uv_rows {
        unsafe {
            let src_row = std::slice::from_raw_parts(src_ptr.add(uv_base + y * row_pitch), width);
            let dst_off = y_len + y * width;
            dst[dst_off..dst_off + width].copy_from_slice(src_row);
        }
    }
}

fn copy_mapped_bgra(
    src_ptr: *const u8,
    row_pitch: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    let row_bytes = width * 4;
    let total = row_bytes * height;
    dst.resize(total, 0);

    if row_pitch == row_bytes {
        unsafe {
            let slice = std::slice::from_raw_parts(src_ptr, total);
            dst.copy_from_slice(slice);
        }
    } else {
        for y in 0..height {
            unsafe {
                let src_row = std::slice::from_raw_parts(src_ptr.add(y * row_pitch), row_bytes);
                let dst_off = y * row_bytes;
                dst[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
            }
        }
    }
}

const PACING_TOLERANCE: Duration = Duration::from_millis(1);
pub(crate) const IDLE_POLL_TIMEOUT_MS: u32 = 25;

pub(crate) fn pending_poll_timeout_ms(min_interval: Duration) -> u32 {
    // 仅在 GPU 读回在途的 2~4ms 窗口内使用 2ms 短超时及时回收，
    // 避免 8ms 长轮询在 144Hz 屏上引入 ±10ms 采集抖动；无在途帧时仍走 25ms 空闲等待。
    ((min_interval.as_millis() as u32) / 8).clamp(2, 4)
}

pub(crate) fn is_frame_due(now: Instant, next_due: Option<Instant>) -> bool {
    match next_due {
        Some(due) => due.saturating_duration_since(now) <= PACING_TOLERANCE,
        None => true,
    }
}

pub(crate) fn advance_next_due(
    now: Instant,
    next_due: Option<Instant>,
    min_interval: Duration,
) -> Instant {
    match next_due {
        // 相位累加器：固定步长推进 min_interval，使 144Hz 等非 60 整倍数刷新率自动以
        // 2 VSync（13.89ms）与 3 VSync（20.83ms）交替采帧，平均间隔精准对齐 16.67ms（60.0 fps）；
        // 仅当桌面静止落后超过 2 帧周期时才重置到当前时间，避免恢复变化后短时突刺。
        Some(due) if now.saturating_duration_since(due) <= min_interval * 2 => due + min_interval,
        _ => now + min_interval,
    }
}

fn deliver_mailbox_frame(
    mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>,
    cpu_bufs: &mut Vec<Vec<u8>>,
    data: Vec<u8>,
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
) {
    let (lock, cvar) = &**mailbox;
    if let Ok(mut guard) = lock.lock() {
        let stale = guard.latest.take().map(|frame| frame.data);
        guard.latest = Some(DxgiFrame {
            width,
            height,
            data,
            pixel_format,
        });
        if let Some(old) = stale {
            if cpu_bufs.len() < MAX_RECYCLED_CPU_BUFS {
                cpu_bufs.push(old);
            }
        }
        guard.seq = guard.seq.wrapping_add(1);
        cvar.notify_one();
    }
}

/// 尝试以非阻塞方式收集 `pending[idx]` 的 GPU 读回结果，并直接回收比它更老的在途槽位。
///
/// 同一 D3D11 ImmediateContext 上的命令按 FIFO 顺序完成：若 `pending[idx]` 已就绪，
/// 则 `0..idx` 的旧帧也必然已过期且会被 `mailbox` 覆盖，直接跳过 `Map`/`memcpy` 归还槽位。
fn try_drain_at(
    context: &ID3D11DeviceContext,
    state: &mut PipelineState,
    idx: usize,
    mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>,
    cpu_bufs: &mut Vec<Vec<u8>>,
) -> Result<bool> {
    let Some(pending) = state.ring.pending.get(idx).copied() else {
        return Ok(false);
    };
    let staging_tex = state.ring.slots[pending.slot].staging_tex.clone();
    let staging_res: ID3D11Resource = staging_tex.cast().context("转换 staging 纹理失败")?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let map_res = unsafe {
        context.Map(
            Some(&staging_res),
            0,
            D3D11_MAP_READ,
            D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
            Some(&mut mapped),
        )
    };
    if let Err(err) = map_res {
        if err.code() == DXGI_ERROR_WAS_STILL_DRAWING {
            return Ok(false);
        }
        return Err(anyhow!("Map 读回 staging 纹理失败: {err:?}"));
    }
    if mapped.pData.is_null() {
        unsafe {
            context.Unmap(Some(&staging_res), 0);
        }
        return Err(anyhow!("Map 返回空数据指针"));
    }

    let out_w = pending.width as usize;
    let out_h = pending.height as usize;
    let expected_bytes = if pending.is_fp16 {
        out_w.saturating_mul(out_h).saturating_mul(4)
    } else {
        match pending.pixel_format {
            PixelFormat::Nv12 => out_w.saturating_mul(out_h).saturating_mul(3) / 2,
            PixelFormat::Bgra | PixelFormat::Rgba => out_w.saturating_mul(out_h).saturating_mul(4),
        }
    };
    let mut cpu_buf = take_cpu_buffer(mailbox, cpu_bufs, expected_bytes);
    let src_ptr = mapped.pData as *const u8;
    let row_pitch = mapped.RowPitch as usize;
    if pending.is_fp16 {
        let total_mapped = row_pitch.saturating_mul(out_h);
        let mapped_slice = unsafe { std::slice::from_raw_parts(src_ptr, total_mapped) };
        crate::hdr::convert_fp16_frame_to_bgra(
            mapped_slice,
            row_pitch,
            out_w,
            out_h,
            pending.inv_sdr_white,
            &mut cpu_buf,
        );
    } else {
        match pending.pixel_format {
            PixelFormat::Nv12 => copy_mapped_nv12(src_ptr, row_pitch, out_w, out_h, &mut cpu_buf),
            PixelFormat::Bgra | PixelFormat::Rgba => {
                copy_mapped_bgra(src_ptr, row_pitch, out_w, out_h, &mut cpu_buf)
            }
        }
    }
    unsafe {
        context.Unmap(Some(&staging_res), 0);
    }

    for _ in 0..=idx {
        if let Some(done) = state.ring.pending.pop_front() {
            state.ring.free_slots.push(done.slot);
        }
    }
    deliver_mailbox_frame(
        mailbox,
        cpu_bufs,
        cpu_buf,
        pending.width,
        pending.height,
        pending.pixel_format,
    );
    Ok(true)
}

pub(crate) fn drain_ready_readbacks(
    context: &ID3D11DeviceContext,
    state: &mut PipelineState,
    mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>,
    cpu_bufs: &mut Vec<Vec<u8>>,
) -> Result<()> {
    // 从最新在途帧倒序试探：若最新帧已就绪，直接跳过并回收旧帧，避免无效 CPU 拷贝。
    for idx in (0..state.ring.pending.len()).rev() {
        if try_drain_at(context, state, idx, mailbox, cpu_bufs)? {
            break;
        }
    }
    Ok(())
}

/// 环形缓冲全满时，采用可中断的非阻塞轮询等待任意槽位就绪，
/// 彻底避免同步阻塞 `Map(..., 0)` 导致 `Drop::drop` 里的 `join()` 卡死几十到几百毫秒。
pub(crate) fn wait_for_free_slot(
    context: &ID3D11DeviceContext,
    state: &mut PipelineState,
    mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>,
    cpu_bufs: &mut Vec<Vec<u8>>,
    stop_flag: &AtomicBool,
    max_wait: Duration,
) -> Result<bool> {
    let deadline = Instant::now() + max_wait;
    while !state.has_free_slot() {
        if stop_flag.load(Ordering::Acquire) {
            return Ok(false);
        }
        drain_ready_readbacks(context, state, mailbox, cpu_bufs)?;
        if state.has_free_slot() {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(true)
}

fn sleep_interruptible(duration: Duration, stop_flag: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while !stop_flag.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    dev: SendDevice,
    ctx: SendContext,
    out: SendOutput,
    dxgi_dev: SendDxgiDevice,
    dup: SendOutputDuplication,
    device_name: [u16; 32],
    fps: u32,
    max_width: u32,
    min_interval: Duration,
    mailbox: Arc<(Mutex<DxgiMailbox>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
) {
    let _priority_guard = CaptureThreadPriorityGuard::acquire();
    let device = dev.0;
    let context = ctx.0;
    let output = out.0;
    let dxgi_device = dxgi_dev.0;
    let mut duplication: Option<IDXGIOutputDuplication> = Some(dup.0);
    let mut pipeline_state: Option<PipelineState> = None;
    let mut last_gpu_pipeline_err: Option<Instant> = None;
    let mut direct_staging_downgraded_at: Option<Instant> = None;
    let mut next_due: Option<Instant> = None;
    let mut cpu_bufs: Vec<Vec<u8>> = Vec::new();
    let mut sdr_white_scale = query_sdr_white_scale(&device_name);
    let mut last_sdr_white_refresh = Instant::now();
    let pending_poll_ms = pending_poll_timeout_ms(min_interval);

    while !stop_flag.load(Ordering::Acquire) {
        if let Some(state) = pipeline_state.as_mut() {
            if let Err(err) = drain_ready_readbacks(&context, state, &mailbox, &mut cpu_bufs) {
                tracing::warn!(error = %err, "DXGI 异步读回失败，退出 DXGI 采集流");
                break;
            }
            if !state.has_free_slot() {
                match wait_for_free_slot(
                    &context,
                    state,
                    &mailbox,
                    &mut cpu_bufs,
                    &stop_flag,
                    Duration::from_millis(120),
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        if stop_flag.load(Ordering::Acquire) {
                            break;
                        }
                        tracing::warn!("DXGI GPU 读回槽位等待超时，退出 DXGI 采集流");
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "DXGI 读回等待失败，退出 DXGI 采集流");
                        break;
                    }
                }
            }
        }

        let Some(active_dup) = duplication.as_ref() else {
            break;
        };

        let has_pending = pipeline_state
            .as_ref()
            .is_some_and(PipelineState::has_pending);
        // 有在途读回时以 2~4ms 短超时及时回收完成的 staging 帧，压缩采集抖动；无在途时保持 25ms 空闲等待。
        let acquire_timeout_ms = if has_pending {
            pending_poll_ms
        } else {
            IDLE_POLL_TIMEOUT_MS
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        let acquire_res = unsafe {
            active_dup.AcquireNextFrame(acquire_timeout_ms, &mut frame_info, &mut resource)
        };
        if let Err(err) = acquire_res {
            if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                continue;
            }

            // 切分辨率 / HDR 切换 / 瞬态 ACCESS_LOST：先复用现有 D3D11 设备与管线原地重建
            // `IDXGIOutputDuplication`，避免拆毁整套设备并阻塞会话主线程；若 3 次仍失败
            // （如独占全屏游戏或 UAC），再退出交由上层立刻切入 WGC 60fps 采集。
            drop(duplication.take());
            if let Some(state) = pipeline_state.as_mut() {
                let _ = drain_ready_readbacks(&context, state, &mailbox, &mut cpu_bufs);
            }
            let mut recovered = None;
            for delay_ms in [50u64, 100, 150] {
                if !sleep_interruptible(Duration::from_millis(delay_ms), &stop_flag) {
                    break;
                }
                if let Ok(new_dup) = duplicate_output_hdr_aware(&output, &dxgi_device) {
                    recovered = Some(new_dup);
                    break;
                }
            }
            if let Some(new_dup) = recovered {
                tracing::info!(
                    error = ?err.code(),
                    "DXGI Desktop Duplication 原地重建成功（复用 D3D11 设备）"
                );
                duplication = Some(new_dup);
                next_due = None;
                continue;
            }
            tracing::warn!(
                error = ?err.code(),
                "DXGI Desktop Duplication 中断且原地恢复失败，交由上层切换采集源"
            );
            break;
        }

        // Microsoft DXGI Desktop Duplication 规范：LastPresentTime == 0 表示 DWM 尚未提交新桌面图像
        //（常见于仅光标变化或 UAC/切屏刚重建 duplication 时的未初始化全黑表面），绝不可当作有效画面读回。
        let has_update = frame_info.LastPresentTime != 0;
        if !has_update {
            unsafe {
                let _ = active_dup.ReleaseFrame();
            }
            continue;
        }

        let now = Instant::now();
        // 1ms 容差保证 60Hz/120Hz 显示器在 60fps 上限下不会因微秒抖动隔帧丢帧。
        if !is_frame_due(now, next_due) {
            unsafe {
                let _ = active_dup.ReleaseFrame();
            }
            continue;
        }

        let Some(resource) = resource else {
            unsafe {
                let _ = active_dup.ReleaseFrame();
            }
            continue;
        };

        let Ok(source_tex) = resource.cast::<ID3D11Texture2D>() else {
            unsafe {
                let _ = active_dup.ReleaseFrame();
            }
            continue;
        };

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            source_tex.GetDesc(&mut src_desc);
        }
        let src_w = src_desc.Width;
        let src_h = src_desc.Height;
        let src_format = src_desc.Format;
        if src_w == 0 || src_h == 0 {
            unsafe {
                let _ = active_dup.ReleaseFrame();
            }
            continue;
        }

        if src_format == DXGI_FORMAT_R16G16B16A16_FLOAT
            && last_sdr_white_refresh.elapsed() >= Duration::from_secs(2)
        {
            sdr_white_scale = query_sdr_white_scale(&device_name);
            last_sdr_white_refresh = Instant::now();
        }

        // 若此前因持续驱动异常退化到 DirectStaging，5 秒后自动尝试重建 GPU VideoProcessor 管线以恢复高帧率。
        if direct_staging_downgraded_at
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(5))
        {
            pipeline_state = None;
            direct_staging_downgraded_at = None;
        }

        match ensure_pipeline(
            &device,
            &context,
            &mut pipeline_state,
            src_w,
            src_h,
            src_format,
            fps,
            max_width,
            "dxgi",
        ) {
            Ok(rebuilt) => {
                if rebuilt {
                    // 切换分辨率/像素格式时清理旧规格 CPU 缓冲，避免大尺寸 BGRA/FP16 缓冲长期常驻。
                    cpu_bufs.clear();
                    clear_mailbox_recycle_pool(&mailbox);
                }
            }
            Err(_) => {
                unsafe {
                    let _ = active_dup.ReleaseFrame();
                }
                break;
            }
        }

        let Some(state) = pipeline_state.as_mut() else {
            unsafe {
                let _ = active_dup.ReleaseFrame();
            }
            break;
        };
        let Some(slot) = state.pop_free_slot() else {
            unsafe {
                let _ = active_dup.ReleaseFrame();
            }
            continue;
        };

        if !state.copy_source_to_slot(&context, &source_tex, slot) {
            state.push_free_slot(slot);
            // 立刻释放桌面帧，后续提交/读回不再占用 DXGI duplication 帧。
            unsafe {
                let _ = active_dup.ReleaseFrame();
            }
            tracing::warn!("DXGI 源纹理拷贝失败，退出 DXGI 采集流");
            break;
        }
        unsafe {
            let _ = active_dup.ReleaseFrame();
        }

        let inv_sdr_white = 1.0 / sdr_white_scale.max(1.0);
        let gpu_ok = state.finish_slot_gpu_readback(&context, slot, inv_sdr_white);
        if !gpu_ok {
            state.push_free_slot(slot);
            // 首次瞬态 VideoProcessor/Tonemap 失败先尝试重建 GPU 管线，不直接退化到 4K FP16 CPU 读回；
            // 仅当 2 秒内再次失败时才暂时降级为 DirectStaging，并在 5 秒后尝试恢复。
            let repeated_failure =
                last_gpu_pipeline_err.is_some_and(|at| at.elapsed() < Duration::from_secs(2));
            last_gpu_pipeline_err = Some(Instant::now());
            if !repeated_failure {
                tracing::warn!(
                    src_w,
                    src_h,
                    "DXGI GPU 缩放/色调映射瞬态失败，将在下一帧重建 GPU 管线重试"
                );
                pipeline_state = None;
                continue;
            }
            match build_direct_staging_state(&device, src_w, src_h, src_format) {
                Ok(fallback) => {
                    tracing::warn!(
                        src_w,
                        src_h,
                        "DXGI GPU 缩放/色调映射连续失败，暂时回退 DirectStaging"
                    );
                    cpu_bufs.clear();
                    clear_mailbox_recycle_pool(&mailbox);
                    pipeline_state = Some(fallback);
                    direct_staging_downgraded_at = Some(Instant::now());
                }
                Err(err) => {
                    tracing::warn!(error = %err, "DXGI 回退 DirectStaging 失败，退出 DXGI 采集流");
                    break;
                }
            }
            continue;
        }

        // 立刻刷新 D3D11 命令队列：避免静止画面下 Map(DO_NOT_WAIT) 因命令滞留用户态缓冲而空转丢尾帧。
        unsafe {
            context.Flush();
        }
        state.enqueue_pending(slot, inv_sdr_white);
        next_due = Some(advance_next_due(now, next_due, min_interval));
    }

    finish_capture(&mailbox);
}

pub(crate) fn finish_capture(mailbox: &Arc<(Mutex<DxgiMailbox>, Condvar)>) {
    let (lock, cvar) = &**mailbox;
    if let Ok(mut guard) = lock.lock() {
        guard.closed = true;
        guard.recycle_pool.clear();
        cvar.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_accumulator_alternates_2_and_3_vsync_at_144hz_for_60fps() {
        let origin = Instant::now();
        let min_interval = Duration::from_micros(1_000_000 / 60);
        let mut next_due: Option<Instant> = None;
        let mut accepted_vsyncs = Vec::new();

        // 模拟 144Hz 显示器连续 1 秒（144 个 VSync）
        for vsync in 0u64..=144 {
            let now = origin + Duration::from_nanos(vsync * 1_000_000_000 / 144);
            if is_frame_due(now, next_due) {
                accepted_vsyncs.push(vsync);
                next_due = Some(advance_next_due(now, next_due, min_interval));
            }
        }

        // 0..=144 共跨越 1.0s，应采样 61 次（含第 0 帧，即 60 个完整帧间隔）
        assert_eq!(accepted_vsyncs.len(), 61);
        for pair in accepted_vsyncs.windows(2) {
            let delta = pair[1] - pair[0];
            assert!(
                delta == 2 || delta == 3,
                "144Hz 下每帧间隔应严格为 2 或 3 VSync，实际为 {delta}"
            );
        }
    }

    #[test]
    fn phase_accumulator_resets_when_idle_exceeds_two_frames() {
        let origin = Instant::now();
        let min_interval = Duration::from_micros(1_000_000 / 60);
        let due = origin + min_interval;

        // 落后 1.5 帧（未超过 2 帧周期）：保持固定累加 due + min_interval
        let slight_lag = due + Duration::from_millis(25);
        assert_eq!(
            advance_next_due(slight_lag, Some(due), min_interval),
            due + min_interval
        );

        // 桌面静止落后超过 2 帧周期：重置到当前时间 + min_interval
        let idle_wake = due + min_interval * 2 + Duration::from_millis(1);
        assert_eq!(
            advance_next_due(idle_wake, Some(due), min_interval),
            idle_wake + min_interval
        );
    }

    #[test]
    fn pending_poll_timeout_is_tight_for_low_jitter_readback() {
        assert_eq!(pending_poll_timeout_ms(Duration::from_micros(1_000_000 / 60)), 2);
        assert_eq!(pending_poll_timeout_ms(Duration::from_micros(1_000_000 / 30)), 4);
    }

    #[test]
    fn mailbox_recycle_pool_reuses_matching_buffers_and_drops_mismatched() {
        let mailbox = Arc::new((
            Mutex::new(DxgiMailbox {
                latest: None,
                seq: 0,
                closed: false,
                recycle_pool: Vec::new(),
            }),
            Condvar::new(),
        ));
        let mut cpu_bufs = Vec::new();

        let original = vec![42u8; 4096];
        let orig_ptr = original.as_ptr();
        recycle_mailbox_buffer(&mailbox, original);

        let reused = take_cpu_buffer(&mailbox, &mut cpu_bufs, 4096);
        assert_eq!(reused.as_ptr(), orig_ptr, "同规格已消费缓冲必须零分配原址复用");

        // 超大旧分辨率缓冲不应被小分辨率长期保留
        recycle_mailbox_buffer(&mailbox, vec![1u8; 65536]);
        let fresh = take_cpu_buffer(&mailbox, &mut cpu_bufs, 4096);
        assert!(fresh.capacity() >= 4096 && fresh.capacity() <= 8192);
    }

    fn create_test_d3d_device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
        let adapter = unsafe { factory.EnumAdapters1(0) }.ok()?;
        create_d3d_device_for_adapter(&adapter).ok()
    }

    fn run_direct_nv12_pattern(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
        max_width: u32,
        bgra: &[u8],
    ) -> (String, u32, u32, Vec<u8>, Duration) {
        let mut cache: Option<PipelineState> = None;
        ensure_pipeline(
            device,
            context,
            &mut cache,
            src_w,
            src_h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            60,
            max_width,
            "test",
        )
        .expect("ensure_pipeline failed");
        let state = cache.as_mut().expect("pipeline missing");
        let mode = state.pipeline.mode_name().to_string();
        let out_w = state.pipeline.out_w;
        let out_h = state.pipeline.out_h;

        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: src_w,
            Height: src_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast(),
            SysMemPitch: src_w * 4,
            SysMemSlicePitch: 0,
        };
        let mut src_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&src_desc, Some(&init), Some(&mut src_tex))
                .expect("CreateTexture2D(src) failed");
        }
        let src_tex = src_tex.expect("src_tex");

        let t0 = Instant::now();
        let slot = state.pop_free_slot().expect("free slot");
        assert!(state.copy_source_to_slot(context, &src_tex, slot));
        assert!(state.finish_slot_gpu_readback(context, slot, 1.0));
        unsafe {
            context.Flush();
        }

        let staging_res: ID3D11Resource = state.ring.slots[slot]
            .staging_tex
            .cast()
            .expect("staging cast");
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context
                .Map(Some(&staging_res), 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("Map staging failed");
        }
        let mut nv12 = Vec::new();
        copy_mapped_nv12(
            mapped.pData.cast::<u8>(),
            mapped.RowPitch as usize,
            out_w as usize,
            out_h as usize,
            &mut nv12,
        );
        unsafe {
            context.Unmap(Some(&staging_res), 0);
        }
        let elapsed = t0.elapsed();
        (mode, out_w, out_h, nv12, elapsed)
    }

    #[test]
    fn direct_nv12_shader_matches_bt709_and_cancels_cleartype_fringing_on_gpu() {
        let Some((device, context)) = create_test_d3d_device() else {
            return;
        };

        // 64x32 分成 8x32 竖条：黑 / 白 / 灰 / 纯红 / 纯蓝 / ClearType 红青交替竖条
        let (w, h) = (64u32, 32u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let (r, g, b) = match x / 8 {
                    0 => (0u8, 0u8, 0u8),         // 纯黑
                    1 => (255, 255, 255),         // 纯白
                    2 => (128, 128, 128),         // 中性灰
                    3 => (255, 0, 0),             // 纯红
                    4 => (0, 0, 255),             // 纯蓝
                    _ => {
                        // 模拟 Windows ClearType 左右互补彩边（偶数像素偏橙红、奇数像素偏青蓝）
                        if x % 2 == 0 {
                            (255, 160, 65)
                        } else {
                            (65, 160, 255)
                        }
                    }
                };
                let off = ((y * w + x) * 4) as usize;
                bgra[off] = b;
                bgra[off + 1] = g;
                bgra[off + 2] = r;
                bgra[off + 3] = 255;
            }
        }

        let (mode, out_w, out_h, nv12, _) =
            run_direct_nv12_pattern(&device, &context, w, h, 64, &bgra);
        assert_eq!(mode, "direct_nv12_shader");
        assert_eq!((out_w, out_h), (w, h));

        let y_plane = &nv12[..(w * h) as usize];
        let uv_plane = &nv12[(w * h) as usize..];
        let sample_yuv = |x: u32, y: u32| -> (u8, u8, u8) {
            let yv = y_plane[(y * w + x) as usize];
            let uv_off = ((y / 2) * w + (x & !1)) as usize;
            (yv, uv_plane[uv_off], uv_plane[uv_off + 1])
        };

        let check = |label: &str, got: (u8, u8, u8), exp: (u8, u8, u8), tol: i32| {
            assert!(
                (i32::from(got.0) - i32::from(exp.0)).abs() <= tol
                    && (i32::from(got.1) - i32::from(exp.1)).abs() <= tol
                    && (i32::from(got.2) - i32::from(exp.2)).abs() <= tol,
                "{label}: got YUV={got:?}, expected ~{exp:?} (±{tol})"
            );
        };

        check("black", sample_yuv(4, 16), (16, 128, 128), 1);
        check("white", sample_yuv(12, 16), (235, 128, 128), 1);
        check("gray", sample_yuv(20, 16), (126, 128, 128), 1);
        check("red", sample_yuv(28, 16), (63, 102, 240), 2);
        check("blue", sample_yuv(36, 16), (32, 240, 118), 2);
        // ClearType 红/青互补对经居中 2x2 盒式均值后色度必须归零为中性灰 (U=128, V=128)
        let ct_even = sample_yuv(44, 16);
        let ct_odd = sample_yuv(45, 16);
        assert!(
            (i32::from(ct_even.1) - 128).abs() <= 1 && (i32::from(ct_even.2) - 128).abs() <= 1,
            "ClearType 彩边未被居中 2x2 抵消：UV=({}, {})",
            ct_even.1,
            ct_even.2
        );
        // 亮度平面仍应保留 1:1 逐像素细节差异（红/蓝两像素亮度不同）
        assert_ne!(
            ct_even.0, ct_odd.0,
            "1:1 亮度平面必须保留逐像素全分辨率锐度"
        );

        // 同时验证 HDR FP16 管线与 4K -> 1440p 缩放管线均优先走 DirectNv12Shader
        let mut hdr_cache: Option<PipelineState> = None;
        ensure_pipeline(
            &device,
            &context,
            &mut hdr_cache,
            3840,
            2160,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            60,
            2560,
            "test-hdr",
        )
        .expect("HDR ensure_pipeline failed");
        let hdr_state = hdr_cache.as_ref().expect("hdr pipeline");
        assert_eq!(hdr_state.pipeline.mode_name(), "hdr_direct_nv12_shader");
        assert_eq!((hdr_state.pipeline.out_w, hdr_state.pipeline.out_h), (2560, 1440));

        // 实测 4K 1:1 与 4K->1440p GPU 转换耗时
        let bgra_4k = vec![128u8; 3840 * 2160 * 4];
        let (m4k, w4k, h4k, nv12_4k, dt_4k) =
            run_direct_nv12_pattern(&device, &context, 3840, 2160, 3840, &bgra_4k);
        assert_eq!((m4k.as_str(), w4k, h4k), ("direct_nv12_shader", 3840, 2160));
        assert_eq!(nv12_4k[0], 126);
        assert_eq!(nv12_4k[3840 * 2160], 128);
        assert_eq!(nv12_4k[3840 * 2160 + 1], 128);

        let (m2k, w2k, h2k, nv12_2k, dt_2k) =
            run_direct_nv12_pattern(&device, &context, 3840, 2160, 2560, &bgra_4k);
        assert_eq!((m2k.as_str(), w2k, h2k), ("direct_nv12_shader", 2560, 1440));
        assert_eq!(nv12_2k[0], 126);
        assert_eq!(nv12_2k[2560 * 1440], 128);
        assert_eq!(nv12_2k[2560 * 1440 + 1], 128);
        eprintln!(
            "[RX6800 DirectNv12Shader] 4K->4K={dt_4k:?}, 4K->1440p={dt_2k:?}, mode={m4k}/{m2k}"
        );
    }
}
