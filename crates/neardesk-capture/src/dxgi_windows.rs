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
    ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_DRIVER_TYPE_HARDWARE,
};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11DepthStencilView,
    ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11Resource, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_MAP_READ, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VIEWPORT,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIDevice, IDXGIOutput,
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

fn find_matching_output(adapter: &IDXGIAdapter, info: &DisplayInfo) -> Result<(IDXGIOutput, [u16; 32])> {
    let mut first_output: Option<(IDXGIOutput, [u16; 32])> = None;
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
                return Ok((output, desc.DeviceName));
            }
            if first_output.is_none() {
                first_output = Some((output, desc.DeviceName));
            }
        } else if first_output.is_none() {
            first_output = Some((output, [0u16; 32]));
        }
    }
    first_output.ok_or_else(|| anyhow!("未找到可用的 DXGI 显示输出"))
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
        let (d3d_device, d3d_context) = create_d3d_device()?;
        let dxgi_device: IDXGIDevice = d3d_device.cast().context("转换 IDXGIDevice 失败")?;
        let adapter = unsafe { dxgi_device.GetAdapter() }.context("获取 DXGI Adapter 失败")?;
        let (output, device_name) = find_matching_output(&adapter, info)?;
        let duplication = duplicate_output_hdr_aware(&output, &dxgi_device)?;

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

struct VideoProcessorStage {
    video_context: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    _enumerator: ID3D11VideoProcessorEnumerator,
    input_tex: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    output_tex: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    staging_tex: ID3D11Texture2D,
    out_format: PixelFormat,
}

impl VideoProcessorStage {
    fn run_blt(&self, context: &ID3D11DeviceContext) -> bool {
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        }];
        let blt_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams)
        };
        // SAFETY: D3D11_VIDEO_PROCESSOR_STREAM 内部使用 ManuallyDrop，必须在 VideoProcessorBlt 后显式释放以防 COM 引用泄漏。
        unsafe {
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
        }
        if blt_res.is_err() {
            return false;
        }
        if let (Ok(dst_r), Ok(src_r)) = (
            self.staging_tex.cast::<ID3D11Resource>(),
            self.output_tex.cast::<ID3D11Resource>(),
        ) {
            unsafe {
                context.CopyResource(Some(&dst_r), Some(&src_r));
            }
            true
        } else {
            false
        }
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

enum GpuReadbackMode {
    VideoProcessor(VideoProcessorStage),
    HdrVideoProcessor {
        tonemapper: HdrGpuTonemapper,
        hdr_input_tex: ID3D11Texture2D,
        hdr_srv: ID3D11ShaderResourceView,
        tonemap_rtv: ID3D11RenderTargetView,
        vp: VideoProcessorStage,
    },
    HdrBgraStaging {
        tonemapper: HdrGpuTonemapper,
        hdr_input_tex: ID3D11Texture2D,
        hdr_srv: ID3D11ShaderResourceView,
        _bgra_tex: ID3D11Texture2D,
        bgra_rtv: ID3D11RenderTargetView,
        staging_tex: ID3D11Texture2D,
    },
    DirectStaging {
        staging_tex: ID3D11Texture2D,
        is_hdr_fp16: bool,
    },
}

struct GpuReadbackPipeline {
    src_w: u32,
    src_h: u32,
    src_format: DXGI_FORMAT,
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

fn try_create_video_processor_stage(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
    dxgi_out_format: DXGI_FORMAT,
    pixel_format: PixelFormat,
) -> Result<VideoProcessorStage> {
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
        dxgi_out_format,
        D3D11_BIND_RENDER_TARGET.0 as u32,
    )?;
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

