//! Windows Graphics Capture (WGC) 60fps GPU 流式采集器。
//!
//! 作为 DXGI Desktop Duplication 的高速 Tier-2 GPU 备份采集源：
//! 1. 在独占全屏 / 硬件独立翻转（Independent Flip / MPO）/ 跨适配器双显卡笔记本等
//!    DXGI Desktop Duplication 中断或不可用的游戏场景下，直接接管为全 GPU 60fps 采集，
//!    避免掉回慢速命名管道 / GDI 截图轮询。
//! 2. 复用 `dxgi_windows` 的 per-slot 三缓冲 GPU `VideoProcessor` NV12 管线与相位累加节拍器，
//!    稳态零额外内存拷贝、零阻塞式 `Map`。

use crate::dxgi_windows::{
    advance_next_due, build_direct_staging_state, clear_mailbox_recycle_pool,
    create_d3d_device_for_adapter, drain_ready_readbacks, ensure_pipeline,
    find_matching_adapter_and_output, finish_capture, is_frame_due, pending_poll_timeout_ms,
    recycle_mailbox_buffer, wait_for_free_slot, wait_mailbox, CaptureThreadPriorityGuard,
    DxgiMailbox, DxgiWaitResult, PipelineState, IDLE_POLL_TIMEOUT_MS,
};
use crate::DisplayInfo;
use anyhow::{anyhow, Context, Result};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Condvar, Mutex,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

struct WgcSignal {
    frame_ready: bool,
    item_closed: bool,
    stopped: bool,
}

pub struct WgcRecorder {
    mailbox: Arc<(Mutex<DxgiMailbox>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    signal: Arc<(Mutex<WgcSignal>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

struct RoInitGuard {
    should_uninit: bool,
}

impl RoInitGuard {
    fn init() -> Result<Self> {
        const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;
        match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => Ok(Self {
                should_uninit: true,
            }),
            Err(err) if err.code().0 == RPC_E_CHANGED_MODE => Ok(Self {
                should_uninit: false,
            }),
            Err(err) => Err(anyhow!("RoInitialize(RO_INIT_MULTITHREADED) 失败: {err:?}")),
        }
    }
}

impl Drop for RoInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                RoUninitialize();
            }
        }
    }
}

fn create_hardware_d3d_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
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
        .context("D3D11CreateDevice(HARDWARE) 失败")?;

        let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice 未返回设备"))?;
        let context = context.unwrap_or_else(|| {
            device
                .GetImmediateContext()
                .expect("GetImmediateContext 失败")
        });
        Ok((device, context))
    }
}

fn create_wgc_d3d_device(info: &DisplayInfo) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    if let Ok((adapter, _, _)) = find_matching_adapter_and_output(info) {
        if let Ok(pair) = create_d3d_device_for_adapter(&adapter) {
            return Ok(pair);
        }
    }
    create_hardware_d3d_device()
}

impl WgcRecorder {
    pub fn start(info: &DisplayInfo, fps: u32, max_width: u32) -> Result<Self> {
        let mailbox = Arc::new((
            Mutex::new(DxgiMailbox {
                latest: None,
                seq: 0,
                closed: false,
                recycle_pool: Vec::with_capacity(4),
            }),
            Condvar::new(),
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let signal = Arc::new((
            Mutex::new(WgcSignal {
                frame_ready: false,
                item_closed: false,
                stopped: false,
            }),
            Condvar::new(),
        ));

        let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);
        let info_owned = info.clone();
        let clamped_fps = fps.clamp(1, 60);
        let min_interval = Duration::from_micros(1_000_000 / u64::from(clamped_fps));
        let mailbox_bg = mailbox.clone();
        let stop_bg = stop_flag.clone();
        let signal_bg = signal.clone();

        let worker = std::thread::Builder::new()
            .name("neardesk-wgc-cap".into())
            .spawn(move || {
                wgc_worker(
                    info_owned,
                    clamped_fps,
                    max_width,
                    min_interval,
                    mailbox_bg,
                    stop_bg,
                    signal_bg,
                    init_tx,
                );
            })
            .context("创建 WGC 采集线程失败")?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                mailbox,
                stop_flag,
                signal,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(anyhow!("WGC 采集线程初始化前意外退出"))
            }
        }
    }

    pub fn wait_next(&self, last_seq: u64, wait: Duration) -> Result<DxgiWaitResult> {
        wait_mailbox(&self.mailbox, last_seq, wait)
    }

    pub fn recycle_buffer(&self, buf: Vec<u8>) {
        recycle_mailbox_buffer(&self.mailbox, buf);
    }
}

