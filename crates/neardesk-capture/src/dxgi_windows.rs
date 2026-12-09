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
use std::mem::ManuallyDrop;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIDevice, IDXGIOutput,
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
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

struct DxgiMailbox {
    latest: Option<DxgiFrame>,
    spare: Vec<u8>,
    seq: u64,
    closed: bool,
}

pub struct DxgiRecorder {
    mailbox: Arc<(Mutex<DxgiMailbox>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

struct SendOutputDuplication(IDXGIOutputDuplication);
struct SendDevice(ID3D11Device);
struct SendContext(ID3D11DeviceContext);

// SAFETY: D3D11 设备/上下文和 DXGI duplication 接口仅在初始化后移交到专用采集线程内独占调用。
unsafe impl Send for SendOutputDuplication {}
unsafe impl Send for SendDevice {}
unsafe impl Send for SendContext {}

fn create_d3d_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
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

fn find_matching_output(adapter: &IDXGIAdapter, info: &DisplayInfo) -> Result<IDXGIOutput> {
    let mut first_output: Option<IDXGIOutput> = None;
    let mut idx = 0u32;
    loop {
        let Ok(output) = (unsafe { adapter.EnumOutputs(idx) }) else {
            break;
        };
        idx += 1;
        if let Ok(desc) = unsafe { output.GetDesc() } {
            let r = desc.DesktopCoordinates;
            let w = (r.right - r.left).max(0) as u32;
            let h = (r.bottom - r.top).max(0) as u32;
            if r.left == info.x && r.top == info.y && w == info.width && h == info.height {
                return Ok(output);
            }
            if first_output.is_none() {
                first_output = Some(output);
            }
        } else if first_output.is_none() {
            first_output = Some(output);
        }
    }
    first_output.ok_or_else(|| anyhow!("未找到可用的 DXGI 显示输出"))
}

impl DxgiRecorder {
    pub fn start(info: &DisplayInfo, fps: u32, max_width: u32) -> Result<Self> {
        let (d3d_device, d3d_context) = create_d3d_device()?;
        let dxgi_device: IDXGIDevice = d3d_device.cast().context("转换 IDXGIDevice 失败")?;
        let adapter = unsafe { dxgi_device.GetAdapter() }.context("获取 DXGI Adapter 失败")?;
        let output = find_matching_output(&adapter, info)?;
        let output1: IDXGIOutput1 = output.cast().context("转换 IDXGIOutput1 失败")?;
        let duplication = unsafe { output1.DuplicateOutput(&dxgi_device) }
            .context("DXGI DuplicateOutput 失败")?;

        let mailbox = Arc::new((
            Mutex::new(DxgiMailbox {
                latest: None,
                spare: Vec::new(),
                seq: 0,
                closed: false,
            }),
            Condvar::new(),
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mailbox_bg = mailbox.clone();
        let stop_bg = stop_flag.clone();
        let clamped_fps = fps.clamp(1, 60);
        let min_interval = Duration::from_micros(1_000_000 / u64::from(clamped_fps));

        let send_dup = SendOutputDuplication(duplication);
        let send_dev = SendDevice(d3d_device);
        let send_ctx = SendContext(d3d_context);

        let worker = std::thread::Builder::new()
            .name("neardesk-dxgi-cap".into())
            .spawn(move || {
                capture_loop(
                    send_dev,
                    send_ctx,
                    send_dup,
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
        let deadline = Instant::now() + wait;
        let (lock, cvar) = &*self.mailbox;
        let mut guard = lock.lock().map_err(|_| anyhow!("DXGI 帧邮箱锁异常"))?;

        while guard.seq == last_seq && !guard.closed {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_guard, timeout) = cvar
                .wait_timeout(guard, deadline - now)
                .map_err(|_| anyhow!("DXGI 条件变量等待异常"))?;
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

enum GpuReadbackMode {
    VideoProcessor {
        video_context: ID3D11VideoContext,
        processor: ID3D11VideoProcessor,
        _enumerator: ID3D11VideoProcessorEnumerator,
        input_tex: ID3D11Texture2D,
        input_view: ID3D11VideoProcessorInputView,
        output_tex: ID3D11Texture2D,
        output_view: ID3D11VideoProcessorOutputView,
        staging_tex: ID3D11Texture2D,
        out_format: PixelFormat,
    },
    DirectStaging {
        staging_tex: ID3D11Texture2D,
    },
}

struct GpuReadbackPipeline {
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    mode: GpuReadbackMode,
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
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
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

fn try_create_video_processor_mode(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
    dxgi_out_format: DXGI_FORMAT,
    pixel_format: PixelFormat,
) -> Result<GpuReadbackMode> {
    let video_device: ID3D11VideoDevice = device.cast().context("获取 ID3D11VideoDevice 失败")?;
    let video_context: ID3D11VideoContext =
        context.cast().context("获取 ID3D11VideoContext 失败")?;

    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        },
        InputWidth: src_w,
        InputHeight: src_h,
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

    let input_tex = create_gpu_texture(device, src_w, src_h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
    let output_tex = create_gpu_texture(device, out_w, out_h, dxgi_out_format)?;
    let staging_tex = create_staging_texture(device, out_w, out_h, dxgi_out_format)?;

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
        video_device
            .CreateVideoProcessorInputView(&in_res, &enumerator, &in_desc, Some(&mut input_view))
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
        video_device
            .CreateVideoProcessorOutputView(&out_res, &enumerator, &out_desc, Some(&mut output_view))
            .context("CreateVideoProcessorOutputView 失败")?;
    }
    let output_view = output_view.ok_or_else(|| anyhow!("未返回 VideoProcessorOutputView"))?;

    let src_rect = RECT {
        left: 0,
        top: 0,
        right: src_w as i32,
        bottom: src_h as i32,
    };
    let dst_rect = RECT {
        left: 0,
        top: 0,
        right: out_w as i32,
        bottom: out_h as i32,
    };
    unsafe {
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

    Ok(GpuReadbackMode::VideoProcessor {
        video_context,
        processor,
        _enumerator: enumerator,
        input_tex,
        input_view,
        output_tex,
        output_view,
        staging_tex,
        out_format: pixel_format,
    })
}

fn ensure_pipeline(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    cache: &mut Option<GpuReadbackPipeline>,
    src_w: u32,
    src_h: u32,
    fps: u32,
    max_width: u32,
) -> Result<()> {
    if let Some(p) = cache.as_ref() {
        if p.src_w == src_w && p.src_h == src_h {
            return Ok(());
        }
    }

    let (out_w, out_h) = scaled_capture_size(src_w, src_h, max_width);
    // 优先级 1：GPU D3D11 VideoProcessor 直接缩放并输出 BT.709 NV12。
    let mode = if let Ok(vp_nv12) = try_create_video_processor_mode(
        device,
        context,
        src_w,
        src_h,
        out_w,
        out_h,
        fps,
        DXGI_FORMAT_NV12,
        PixelFormat::Nv12,
    ) {
        vp_nv12
    } else if (out_w, out_h) != (src_w, src_h) {
        // 优先级 2：若驱动不支持 VideoProcessor NV12，在需要缩小时先 GPU 缩放到目标 BGRA 尺寸。
        match try_create_video_processor_mode(
            device,
            context,
            src_w,
            src_h,
            out_w,
            out_h,
            fps,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            PixelFormat::Bgra,
        ) {
            Ok(vp_bgra) => vp_bgra,
            Err(_) => GpuReadbackMode::DirectStaging {
                staging_tex: create_staging_texture(
                    device,
                    src_w,
                    src_h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                )?,
            },
        }
    } else {
        GpuReadbackMode::DirectStaging {
            staging_tex: create_staging_texture(
                device,
                src_w,
                src_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            )?,
        }
    };

    let (actual_w, actual_h) = match &mode {
        GpuReadbackMode::VideoProcessor { .. } => (out_w, out_h),
        GpuReadbackMode::DirectStaging { .. } => (src_w, src_h),
    };

    *cache = Some(GpuReadbackPipeline {
        src_w,
        src_h,
        out_w: actual_w,
        out_h: actual_h,
        mode,
    });
    Ok(())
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

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    dev: SendDevice,
    ctx: SendContext,
    dup: SendOutputDuplication,
    fps: u32,
    max_width: u32,
    min_interval: Duration,
    mailbox: Arc<(Mutex<DxgiMailbox>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
) {
    let device = dev.0;
    let context = ctx.0;
    let duplication = dup.0;
    let mut pipeline: Option<GpuReadbackPipeline> = None;
    let mut last_frame_at: Option<Instant> = None;
    let mut work_buf: Vec<u8> = Vec::new();

    while !stop_flag.load(Ordering::Acquire) {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        let acquire_res = unsafe { duplication.AcquireNextFrame(50, &mut frame_info, &mut resource) };
        if let Err(err) = acquire_res {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                continue;
            }
            break;
        }

        let has_update = frame_info.LastPresentTime != 0 || frame_info.AccumulatedFrames > 0;
        if !has_update {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            continue;
        }

        let now = Instant::now();
        if let Some(prev) = last_frame_at {
            // 1ms 容差保证 60Hz 显示器在 60fps 上限下不会因微秒抖动隔帧丢帧。
            if now.saturating_duration_since(prev) + Duration::from_millis(1) < min_interval {
                unsafe {
                    let _ = duplication.ReleaseFrame();
                }
                continue;
            }
        }

        let Some(resource) = resource else {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            continue;
        };

        let Ok(source_tex) = resource.cast::<ID3D11Texture2D>() else {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            continue;
        };

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            source_tex.GetDesc(&mut src_desc);
        }
        let src_w = src_desc.Width;
        let src_h = src_desc.Height;
        if src_w == 0 || src_h == 0 {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            continue;
        }

        if ensure_pipeline(&device, &context, &mut pipeline, src_w, src_h, fps, max_width).is_err()
        {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            break;
        }

        let Some(pipe) = pipeline.as_ref() else {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            break;
        };

        let gpu_target_tex = match &pipe.mode {
            GpuReadbackMode::VideoProcessor { input_tex, .. } => input_tex,
            GpuReadbackMode::DirectStaging { staging_tex } => staging_tex,
        };

        let copy_in_ok = unsafe {
            let dst_res: Result<ID3D11Resource, _> = gpu_target_tex.cast();
            let src_res: Result<ID3D11Resource, _> = source_tex.cast();
            if let (Ok(dst_r), Ok(src_r)) = (dst_res, src_res) {
                context.CopyResource(Some(&dst_r), Some(&src_r));
                true
            } else {
                false
            }
        };
        // 立刻释放桌面帧，避免在后续 GPU Blt 与 CPU Map 期间阻塞 DWM 合成下一帧。
        unsafe {
            let _ = duplication.ReleaseFrame();
        }
        if !copy_in_ok {
            break;
        }

        let (staging_tex, out_format, out_w, out_h, vp_ok) = match &pipe.mode {
            GpuReadbackMode::VideoProcessor {
                video_context,
                processor,
                input_view,
                output_tex,
                output_view,
                staging_tex,
                out_format,
                ..
            } => {
                let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: ManuallyDrop::new(Some(input_view.clone())),
                    ..Default::default()
                }];
                let blt_res = unsafe {
                    video_context.VideoProcessorBlt(processor, output_view, 0, &streams)
                };
                // SAFETY: D3D11_VIDEO_PROCESSOR_STREAM 内部使用 ManuallyDrop，必须在 VideoProcessorBlt 后显式释放以防 COM 引用泄漏。
                unsafe {
                    ManuallyDrop::drop(&mut streams[0].pInputSurface);
                }
                if blt_res.is_ok() {
                    if let (Ok(dst_r), Ok(src_r)) = (
                        staging_tex.cast::<ID3D11Resource>(),
                        output_tex.cast::<ID3D11Resource>(),
                    ) {
                        unsafe {
                            context.CopyResource(Some(&dst_r), Some(&src_r));
                        }
                        (staging_tex, *out_format, pipe.out_w, pipe.out_h, true)
                    } else {
                        (staging_tex, *out_format, pipe.out_w, pipe.out_h, false)
                    }
                } else {
                    (staging_tex, *out_format, pipe.out_w, pipe.out_h, false)
                }
            }
            GpuReadbackMode::DirectStaging { staging_tex } => {
                (staging_tex, PixelFormat::Bgra, pipe.out_w, pipe.out_h, true)
            }
        };

        if !vp_ok {
            // 若驱动运行时 VideoProcessorBlt 失败，下轮重构并回退到 DirectStaging 保持推流不断。
            if let Ok(fallback) = create_staging_texture(
                &device,
                src_w,
                src_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            ) {
                pipeline = Some(GpuReadbackPipeline {
                    src_w,
                    src_h,
                    out_w: src_w,
                    out_h: src_h,
                    mode: GpuReadbackMode::DirectStaging {
                        staging_tex: fallback,
                    },
                });
            }
            continue;
        }

        let Ok(staging_res) = staging_tex.cast::<ID3D11Resource>() else {
            break;
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let map_res =
            unsafe { context.Map(Some(&staging_res), 0, D3D11_MAP_READ, 0, Some(&mut mapped)) };
        if map_res.is_err() || mapped.pData.is_null() {
            continue;
        }

        let src_ptr = mapped.pData as *const u8;
        let row_pitch = mapped.RowPitch as usize;
        match out_format {
            PixelFormat::Nv12 => {
                copy_mapped_nv12(src_ptr, row_pitch, out_w as usize, out_h as usize, &mut work_buf)
            }
            PixelFormat::Bgra | PixelFormat::Rgba => {
                copy_mapped_bgra(src_ptr, row_pitch, out_w as usize, out_h as usize, &mut work_buf)
            }
        }
        unsafe {
            context.Unmap(Some(&staging_res), 0);
        }

        last_frame_at = Some(now);
        let (lock, cvar) = &*mailbox;
        if let Ok(mut guard) = lock.lock() {
            let prev = guard.latest.take().map(|f| f.data);
            let delivered = std::mem::replace(
                &mut work_buf,
                prev.unwrap_or_else(|| guard.spare.split_off(0)),
            );
            guard.latest = Some(DxgiFrame {
                width: out_w,
                height: out_h,
                data: delivered,
                pixel_format: out_format,
            });
            guard.seq = guard.seq.wrapping_add(1);
            cvar.notify_one();
        }
    }

    let (lock, cvar) = &*mailbox;
    if let Ok(mut guard) = lock.lock() {
        guard.closed = true;
        cvar.notify_all();
    }
}