    Ok(VideoProcessorStage {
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

fn create_hdr_tonemap_resources(
    device: &ID3D11Device,
    src_w: u32,
    src_h: u32,
    target_bgra_tex: &ID3D11Texture2D,
) -> Result<(
    HdrGpuTonemapper,
    ID3D11Texture2D,
    ID3D11ShaderResourceView,
    ID3D11RenderTargetView,
)> {
    let tonemapper = HdrGpuTonemapper::new(device)?;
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
        tonemapper,
        hdr_input_tex,
        hdr_srv.ok_or_else(|| anyhow!("未返回 ShaderResourceView"))?,
        target_rtv.ok_or_else(|| anyhow!("未返回 RenderTargetView"))?,
    ))
}

fn ensure_pipeline(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    cache: &mut Option<GpuReadbackPipeline>,
    src_w: u32,
    src_h: u32,
    src_format: DXGI_FORMAT,
    fps: u32,
    max_width: u32,
) -> Result<()> {
    if let Some(p) = cache.as_ref() {
        if p.src_w == src_w && p.src_h == src_h && p.src_format == src_format {
            return Ok(());
        }
    }

    let (out_w, out_h) = scaled_capture_size(src_w, src_h, max_width);
    let is_hdr_fp16 = src_format == DXGI_FORMAT_R16G16B16A16_FLOAT;

    let mode = if is_hdr_fp16 {
        // HDR 优先级 1：先 1:1 在源分辨率精确还原 sRGB，再交由 VideoProcessor 在 sRGB 空间多抽头缩放到 NV12。
        if let Ok(vp) = try_create_video_processor_stage(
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
            if let Ok((tonemapper, hdr_input_tex, hdr_srv, tonemap_rtv)) =
                create_hdr_tonemap_resources(device, src_w, src_h, &vp.input_tex)
            {
                GpuReadbackMode::HdrVideoProcessor {
                    tonemapper,
                    hdr_input_tex,
                    hdr_srv,
                    tonemap_rtv,
                    vp,
                }
            } else {
                GpuReadbackMode::DirectStaging {
                    staging_tex: create_staging_texture(
                        device,
                        src_w,
                        src_h,
                        DXGI_FORMAT_R16G16B16A16_FLOAT,
                    )?,
                    is_hdr_fp16: true,
                }
            }
        } else if let Ok(vp_bgra) = try_create_video_processor_stage(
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
            // HDR 优先级 2：若驱动不支持 NV12 输出，仍保持 1:1 sRGB 还原 + VideoProcessor sRGB 缩放输出 BGRA。
            if let Ok((tonemapper, hdr_input_tex, hdr_srv, tonemap_rtv)) =
                create_hdr_tonemap_resources(device, src_w, src_h, &vp_bgra.input_tex)
            {
                GpuReadbackMode::HdrVideoProcessor {
                    tonemapper,
                    hdr_input_tex,
                    hdr_srv,
                    tonemap_rtv,
                    vp: vp_bgra,
                }
            } else {
                GpuReadbackMode::DirectStaging {
                    staging_tex: create_staging_texture(
                        device,
                        src_w,
                        src_h,
                        DXGI_FORMAT_R16G16B16A16_FLOAT,
                    )?,
                    is_hdr_fp16: true,
                }
            }
        } else {
            // HDR 优先级 3：无 VideoProcessor 时以源分辨率 1:1 还原 sRGB BGRA，避免在线性空间直接缩放。
            let bgra_tex = create_gpu_texture(
                device,
                src_w,
                src_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            );
            match bgra_tex.and_then(|tex| {
                let res = create_hdr_tonemap_resources(device, src_w, src_h, &tex)?;
                let staging_tex =
                    create_staging_texture(device, src_w, src_h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
                Ok((tex, res, staging_tex))
            }) {
                Ok((bgra_tex, (tonemapper, hdr_input_tex, hdr_srv, bgra_rtv), staging_tex)) => {
                    GpuReadbackMode::HdrBgraStaging {
                        tonemapper,
                        hdr_input_tex,
                        hdr_srv,
                        _bgra_tex: bgra_tex,
                        bgra_rtv,
                        staging_tex,
                    }
                }
                Err(_) => GpuReadbackMode::DirectStaging {
                    staging_tex: create_staging_texture(
                        device,
                        src_w,
                        src_h,
                        DXGI_FORMAT_R16G16B16A16_FLOAT,
                    )?,
                    is_hdr_fp16: true,
                },
            }
        }
    } else if let Ok(vp_nv12) = try_create_video_processor_stage(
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
        // SDR 优先级 1：GPU D3D11 VideoProcessor 直接缩放并输出 BT.709 NV12。
        GpuReadbackMode::VideoProcessor(vp_nv12)
    } else if (out_w, out_h) != (src_w, src_h) {
        // SDR 优先级 2：若驱动不支持 VideoProcessor NV12，在需要缩小时先 GPU 缩放到目标 BGRA 尺寸。
        match try_create_video_processor_stage(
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
            Ok(vp_bgra) => GpuReadbackMode::VideoProcessor(vp_bgra),
            Err(_) => GpuReadbackMode::DirectStaging {
                staging_tex: create_staging_texture(
                    device,
                    src_w,
                    src_h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                )?,
                is_hdr_fp16: false,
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
            is_hdr_fp16: false,
        }
    };

    let (actual_w, actual_h) = match &mode {
        GpuReadbackMode::VideoProcessor(_) | GpuReadbackMode::HdrVideoProcessor { .. } => {
            (out_w, out_h)
        }
        GpuReadbackMode::HdrBgraStaging { .. } | GpuReadbackMode::DirectStaging { .. } => {
            (src_w, src_h)
        }
    };

    *cache = Some(GpuReadbackPipeline {
        src_w,
        src_h,
        src_format,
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

const PACING_TOLERANCE: Duration = Duration::from_millis(1);

fn is_frame_due(now: Instant, next_due: Option<Instant>) -> bool {
    match next_due {
        Some(due) => due.saturating_duration_since(now) <= PACING_TOLERANCE,
        None => true,
    }
}

fn advance_next_due(now: Instant, next_due: Option<Instant>, min_interval: Duration) -> Instant {
    match next_due {
        // 相位累加器：固定步长推进 min_interval，使 144Hz 等非 60 整倍数刷新率自动以
        // 2 VSync（13.89ms）与 3 VSync（20.83ms）交替采帧，平均间隔精准对齐 16.67ms（60.0 fps）；
        // 仅当桌面静止落后超过 2 帧周期时才重置到当前时间，避免恢复变化后短时突刺。
        Some(due) if now.saturating_duration_since(due) <= min_interval * 2 => due + min_interval,
        _ => now + min_interval,
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    dev: SendDevice,
    ctx: SendContext,
    dup: SendOutputDuplication,
    device_name: [u16; 32],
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
    let mut next_due: Option<Instant> = None;
    let mut work_buf: Vec<u8> = Vec::new();
    let mut sdr_white_scale = query_sdr_white_scale(&device_name);
    let mut last_sdr_white_refresh = Instant::now();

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
        // 1ms 容差保证 60Hz/120Hz 显示器在 60fps 上限下不会因微秒抖动隔帧丢帧。
        if !is_frame_due(now, next_due) {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            continue;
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
        let src_format = src_desc.Format;
        if src_w == 0 || src_h == 0 {
            unsafe {
                let _ = duplication.ReleaseFrame();
            }
            continue;
        }

        if src_format == DXGI_FORMAT_R16G16B16A16_FLOAT
            && last_sdr_white_refresh.elapsed() >= Duration::from_secs(2)
        {
            sdr_white_scale = query_sdr_white_scale(&device_name);
            last_sdr_white_refresh = Instant::now();
        }

        if ensure_pipeline(
            &device,
            &context,
            &mut pipeline,
            src_w,
            src_h,
            src_format,
            fps,
            max_width,
        )
        .is_err()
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
            GpuReadbackMode::VideoProcessor(vp) => &vp.input_tex,
            GpuReadbackMode::HdrVideoProcessor { hdr_input_tex, .. }
            | GpuReadbackMode::HdrBgraStaging { hdr_input_tex, .. } => hdr_input_tex,
            GpuReadbackMode::DirectStaging { staging_tex, .. } => staging_tex,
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

        let inv_sdr_white = 1.0 / sdr_white_scale.max(1.0);
        let (staging_tex, out_format, out_w, out_h, is_fp16_readback, gpu_ok) = match &pipe.mode {
            GpuReadbackMode::VideoProcessor(vp) => {
                let ok = vp.run_blt(&context);
                (&vp.staging_tex, vp.out_format, pipe.out_w, pipe.out_h, false, ok)
            }
            GpuReadbackMode::HdrVideoProcessor {
                tonemapper,
                hdr_srv,
                tonemap_rtv,
                vp,
                ..
            } => {
                let ok = tonemapper
                    .render(
                        &context,
                        hdr_srv,
                        tonemap_rtv,
                        pipe.src_w,
                        pipe.src_h,
                        inv_sdr_white,
                    )
                    .is_ok()
                    && vp.run_blt(&context);
                (&vp.staging_tex, vp.out_format, pipe.out_w, pipe.out_h, false, ok)
            }
            GpuReadbackMode::HdrBgraStaging {
                tonemapper,
                hdr_srv,
                _bgra_tex: bgra_tex,
                bgra_rtv,
                staging_tex,
                ..
            } => {
                let rendered = tonemapper
                    .render(
                        &context,
                        hdr_srv,
                        bgra_rtv,
                        pipe.src_w,
                        pipe.src_h,
                        inv_sdr_white,
                    )
                    .is_ok();
                let ok = rendered
                    && if let (Ok(dst_r), Ok(src_r)) = (
                        staging_tex.cast::<ID3D11Resource>(),
                        bgra_tex.cast::<ID3D11Resource>(),
                    ) {
                        unsafe {
                            context.CopyResource(Some(&dst_r), Some(&src_r));
                        }
                        true
                    } else {
                        false
                    };
                (staging_tex, PixelFormat::Bgra, pipe.out_w, pipe.out_h, false, ok)
            }
            GpuReadbackMode::DirectStaging {
                staging_tex,
                is_hdr_fp16,
            } => (
                staging_tex,
                PixelFormat::Bgra,
                pipe.out_w,
                pipe.out_h,
                *is_hdr_fp16,
                true,
            ),
        };

        if !gpu_ok {
            // 若驱动运行时 VideoProcessorBlt / Tonemap 失败，下轮重构并回退到 DirectStaging 保持推流不断。
            let fallback_fmt = src_format;
            if let Ok(fallback) = create_staging_texture(&device, src_w, src_h, fallback_fmt) {
                pipeline = Some(GpuReadbackPipeline {
                    src_w,
                    src_h,
                    src_format,
                    out_w: src_w,
                    out_h: src_h,
                    mode: GpuReadbackMode::DirectStaging {
                        staging_tex: fallback,
                        is_hdr_fp16: fallback_fmt == DXGI_FORMAT_R16G16B16A16_FLOAT,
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
        if is_fp16_readback {
            let total_mapped = row_pitch.saturating_mul(out_h as usize);
            let mapped_slice = unsafe { std::slice::from_raw_parts(src_ptr, total_mapped) };
            crate::hdr::convert_fp16_frame_to_bgra(
                mapped_slice,
                row_pitch,
                out_w as usize,
                out_h as usize,
                inv_sdr_white,
                &mut work_buf,
            );
        } else {
            match out_format {
                PixelFormat::Nv12 => {
                    copy_mapped_nv12(src_ptr, row_pitch, out_w as usize, out_h as usize, &mut work_buf)
                }
                PixelFormat::Bgra | PixelFormat::Rgba => {
                    copy_mapped_bgra(src_ptr, row_pitch, out_w as usize, out_h as usize, &mut work_buf)
                }
            }
        }
        unsafe {
            context.Unmap(Some(&staging_res), 0);
        }

        next_due = Some(advance_next_due(now, next_due, min_interval));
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
}