impl Drop for WgcRecorder {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.signal;
            if let Ok(mut guard) = lock.lock() {
                guard.stopped = true;
                cvar.notify_all();
            }
        }
        let (_, mailbox_cvar) = &*self.mailbox;
        mailbox_cvar.notify_all();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn wgc_worker(
    info: DisplayInfo,
    fps: u32,
    max_width: u32,
    min_interval: Duration,
    mailbox: Arc<(Mutex<DxgiMailbox>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    signal: Arc<(Mutex<WgcSignal>, Condvar)>,
    init_tx: mpsc::SyncSender<Result<()>>,
) {
    let setup = (|| -> Result<(
        RoInitGuard,
        ID3D11Device,
        ID3D11DeviceContext,
        IDirect3DDevice,
        GraphicsCaptureItem,
        Direct3D11CaptureFramePool,
        GraphicsCaptureSession,
        windows::Graphics::SizeInt32,
        i64,
        i64,
    )> {
        let ro_guard = RoInitGuard::init()?;
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err(anyhow!("当前系统不支持 Windows Graphics Capture"));
        }

        let center = POINT {
            x: info.x.saturating_add((info.width / 2) as i32),
            y: info.y.saturating_add((info.height / 2) as i32),
        };
        let hmonitor = unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST) };
        if hmonitor.is_invalid() {
            return Err(anyhow!(
                "MonitorFromPoint 未找到目标显示器 {} ({},{})",
                info.name,
                info.x,
                info.y
            ));
        }

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("获取 IGraphicsCaptureItemInterop 失败")?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmonitor) }
            .context("WGC CreateForMonitor 失败")?;
        let initial_size = item.Size().context("获取 WGC 捕获目标尺寸失败")?;
        if initial_size.Width <= 0 || initial_size.Height <= 0 {
            return Err(anyhow!(
                "WGC 捕获目标尺寸无效: {}x{}",
                initial_size.Width,
                initial_size.Height
            ));
        }

        let (d3d_device, d3d_context) = create_wgc_d3d_device(&info)?;
        // CreateFreeThreaded 的内部帧池线程会并发访问同一 D3D11 设备，必须开启多线程保护。
        if let Ok(mt) = d3d_device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let dxgi_device: IDXGIDevice = d3d_device.cast().context("转换 IDXGIDevice 失败")?;
        let _ = unsafe { dxgi_device.SetGPUThreadPriority(1) };

        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .context("CreateDirect3D11DeviceFromDXGIDevice 失败")?;
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .context("转换 WinRT IDirect3DDevice 失败")?;

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            3,
            initial_size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded 失败")?;

        let signal_frame = signal.clone();
        let frame_token = frame_pool
            .FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                move |_sender, _args| {
                    let (lock, cvar) = &*signal_frame;
                    if let Ok(mut guard) = lock.lock() {
                        guard.frame_ready = true;
                        cvar.notify_one();
                    }
                    Ok(())
                },
            ))
            .context("注册 WGC FrameArrived 回调失败")?;

        let signal_closed = signal.clone();
        let closed_token = item
            .Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
                move |_sender, _args| {
                    let (lock, cvar) = &*signal_closed;
                    if let Ok(mut guard) = lock.lock() {
                        guard.item_closed = true;
                        cvar.notify_all();
                    }
                    Ok(())
                },
            ))
            .context("注册 WGC Closed 回调失败")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("WGC CreateCaptureSession 失败")?;
        // Windows 11 / Windows 10 2104+ 支持关闭黄色捕获边框；旧系统返回 E_NOINTERFACE 时静默忽略。
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(true);
        session.StartCapture().context("WGC StartCapture 失败")?;

        Ok((
            ro_guard,
            d3d_device,
            d3d_context,
            winrt_device,
            item,
            frame_pool,
            session,
            initial_size,
            frame_token,
            closed_token,
        ))
    })();

    let (
        _ro_guard,
        device,
        context,
        winrt_device,
        item,
        frame_pool,
        session,
        mut pool_size,
        frame_token,
        closed_token,
    ) = match setup {
        Ok(res) => {
            tracing::info!(
                display_id = info.id,
                display_name = %info.name,
                width = res.7.Width,
                height = res.7.Height,
                "WGC (Windows Graphics Capture) 60fps GPU 采集已启动"
            );
            let _ = init_tx.send(Ok(()));
            res
        }
        Err(err) => {
            let _ = init_tx.send(Err(err));
            finish_capture(&mailbox);
            return;
        }
    };

    let _priority_guard = CaptureThreadPriorityGuard::acquire();
    let mut pipeline_state: Option<PipelineState> = None;
    let mut last_gpu_pipeline_err: Option<Instant> = None;
    let mut direct_staging_downgraded_at: Option<Instant> = None;
    let mut next_due: Option<Instant> = None;
    let mut cpu_bufs: Vec<Vec<u8>> = Vec::new();
    let pending_poll_wait = Duration::from_millis(u64::from(pending_poll_timeout_ms(min_interval)));
    let idle_wait = Duration::from_millis(u64::from(IDLE_POLL_TIMEOUT_MS));

    while !stop_flag.load(Ordering::Acquire) {
        if let Some(state) = pipeline_state.as_mut() {
            if let Err(err) = drain_ready_readbacks(&context, state, &mailbox, &mut cpu_bufs) {
                tracing::warn!(error = %err, "WGC 异步读回失败，退出 WGC 采集流");
                break;
            }
        }

        let has_pending = pipeline_state
            .as_ref()
            .is_some_and(PipelineState::has_pending);
        let wait_timeout = if has_pending {
            pending_poll_wait
        } else {
            idle_wait
        };

        let (item_closed, stopped) = {
            let (lock, cvar) = &*signal;
            let Ok(mut guard) = lock.lock() else {
                break;
            };
            if !guard.frame_ready && !guard.item_closed && !guard.stopped {
                let Ok((next_guard, _)) = cvar.wait_timeout(guard, wait_timeout) else {
                    break;
                };
                guard = next_guard;
            }
            guard.frame_ready = false;
            (guard.item_closed, guard.stopped)
        };

        if item_closed || stopped || stop_flag.load(Ordering::Acquire) {
            break;
        }

        // 只保留帧池中最新的一帧，丢弃堆积的旧帧以保持最低延迟。
        let mut latest_frame: Option<Direct3D11CaptureFrame> = None;
        while let Ok(next_frame) = frame_pool.TryGetNextFrame() {
            latest_frame = Some(next_frame);
        }
        let Some(frame) = latest_frame else {
            continue;
        };

        if let Ok(content_size) = frame.ContentSize() {
            if content_size.Width > 0
                && content_size.Height > 0
                && (content_size.Width != pool_size.Width
                    || content_size.Height != pool_size.Height)
            {
                drop(frame);
                if frame_pool
                    .Recreate(
                        &winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        3,
                        content_size,
                    )
                    .is_ok()
                {
                    pool_size = content_size;
                    pipeline_state = None;
                    cpu_bufs.clear();
                    clear_mailbox_recycle_pool(&mailbox);
                    tracing::info!(
                        width = pool_size.Width,
                        height = pool_size.Height,
                        "WGC 捕获分辨率变化，已重建帧池"
                    );
                    continue;
                } else {
                    tracing::warn!("WGC 帧池 Recreate 失败，退出 WGC 采集流");
                    break;
                }
            }
        }

        let now = Instant::now();
        if !is_frame_due(now, next_due) {
            drop(frame);
            continue;
        }

        if let Some(state) = pipeline_state.as_mut() {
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
                        drop(frame);
                        if stop_flag.load(Ordering::Acquire) {
                            break;
                        }
                        tracing::warn!("WGC GPU 读回槽位等待超时，退出 WGC 采集流");
                        break;
                    }
                    Err(err) => {
                        drop(frame);
                        tracing::warn!(error = %err, "WGC 读回等待失败，退出 WGC 采集流");
                        break;
                    }
                }
            }
        }

        let source_tex: ID3D11Texture2D = match frame
            .Surface()
            .and_then(|s| s.cast::<IDirect3DDxgiInterfaceAccess>())
            .and_then(|access| unsafe { access.GetInterface::<ID3D11Texture2D>() })
        {
            Ok(tex) => tex,
            Err(_) => {
                drop(frame);
                continue;
            }
        };

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            source_tex.GetDesc(&mut src_desc);
        }
        let src_w = src_desc.Width;
        let src_h = src_desc.Height;
        let src_format = src_desc.Format;
        if src_w == 0 || src_h == 0 {
            drop(frame);
            continue;
        }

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
            "wgc",
        ) {
            Ok(rebuilt) => {
                if rebuilt {
                    cpu_bufs.clear();
                    clear_mailbox_recycle_pool(&mailbox);
                }
            }
            Err(_) => {
                drop(frame);
                break;
            }
        }

        let Some(state) = pipeline_state.as_mut() else {
            drop(frame);
            break;
        };
        let Some(slot) = state.pop_free_slot() else {
            drop(frame);
            continue;
        };

        if !state.copy_source_to_slot(&context, &source_tex, slot) {
            state.push_free_slot(slot);
            drop(frame);
            tracing::warn!("WGC 源纹理拷贝失败，退出 WGC 采集流");
            break;
        }
        // 源纹理已拷贝至该槽位独享的 GPU 纹理，立刻归还 WGC 帧池缓冲。
        drop(frame);

        let gpu_ok = state.finish_slot_gpu_readback(&context, slot, 1.0);
        if !gpu_ok {
            state.push_free_slot(slot);
            let repeated_failure =
                last_gpu_pipeline_err.is_some_and(|at| at.elapsed() < Duration::from_secs(2));
            last_gpu_pipeline_err = Some(Instant::now());
            if !repeated_failure {
                tracing::warn!(
                    src_w,
                    src_h,
                    "WGC GPU 缩放瞬态失败，将在下一帧重建 GPU 管线重试"
                );
                pipeline_state = None;
                continue;
            }
            match build_direct_staging_state(&device, src_w, src_h, src_format) {
                Ok(fallback) => {
                    tracing::warn!(src_w, src_h, "WGC GPU 缩放连续失败，暂时回退 DirectStaging");
                    cpu_bufs.clear();
                    clear_mailbox_recycle_pool(&mailbox);
                    pipeline_state = Some(fallback);
                    direct_staging_downgraded_at = Some(Instant::now());
                }
                Err(err) => {
                    tracing::warn!(error = %err, "WGC 回退 DirectStaging 失败，退出 WGC 采集流");
                    break;
                }
            }
            continue;
        }

        unsafe {
            context.Flush();
        }
        state.enqueue_pending(slot, 1.0);
        next_due = Some(advance_next_due(now, next_due, min_interval));
    }

    let _ = frame_pool.RemoveFrameArrived(frame_token);
    let _ = item.RemoveClosed(closed_token);
    let _ = session.Close();
    let _ = frame_pool.Close();
    finish_capture(&mailbox);
}
