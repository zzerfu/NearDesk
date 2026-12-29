//! 跨平台 H.264 硬件编码管线（macOS VideoToolbox / Windows AMF·NVENC·QSV·MF）。
//!
//! 通过零编译期 C 依赖的 FFmpeg 管道接入各平台原生 GPU 编码器：
//! - **macOS**：`h264_videotoolbox`（Apple Silicon / Intel 硬件加速）→ `libx264`
//! - **Windows**：`h264_nvenc`（NVIDIA GPU）→ `h264_amf`（AMD GPU）→ `h264_qsv`（Intel）→ `h264_mf`（硬件 MFT）
//!   → `h264_mf`（软件 MFT，兜底老驱动/虚拟机/云主机）→ `libx264`
//!
//! 编码输出使用 `-f flv -flush_packets 1` 经 [`FlvTagReader`] 零前瞻拆帧并转换为标准 Annex-B，
//! 支持分辨率变化自动重建编码器；推流过程中依靠 1 秒固定 GOP 自然恢复关键帧，避免因普通 PLI 反复重启 FFmpeg 导致卡死。

use crate::flv::{FlvTagReader, FlvVideoPacket};
use crate::yuv;
use crate::{EncodedFrame, EncoderConfig, VideoEncoder};
use anyhow::{anyhow, Context, Result};
use neardesk_capture::{expected_frame_bytes, PixelFormat, RawFrame};
use neardesk_protocol::VideoFormat;
use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 收到常规关键帧请求（如窗口缩放 / 客户端 PLI）时，若距上一关键帧超过该间隔（略大于 1 秒 GOP，
/// 说明桌面静止或低帧率下自然 GOP 无法及时到达）才重启 FFmpeg 立即产出 IDR；
/// 活跃 60fps 推流期间 1 秒 GOP 会自然刷新 IDR，避免反复杀进程引发卡顿。
const KEYFRAME_RESTART_COOLDOWN: Duration = Duration::from_millis(1500);
/// 确认发生帧间参考链断裂（已编码 H.264 包被丢弃）时的最小重建防抖间隔：
/// 允许编码器在 500ms 内快速重建 FFmpeg 立即吐出新 IDR，同时防止极端网络断流时疯狂重启。
const REFERENCE_LOST_RESTART_COOLDOWN: Duration = Duration::from_millis(500);

/// 支持的 H.264 编码后端类型。
///
/// [`H264Backend::MediaFoundation`] 与 [`H264Backend::MediaFoundationSoftware`] 是同一个
/// FFmpeg 编码器 `h264_mf` 的两条路径：前者强制枚举 GPU 硬件 MFT（`-hw_encoding 1`），
/// 后者不传该参数、`h264_mf` 回落到微软自带的软件 MFT。虚拟机的虚拟显卡、只装了通用
/// 显示驱动的老机器、Server Core / N 版系统上都只有软件 MFT，需要这条兜底。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Backend {
    VideoToolbox,
    Amf,
    Nvenc,
    Qsv,
    MediaFoundation,
    MediaFoundationSoftware,
    LibX264,
}

impl H264Backend {
    pub const fn ffmpeg_name(self) -> &'static str {
        match self {
            H264Backend::VideoToolbox => "h264_videotoolbox",
            H264Backend::Amf => "h264_amf",
            H264Backend::Nvenc => "h264_nvenc",
            H264Backend::Qsv => "h264_qsv",
            H264Backend::MediaFoundation | H264Backend::MediaFoundationSoftware => "h264_mf",
            H264Backend::LibX264 => "libx264",
        }
    }

    /// 日志里用的可读标识，区分同一个 `h264_mf` 的硬件/软件两条路径。
    pub const fn label(self) -> &'static str {
        match self {
            H264Backend::MediaFoundation => "h264_mf(hw)",
            H264Backend::MediaFoundationSoftware => "h264_mf(sw)",
            _ => self.ffmpeg_name(),
        }
    }

    pub const fn is_hardware(self) -> bool {
        !matches!(
            self,
            H264Backend::LibX264 | H264Backend::MediaFoundationSoftware
        )
    }

    const fn pixel_format(self) -> &'static str {
        match self {
            H264Backend::LibX264 => "yuv420p",
            _ => "nv12",
        }
    }

    fn low_latency_args(self, gop: u32, bitrate_kbps: u32, fps: u32) -> Vec<String> {
        let gop_str = gop.to_string();
        match self {
            H264Backend::VideoToolbox => vec![
                "-realtime".into(),
                "1".into(),
                "-allow_sw".into(),
                "1".into(),
                "-profile:v".into(),
                "high".into(),
            ],
            // 使用 transcoding + -latency 1 + -async_depth 1 + -frame_skipping 0 + -max_au_size：
            // 1. 显式关闭 -frame_skipping 0：AMF 在 ultralowlatency + cbr 下默认开启硬件跳帧，
            //    4K 画面变化/关键帧触发小 VBV 溢出后会连续吐出 0.2KB P_SKIP 冻结画面（FPS 看似 60 实则一顿一顿）；
            // 2. 使用 transcoding + -latency 1 而非 ultralowlatency：AMF 的 ultralowlatency 会忽略 -g 导致
            //    永不周期性产出 IDR（每次客户端 PLI 都会杀进程重启 FFmpeg）；transcoding 配合 -latency 1 /
            //    -bf 0 / -async_depth 1 保持同等超低延迟且严格遵守 -g 周期性 IDR；
            // 3. 关闭 preanalysis / vbaq / filler_data，避免抢占前台 3D 游戏 GFX 管线；
            // 4. 通过 -max_au_size 限制单帧突发上限，避免 4K 切屏或 IDR 爆出 1~2MB 单包卡死 Wi-Fi 发送队列。
            H264Backend::Amf => vec![
                "-usage".into(),
                "transcoding".into(),
                "-latency".into(),
                "1".into(),
                "-quality".into(),
                "speed".into(),
                "-rc".into(),
                "cbr".into(),
                "-profile:v".into(),
                "high".into(),
                "-header_spacing".into(),
                gop_str,
                "-forced_idr".into(),
                "1".into(),
                "-preanalysis".into(),
                "0".into(),
                "-vbaq".into(),
                "0".into(),
                "-filler_data".into(),
                "0".into(),
                "-frame_skipping".into(),
                "0".into(),
                "-async_depth".into(),
                "1".into(),
                "-max_au_size".into(),
                amf_max_au_size_bits(bitrate_kbps, fps).to_string(),
            ],
            H264Backend::Nvenc => vec![
                "-preset".into(),
                "p4".into(),
                "-tune".into(),
                "ull".into(),
                "-zerolatency".into(),
                "1".into(),
                "-delay".into(),
                "0".into(),
                "-rc".into(),
                "cbr".into(),
                "-profile:v".into(),
                "high".into(),
                "-forced-idr".into(),
                "1".into(),
            ],
            // FFmpeg `h264_qsv` 没有 `-rc` 参数（传入会直接报 Unrecognized option 'rc' 导致探测必败）；
            // 当公共参数同时设置 `-b:v == -maxrate` 且关闭 `-look_ahead 0` 时，
            // `qsvenc.c::select_rc_mode` 会自动启用 `MFX_RATECONTROL_CBR`。
            H264Backend::Qsv => vec![
                "-preset".into(),
                "fast".into(),
                "-async_depth".into(),
                "1".into(),
                "-look_ahead".into(),
                "0".into(),
                "-forced_idr".into(),
                "1".into(),
                "-profile:v".into(),
                "high".into(),
            ],
            H264Backend::MediaFoundation => vec![
                "-hw_encoding".into(),
                "1".into(),
                "-rate_control".into(),
                "cbr".into(),
                "-scenario".into(),
                "live_streaming".into(),
            ],
            // 软件 MFT 不认 `-hw_encoding`（该参数是「只枚举硬件 MFT」的开关），
            // 去掉它让 ffmpeg 使用微软自带的 H.264 软件编码器。
            H264Backend::MediaFoundationSoftware => vec![
                "-rate_control".into(),
                "cbr".into(),
                "-scenario".into(),
                "live_streaming".into(),
            ],
            H264Backend::LibX264 => vec![
                "-preset".into(),
                "veryfast".into(),
                "-tune".into(),
                "zerolatency".into(),
                "-profile:v".into(),
                "high".into(),
            ],
        }
    }
}

/// 当前平台探测到的最佳 H.264 编码后端。
#[derive(Debug, Clone)]
pub struct ResolvedH264Backend {
    pub ffmpeg_path: PathBuf,
    pub backend: H264Backend,
}

static PROBED_BACKEND: Mutex<Option<ResolvedH264Backend>> = Mutex::new(None);
static PROBE_LOCK: Mutex<()> = Mutex::new(());

/// 单个 H.264 编码后端探测超时上限，防止显卡驱动重置或挂起时拖死探测线程。
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
/// 探测使用的最小分辨率：320x240 为 16 像素对齐的标准分辨率，避免 AMD VCN / QSV 拒绝或异常对待极小表面（如 128x128）。
const PROBE_WIDTH: u32 = 320;
const PROBE_HEIGHT: u32 = 240;

/// 读取进程内已缓存的 H.264 编码后端（纯内存读取，不拉起任何子进程或 GPU 驱动）。
pub fn cached_backend() -> Option<ResolvedH264Backend> {
    PROBED_BACKEND
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// 按当前平台优先级探测可用的 H.264 编码后端。
///
/// 仅缓存成功的探测结果：若某次探测因显卡驱动重置/锁屏等瞬态故障失败，不会把进程永久锁死在 JPEG，
/// 下次有主控端连入时会自动重新探测。
pub fn probe_best_backend() -> Option<ResolvedH264Backend> {
    if let Some(cached) = cached_backend() {
        return Some(cached);
    }
    let _probe_guard = PROBE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(cached) = cached_backend() {
        return Some(cached);
    }
    let resolved = probe_best_backend_uncached()?;
    *PROBED_BACKEND.lock().unwrap_or_else(|p| p.into_inner()) = Some(resolved.clone());
    Some(resolved)
}

/// 返回平台候选编码器优先级表。
pub fn platform_candidates() -> &'static [H264Backend] {
    #[cfg(target_os = "macos")]
    {
        &[H264Backend::VideoToolbox, H264Backend::LibX264]
    }
    #[cfg(target_os = "windows")]
    {
        // NVENC 排在 AMF 之前：避免在「AMD 锐龙核显 + NVIDIA 独显」双显卡机器上优先唤醒闲置的 AMD 核显；
        // 纯 AMD / 纯 Intel 机器因无 nvEncodeAPI64.dll 会在数毫秒内跳过 NVENC，不触碰任何驱动。
        &[
            H264Backend::Nvenc,
            H264Backend::Amf,
            H264Backend::Qsv,
            H264Backend::MediaFoundation,
            // 硬件 MFT 不存在时的兜底：软件 MFT 帧率有限，但比回退 JPEG 好得多。
            H264Backend::MediaFoundationSoftware,
            H264Backend::LibX264,
        ]
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        &[H264Backend::LibX264]
    }
}

fn find_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 仅通过文件系统检查定位本机 FFmpeg 可执行文件（不拉起子进程，不触碰 GPU）：
/// 1. 环境变量 `NEARDESK_FFMPEG`
/// 2. 应用同级目录 / macOS `.app/Contents/Resources` 内置侧车文件
/// 3. macOS Homebrew 常见安装路径（避免从 Finder 启动丢失 Shell PATH）
/// 4. 系统 `PATH` 中的 `ffmpeg`
pub fn find_ffmpeg_binary_fast() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("NEARDESK_FFMPEG") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }

    let binary_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let bundled = dir.join(binary_name);
            if bundled.is_file() {
                return Some(bundled);
            }
            #[cfg(target_os = "macos")]
            {
                let mac_resource = dir.join("../Resources").join(binary_name);
                if mac_resource.is_file() {
                    return Some(mac_resource);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        for candidate in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"] {
            let path = PathBuf::from(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
    }

    find_in_path(binary_name)
}

/// 快速判断本机是否已安装或内置 FFmpeg（纯文件系统检查，零子进程开销）。
pub fn has_ffmpeg_binary_fast() -> bool {
    find_ffmpeg_binary_fast().is_some()
}

/// 定位本机 FFmpeg 可执行文件（先走零子进程快速路径，未命中时再兜底尝试调用 `ffmpeg -version`）。
pub fn find_ffmpeg_binary() -> Option<PathBuf> {
    if let Some(path) = find_ffmpeg_binary_fast() {
        return Some(path);
    }

    let binary_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };

    // 检查系统 PATH 中是否可执行 ffmpeg。
    let mut cmd = base_command(Path::new(binary_name));
    cmd.arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if cmd.status().map(|s| s.success()).unwrap_or(false) {
        return Some(PathBuf::from(binary_name));
    }

    None
}

fn probe_best_backend_uncached() -> Option<ResolvedH264Backend> {
    let ffmpeg_path = find_ffmpeg_binary()?;
    for &backend in platform_candidates() {
        if probe_single_backend(&ffmpeg_path, backend) {
            tracing::info!(
                backend = backend.label(),
                hardware = backend.is_hardware(),
                ffmpeg = %ffmpeg_path.display(),
                "已检测到可用的 H.264 编码后端"
            );
            return Some(ResolvedH264Backend {
                ffmpeg_path,
                backend,
            });
        }
    }
    tracing::warn!("检测到 FFmpeg 但无可用的 H.264 编码器，将回落到 JPEG");
    None
}

/// 用一帧标准 320x240 NV12/YUV420P 画面验证真实硬件驱动与编码参数是否能正常工作，
/// 并施加严格超时保护，防止显卡驱动异常或 TDR 期间子进程永久挂起。
fn probe_single_backend(ffmpeg_path: &Path, backend: H264Backend) -> bool {
    let mut cmd = build_ffmpeg_command(
        ffmpeg_path,
        backend,
        PROBE_WIDTH,
        PROBE_HEIGHT,
        30,
        2000,
        Some(1),
    );
    let Ok(mut child) = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return false;
    };

    // 将 stdin/stdout/stderr 全部放到后台线程读写，避免 Windows 管道缓冲区写满或子进程挂起导致死锁。
    let stdin_thread = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let frame = vec![0x80u8; ((PROBE_WIDTH * PROBE_HEIGHT * 3) / 2) as usize];
            let _ = stdin.write_all(&frame);
            let _ = stdin.flush();
        })
    });
    let stdout_thread = child.stdout.take().map(|mut stdout| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_thread = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    tracing::warn!(
                        backend = backend.label(),
                        timeout_secs = PROBE_TIMEOUT.as_secs(),
                        "H.264 编码后端探测超时，已强制终止子进程"
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let Some(status) = status else {
        return false;
    };

    if let Some(handle) = stdin_thread {
        let _ = handle.join();
    }
    let stdout = stdout_thread
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_thread
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    let ok = status.success() && stdout.starts_with(b"FLV");
    if !ok {
        let stderr_text = String::from_utf8_lossy(&stderr);
        tracing::debug!(
            backend = backend.label(),
            stderr = stderr_text.trim(),
            "H.264 编码后端探测未通过"
        );
    }
    ok
}

/// 计算低延迟串流 VBV 缓冲大小（约 400ms 码率窗口，且不低于单帧预算与 500 kbps 下限）。
///
/// 400ms VBV 相比 1 秒 VBV 可压缩 2.5 倍突发峰值，同时给 4K 周期性 IDR 与切屏留出足够缓冲余量，
/// 避免 200ms 过紧 VBV 诱发编码器激进降质、跳帧或码率抖动。
pub fn low_latency_vbv_bufsize_kbps(bitrate_kbps: u32, fps: u32) -> u32 {
    let single_frame_kbps = bitrate_kbps.div_ceil(fps.clamp(1, 60));
    ((bitrate_kbps.saturating_mul(2)) / 5)
        .max(single_frame_kbps)
        .max(500)
}

/// 计算 AMD AMF 单帧最大比特数上限（`-max_au_size`，单位 bit）。
///
/// 约为平均单帧码率的 6 倍（下限 600 kbit ≈ 75 KB）：在 20 Mbps @ 60fps 下单帧上限约 250 KB，
/// 仍远低于 512 KiB TCP 发送缓冲不致拖慢 Wi-Fi 队列，同时给 4K 周期性 IDR 留出更充裕的文字细节码率。
pub fn amf_max_au_size_bits(bitrate_kbps: u32, fps: u32) -> u32 {
    let avg_frame_bits = u64::from(bitrate_kbps)
        .saturating_mul(1000)
        .div_ceil(u64::from(fps.clamp(1, 60)));
    avg_frame_bits
        .saturating_mul(6)
        .clamp(600_000, i32::MAX as u64) as u32
}

/// 计算 FFmpeg Windows 匿名管道 stdin 缓冲区大小：至少容纳 2 帧完整 NV12/YUV420P 原始画面，
/// 防止 4K NV12 单帧（11.87 MiB）超过固定 8 MiB 管道导致 `stdin.write_all` 同步阻塞采集线程。
pub fn ffmpeg_stdin_pipe_bytes(out_w: u32, out_h: u32) -> u32 {
    let frame_bytes = u64::from(out_w)
        .saturating_mul(u64::from(out_h))
        .saturating_mul(3)
        / 2;
    frame_bytes
        .saturating_mul(2)
        .clamp(8 * 1024 * 1024, 32 * 1024 * 1024) as u32
}

fn build_ffmpeg_command(
    ffmpeg_path: &Path,
    backend: H264Backend,
    out_w: u32,
    out_h: u32,
    fps: u32,
    bitrate_kbps: u32,
    max_frames: Option<u32>,
) -> Command {
    // 1 秒固定 GOP：活跃画面下解码器丢帧或窗口切换最多 1 秒内自然自愈，无需杀进程重启 FFmpeg。
    let gop = fps.clamp(15, 60);
    let bitrate = format!("{bitrate_kbps}k");
    let bufsize = format!("{}k", low_latency_vbv_bufsize_kbps(bitrate_kbps, fps));

    let mut cmd = base_command(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-fflags",
        "nobuffer",
        "-flags",
        "low_delay",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-f",
        "rawvideo",
        "-pixel_format",
        backend.pixel_format(),
        "-video_size",
        &format!("{out_w}x{out_h}"),
        "-framerate",
        &fps.to_string(),
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "iec61966-2-1",
        "-i",
        "pipe:0",
    ]);

    cmd.args([
        "-pix_fmt",
        backend.pixel_format(),
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "iec61966-2-1",
        "-color_range",
        "tv",
    ]);
    cmd.args(["-c:v", backend.ffmpeg_name()]);
    for arg in backend.low_latency_args(gop, bitrate_kbps, fps) {
        cmd.arg(arg);
    }
    cmd.args([
        "-g",
        &gop.to_string(),
        "-bf",
        "0",
        "-b:v",
        &bitrate,
        "-maxrate",
        &bitrate,
        "-bufsize",
        &bufsize,
    ]);

    if let Some(limit) = max_frames {
        cmd.args(["-frames:v", &limit.to_string()]);
    }

    cmd.args([
        "-muxdelay",
        "0",
        "-muxpreload",
        "0",
        "-f",
        "flv",
        "-flvflags",
        "no_duration_filesize",
        "-flush_packets",
        "1",
        "pipe:1",
    ]);
    cmd
}

fn base_command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 在 Windows 上仅对 FFmpeg 编码子进程关闭 Windows 11 后台节能限流（EcoQoS），
/// 保持普通进程优先级，避免在 CPU 满载的 3D 游戏中反噬游戏主线程调度。
#[cfg(windows)]
fn disable_child_eco_qos(child: &Child) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const PROCESS_POWER_THROTTLING: i32 = 4;
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const PROCESS_POWER_THROTTLING_EXECUTION_SPEED: u32 = 0x1;

    #[repr(C)]
    struct ProcessPowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetProcessInformation(
            h_process: *mut c_void,
            process_information_class: i32,
            process_information: *mut c_void,
            process_information_size: u32,
        ) -> i32;
    }

    let mut throttle = ProcessPowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        state_mask: 0,
    };
    unsafe {
        let _ = SetProcessInformation(
            child.as_raw_handle(),
            PROCESS_POWER_THROTTLING,
            &mut throttle as *mut _ as *mut c_void,
            std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
        );
    }
}

/// 在 Windows 上创建 8 MiB 内核缓冲匿名管道供 FFmpeg stdin 使用：
/// 默认 4 KiB 管道写一帧 2560x1440 NV12（5.53 MB）需 1380+ 次内核切换且极易阻塞采集线程，
/// 8 MiB 管道可一次 WriteFile 写完整帧，彻底解耦采集与硬件编码。
#[cfg(windows)]
fn create_large_stdin_pipe(buffer_bytes: u32) -> Option<(Stdio, std::fs::File)> {
    use std::ffi::c_void;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(
            h_read_pipe: *mut *mut c_void,
            h_write_pipe: *mut *mut c_void,
            lp_pipe_attributes: *mut SecurityAttributes,
            n_size: u32,
        ) -> i32;
        fn SetHandleInformation(h_object: *mut c_void, dw_mask: u32, dw_flags: u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let mut sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as u32,
        lp_security_descriptor: std::ptr::null_mut(),
        b_inherit_handle: 1,
    };
    let mut read_raw: *mut c_void = std::ptr::null_mut();
    let mut write_raw: *mut c_void = std::ptr::null_mut();
    let ok = unsafe { CreatePipe(&mut read_raw, &mut write_raw, &mut sa, buffer_bytes) };
    if ok == 0 || read_raw.is_null() || write_raw.is_null() {
        return None;
    }
    // 禁止子进程继承写端句柄，确保父进程关闭写端时 FFmpeg 立即收到 EOF。
    if unsafe { SetHandleInformation(write_raw, HANDLE_FLAG_INHERIT, 0) } == 0 {
        unsafe {
            CloseHandle(read_raw);
            CloseHandle(write_raw);
        }
        return None;
    }
    let read_owned = unsafe { OwnedHandle::from_raw_handle(read_raw) };
    let write_file = unsafe { std::fs::File::from_raw_handle(write_raw) };
    Some((Stdio::from(read_owned), write_file))
}

enum PipeStdin {
    Child(ChildStdin),
    #[cfg(windows)]
    LargePipe(std::fs::File),
}

impl Write for PipeStdin {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            PipeStdin::Child(inner) => inner.write(buf),
            #[cfg(windows)]
            PipeStdin::LargePipe(inner) => inner.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            PipeStdin::Child(inner) => inner.flush(),
            #[cfg(windows)]
            PipeStdin::LargePipe(inner) => inner.flush(),
        }
    }
}

/// 将输出分辨率按 `max_width` 等比缩放并向下对齐到偶数（H.264 NV12 / YUV420P 必需）。
pub fn scaled_even_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (2, 2);
    }
    let (raw_w, raw_h) = if width <= max_width {
        (width, height)
    } else {
        let ratio = max_width as f32 / width as f32;
        (max_width, (height as f32 * ratio).round() as u32)
    };
    let even_w = (raw_w & !1).max(2);
    let even_h = (raw_h & !1).max(2);
    (even_w, even_h)
}

fn should_restart_for_keyframe(
    emitted_frames: u64,
    last_keyframe_at: Option<Instant>,
    last_restart_at: Option<Instant>,
) -> bool {
    let restart_cooled = last_restart_at
        .map(|t| t.elapsed() >= KEYFRAME_RESTART_COOLDOWN)
        .unwrap_or(true);
    emitted_frames > 0
        && restart_cooled
        && last_keyframe_at
            .map(|t| t.elapsed() >= KEYFRAME_RESTART_COOLDOWN)
            .unwrap_or(false)
}

fn should_restart_for_reference_loss(
    emitted_frames: u64,
    last_restart_at: Option<Instant>,
) -> bool {
    emitted_frames > 0
        && last_restart_at
            .map(|t| t.elapsed() >= REFERENCE_LOST_RESTART_COOLDOWN)
            .unwrap_or(true)
}

struct EncoderProcess {
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    stdin: Option<PipeStdin>,
    child: Child,
    rx: mpsc::Receiver<Result<FlvVideoPacket>>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    stderr_buf: Arc<Mutex<String>>,
    emitted_frames: u64,
    last_keyframe_at: Option<Instant>,
    in_flight: u32,
    /// 动态探测编码器内部固有管线帧延迟（如 AMF/QSV/MF 通常为 1 帧，NVENC/x264 通常为 0 帧）：
    /// 只有当 `in_flight > pipeline_delay` 时编码器才可能产出新包，避免在固有延迟内无效空等。
    pipeline_delay: u32,
    in_flight_pts: VecDeque<u64>,
    flush_budget: u8,
    last_pts_ms: u64,
}

impl EncoderProcess {
    fn spawn(
        ffmpeg_path: &Path,
        backend: H264Backend,
        in_w: u32,
        in_h: u32,
        config: &EncoderConfig,
    ) -> Result<Self> {
        let (out_w, out_h) = scaled_even_size(in_w, in_h, config.max_width);
        let mut cmd = build_ffmpeg_command(
            ffmpeg_path,
            backend,
            out_w,
            out_h,
            config.fps,
            config.bitrate_kbps,
            None,
        );

        #[cfg(windows)]
        let (stdin_cfg, custom_stdin) =
            match create_large_stdin_pipe(ffmpeg_stdin_pipe_bytes(out_w, out_h)) {
                Some((read_stdio, write_file)) => {
                    (read_stdio, Some(PipeStdin::LargePipe(write_file)))
                }
                None => (Stdio::piped(), None),
            };
        #[cfg(not(windows))]
        let (stdin_cfg, custom_stdin): (Stdio, Option<PipeStdin>) = (Stdio::piped(), None);

        let mut child = cmd
            .stdin(stdin_cfg)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("启动 FFmpeg 编码进程失败（{}）", backend.ffmpeg_name()))?;
        #[cfg(windows)]
        disable_child_eco_qos(&child);

        let stdin = match custom_stdin {
            Some(pipe) => pipe,
            None => PipeStdin::Child(child.stdin.take().context("无法打开 FFmpeg stdin")?),
        };
        let stdout = child.stdout.take().context("无法打开 FFmpeg stdout")?;
        let stderr = child.stderr.take().context("无法打开 FFmpeg stderr")?;

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_clone = stderr_buf.clone();
        let stderr_thread = std::thread::Builder::new()
            .name("neardesk-ffmpeg-stderr".into())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut text = String::new();
                let _ = reader.read_to_string(&mut text);
                if let Ok(mut guard) = stderr_clone.lock() {
                    *guard = text;
                }
            })
            .ok();

        let (tx, rx) = mpsc::sync_channel::<Result<FlvVideoPacket>>(4);
        let reader_thread = std::thread::Builder::new()
            .name("neardesk-ffmpeg-flv".into())
            .spawn(move || {
                let mut flv = FlvTagReader::new(BufReader::new(stdout));
                loop {
                    match flv.next_video_frame() {
                        Ok(Some(packet)) => {
                            if tx.send(Ok(packet)).is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            let _ = tx.send(Err(err));
                            break;
                        }
                    }
                }
            })
            .context("启动 FFmpeg stdout 解复用线程失败")?;

        Ok(Self {
            in_w,
            in_h,
            out_w,
            out_h,
            stdin: Some(stdin),
            child,
            rx,
            reader_thread: Some(reader_thread),
            stderr_thread,
            stderr_buf,
            emitted_frames: 0,
            last_keyframe_at: None,
            in_flight: 0,
            pipeline_delay: 0,
            in_flight_pts: VecDeque::with_capacity(4),
            flush_budget: 0,
            last_pts_ms: 0,
        })
    }

    fn last_stderr(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn take_packet(
        &mut self,
        pkt: FlvVideoPacket,
        fallback_pts_ms: u64,
        sequence: u32,
    ) -> EncodedFrame {
        self.in_flight = self.in_flight.saturating_sub(1);
        if self.in_flight == 0 {
            self.flush_budget = 0;
        }
        let pts_ms = self.in_flight_pts.pop_front().unwrap_or(fallback_pts_ms);
        self.emitted_frames += 1;
        if pkt.keyframe {
            self.last_keyframe_at = Some(Instant::now());
        }
        EncodedFrame {
            format: VideoFormat::H264,
            keyframe: pkt.keyframe,
            width: self.out_w,
            height: self.out_h,
            pts_ms,
            sequence,
            data: pkt.annexb,
        }
    }
}

impl Drop for EncoderProcess {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

/// 基于 FFmpeg 硬件后端的 H.264 实时编码器。
pub struct FfmpegH264Encoder {
    config: EncoderConfig,
    resolved: ResolvedH264Backend,
    process: Option<EncoderProcess>,
    yuv_buf: Vec<u8>,
    native_scratch: Vec<u8>,
    sequence: u32,
    reference_lost: bool,
    last_restart_at: Option<Instant>,
}

impl FfmpegH264Encoder {
    pub fn new(config: EncoderConfig, resolved: ResolvedH264Backend) -> Self {
        Self {
            config: config.sanitized(),
            resolved,
            process: None,
            yuv_buf: Vec::new(),
            native_scratch: Vec::new(),
            sequence: 0,
            reference_lost: false,
            last_restart_at: None,
        }
    }

    pub fn try_from_probe(config: EncoderConfig) -> Option<Self> {
        let resolved = probe_best_backend()?;
        Some(Self::new(config, resolved))
    }

    fn ensure_process(
        &mut self,
        in_w: u32,
        in_h: u32,
        force_keyframe: bool,
    ) -> Result<&mut EncoderProcess> {
        let mut restart_for_idr = false;
        let needs_restart = match self.process.as_ref() {
            None => true,
            Some(proc) => {
                if proc.in_w != in_w || proc.in_h != in_h {
                    true
                } else if self.reference_lost
                    && should_restart_for_reference_loss(proc.emitted_frames, self.last_restart_at)
                {
                    restart_for_idr = true;
                    true
                } else if force_keyframe
                    && should_restart_for_keyframe(
                        proc.emitted_frames,
                        proc.last_keyframe_at,
                        self.last_restart_at,
                    )
                {
                    restart_for_idr = true;
                    true
                } else {
                    false
                }
            }
        };

        if needs_restart {
            self.process = None;
            let proc = EncoderProcess::spawn(
                &self.resolved.ffmpeg_path,
                self.resolved.backend,
                in_w,
                in_h,
                &self.config,
            )?;
            self.process = Some(proc);
            self.reference_lost = false;
            if restart_for_idr {
                self.last_restart_at = Some(Instant::now());
            }
        }

        self.process
            .as_mut()
            .ok_or_else(|| anyhow!("H.264 编码进程未就绪"))
    }
}

impl VideoEncoder for FfmpegH264Encoder {
    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn format(&self) -> VideoFormat {
        VideoFormat::H264
    }

    fn backend_name(&self) -> &'static str {
        self.resolved.backend.ffmpeg_name()
    }

    fn needs_flush(&self) -> bool {
        self.process
            .as_ref()
            .is_some_and(|p| p.in_flight > 0 && p.flush_budget > 0)
    }

    fn notify_reference_lost(&mut self) {
        self.reference_lost = true;
    }

    fn drain_pending(&mut self) -> Result<Vec<EncodedFrame>> {
        let mut out = Vec::new();
        loop {
            let Some(proc) = self.process.as_mut() else {
                break;
            };
            match proc.rx.try_recv() {
                Ok(Ok(pkt)) => {
                    let next_seq = self.sequence.wrapping_add(1);
                    let pts_ms = proc.last_pts_ms;
                    let encoded = proc.take_packet(pkt, pts_ms, next_seq);
                    self.sequence = next_seq;
                    out.push(encoded);
                }
                Ok(Err(err)) => {
                    let detail = self
                        .process
                        .as_ref()
                        .map(EncoderProcess::last_stderr)
                        .unwrap_or_default();
                    self.process = None;
                    anyhow::bail!("H.264 输出解析失败：{err:#}（{detail}）");
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    let detail = self
                        .process
                        .as_ref()
                        .map(EncoderProcess::last_stderr)
                        .unwrap_or_default();
                    self.process = None;
                    anyhow::bail!("H.264 编码进程异常退出：{detail}");
                }
            }
        }
        Ok(out)
    }

    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<Option<EncodedFrame>> {
        let already_emitted = self.process.as_ref().is_some_and(|p| p.emitted_frames > 0);
        let has_pending_flush = self.needs_flush();

        if frame.unchanged && !force_keyframe && already_emitted {
            if !has_pending_flush {
                return Ok(None);
            }
            // 先短暂等待在途帧吐出，避免画面刚静止时白写一帧重复画面进 FFmpeg。
            let next_seq = self.sequence.wrapping_add(1);
            if let Some(proc) = self.process.as_mut() {
                match proc.rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(Ok(pkt)) => {
                        let pts_ms = proc.last_pts_ms;
                        let encoded = proc.take_packet(pkt, pts_ms, next_seq);
                        self.sequence = next_seq;
                        return Ok(Some(encoded));
                    }
                    Ok(Err(err)) => {
                        let detail = proc.last_stderr();
                        self.process = None;
                        anyhow::bail!("H.264 输出解析失败：{err:#}（{detail}）");
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        let detail = proc.last_stderr();
                        self.process = None;
                        anyhow::bail!("H.264 编码进程异常退出：{detail}");
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            if !frame.has_pixels() {
                return Ok(None);
            }
        }

        let expected = expected_frame_bytes(frame.width, frame.height, frame.pixel_format)
            .context("画面尺寸溢出")?;
        if frame.rgba.is_empty() && !frame.has_pixels() {
            anyhow::bail!(
                "帧缓冲长度不足：0 < {}（{}x{}）",
                expected,
                frame.width,
                frame.height
            );
        }

        let is_flush_write = frame.unchanged && !force_keyframe && already_emitted;
        let next_seq = self.sequence.wrapping_add(1);
        let backend = self.resolved.backend;
        let (out_w, out_h) = {
            let proc = self.ensure_process(frame.width, frame.height, force_keyframe)?;
            if is_flush_write {
                proc.flush_budget = proc.flush_budget.saturating_sub(1);
            } else {
                proc.flush_budget = 2;
            }
            proc.last_pts_ms = frame.pts_ms;
            (proc.out_w, proc.out_h)
        };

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

        // 若上游已传入同尺寸 NV12（如 Windows DXGI GPU 转换路径），硬件编码后端直接零转换透传；
        // 否则在 Rust 侧多线程完成缩放 + BT.709 NV12/YUV420P 打包。
        let direct_nv12 = matches!(frame.pixel_format, PixelFormat::Nv12)
            && !matches!(backend, H264Backend::LibX264)
            && frame.width == out_w
            && frame.height == out_h;
        if !direct_nv12 {
            match backend {
                H264Backend::LibX264 => yuv::convert_to_yuv420p(
                    &pixels[..expected],
                    frame.pixel_format,
                    frame.width,
                    frame.height,
                    out_w,
                    out_h,
                    &mut self.yuv_buf,
                ),
                _ => yuv::convert_to_nv12(
                    &pixels[..expected],
                    frame.pixel_format,
                    frame.width,
                    frame.height,
                    out_w,
                    out_h,
                    &mut self.yuv_buf,
                ),
            }
        }
        let payload: &[u8] = if direct_nv12 {
            &pixels[..expected]
        } else {
            &self.yuv_buf
        };

        let proc = self
            .process
            .as_mut()
            .ok_or_else(|| anyhow!("H.264 编码进程未就绪"))?;
        let stdin = proc
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("FFmpeg stdin 已关闭"))?;
        if let Err(err) = stdin.write_all(payload).and_then(|_| stdin.flush()) {
            let detail = proc.last_stderr();
            self.process = None;
            anyhow::bail!("写入 H.264 编码管道失败：{err}（{detail}）");
        }
        proc.in_flight = proc.in_flight.saturating_add(1);
        if proc.in_flight_pts.len() >= 8 {
            proc.in_flight_pts.pop_front();
        }
        proc.in_flight_pts.push_back(frame.pts_ms);

        // 硬件编码器单帧耗时通常 2~10ms；与 macOS VideoToolbox 一致，短暂阻塞等待当前应产出的包，
        // 避免写完立刻 try_recv() 落空导致已编码帧在 proc.rx 里空等一整个采集周期（16~33ms），
        // 随后在下一帧与新包 0ms 成对突发、被主控端 queueDrawFrame 覆盖丢帧形成顿挫。
        // - 首帧若为 1 帧管线延迟编码器（如 AMF/QSV/MF），120ms 未出包即记录 pipeline_delay=1，
        //   交由紧随其后的第 2 帧立即推出首帧，避免启动/重连白等 500ms；
        // - 稳态时只要 in_flight > pipeline_delay，等待最多 3/4 帧周期（60fps 下 12ms），
        //   让后台 DXGI/WGC 采集与前端及时发包无顿挫并行。
        let frame_budget_ms = (1_000u64 / u64::from(self.config.fps.clamp(1, 60))).max(16);
        let steady_wait = Duration::from_millis(((frame_budget_ms * 3) / 4).clamp(8, 16));
        let expect_packet = proc.in_flight > proc.pipeline_delay;
        let recv_result = if proc.emitted_frames == 0 {
            let startup_wait = match proc.in_flight {
                1 => Duration::from_millis(120),
                2 => Duration::from_millis(80),
                _ => Duration::from_millis(500),
            };
            proc.rx.recv_timeout(startup_wait)
        } else if is_flush_write {
            proc.rx.recv_timeout(Duration::from_millis(16))
        } else if expect_packet {
            proc.rx.recv_timeout(steady_wait)
        } else {
            match proc.rx.try_recv() {
                Ok(item) => Ok(item),
                Err(mpsc::TryRecvError::Empty) => Err(mpsc::RecvTimeoutError::Timeout),
                Err(mpsc::TryRecvError::Disconnected) => Err(mpsc::RecvTimeoutError::Disconnected),
            }
        };

        match recv_result {
            Ok(Ok(pkt)) => {
                if proc.in_flight <= proc.pipeline_delay {
                    proc.pipeline_delay = proc.in_flight.saturating_sub(1);
                }
                let encoded = proc.take_packet(pkt, frame.pts_ms, next_seq);
                self.sequence = next_seq;
                Ok(Some(encoded))
            }
            Ok(Err(err)) => {
                let detail = proc.last_stderr();
                self.process = None;
                anyhow::bail!("H.264 输出解析失败：{err:#}（{detail}）");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if proc.emitted_frames == 0 && proc.in_flight <= 2 {
                    proc.pipeline_delay = proc.in_flight;
                }
                // 在途帧仍在硬件编码管线中，留待下一帧或静止冲刷取回，不阻塞采集线程。
                Ok(None)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let detail = proc.last_stderr();
                self.process = None;
                anyhow::bail!("H.264 编码进程异常退出：{detail}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_even_size_always_returns_even_dimensions() {
        // 3024x1964 按 1600 缩放原始高度约 1039（奇数），必须对齐到偶数 1038
        assert_eq!(scaled_even_size(3024, 1964, 1600), (1600, 1038));
        assert_eq!(scaled_even_size(2560, 1600, 1600), (1600, 1000));
        assert_eq!(scaled_even_size(1921, 1081, 3840), (1920, 1080));
        assert_eq!(scaled_even_size(1, 1, 1600), (2, 2));
    }

    #[test]
    fn platform_candidates_include_expected_hardware_backends() {
        let candidates = platform_candidates();
        assert!(!candidates.is_empty());
        assert_eq!(*candidates.last().unwrap(), H264Backend::LibX264);
        #[cfg(target_os = "macos")]
        assert_eq!(candidates[0], H264Backend::VideoToolbox);
        #[cfg(target_os = "windows")]
        {
            assert!(candidates.contains(&H264Backend::Amf));
            assert!(candidates.contains(&H264Backend::Nvenc));
            let hw = candidates
                .iter()
                .position(|b| *b == H264Backend::MediaFoundation)
                .expect("候选表应包含硬件 MFT");
            let sw = candidates
                .iter()
                .position(|b| *b == H264Backend::MediaFoundationSoftware)
                .expect("候选表应包含软件 MFT 兜底");
            assert_eq!(sw, hw + 1, "软件 MFT 兜底必须紧跟硬件 MFT");
        }
    }

    #[test]
    fn media_foundation_software_fallback_reuses_encoder_without_hw_flag() {
        let hw = H264Backend::MediaFoundation;
        let sw = H264Backend::MediaFoundationSoftware;
        assert_eq!(hw.ffmpeg_name(), sw.ffmpeg_name());
        assert_eq!(sw.ffmpeg_name(), "h264_mf");
        assert_eq!(hw.label(), "h264_mf(hw)");
        assert_eq!(sw.label(), "h264_mf(sw)");
        assert!(hw.is_hardware());
        assert!(!sw.is_hardware(), "软件 MFT 不应被标记为硬件编码");
        assert_eq!(sw.pixel_format(), "nv12");
        let args = sw.low_latency_args(60, 20_000, 60);
        assert!(
            !args.iter().any(|a| a == "-hw_encoding"),
            "软件 MFT 不能带 -hw_encoding，否则只枚举硬件 MFT"
        );
        assert!(args.iter().any(|a| a == "-rate_control"));
    }

    #[test]
    fn media_foundation_enables_hardware_encoding_mft() {
        let args = H264Backend::MediaFoundation.low_latency_args(60, 20_000, 60);
        let pos = args
            .iter()
            .position(|a| a == "-hw_encoding")
            .expect("h264_mf 必须显式传 -hw_encoding");
        assert_eq!(args.get(pos + 1).map(String::as_str), Some("1"));
    }

    #[test]
    fn nvenc_uses_cbr_and_qsv_uses_valid_cbr_compatible_flags() {
        let nvenc_args = H264Backend::Nvenc.low_latency_args(60, 20_000, 60);
        let nvenc_rc = nvenc_args
            .windows(2)
            .find(|pair| pair[0] == "-rc")
            .map(|pair| pair[1].as_str());
        assert_eq!(nvenc_rc, Some("cbr"), "h264_nvenc 应使用 CBR");

        // FFmpeg `h264_qsv` 不支持 `-rc` 选项，传 `-rc` 会触发 Unrecognized option 错误；
        // 其 CBR 模式由 `-b:v == -maxrate` 配合 `-look_ahead 0` 自动激活。
        let qsv_args = H264Backend::Qsv.low_latency_args(60, 20_000, 60);
        assert!(
            !qsv_args.iter().any(|a| a == "-rc"),
            "h264_qsv 不能传 FFmpeg 不存在的 -rc 选项：{qsv_args:?}"
        );
        let look_ahead = qsv_args
            .windows(2)
            .find(|pair| pair[0] == "-look_ahead")
            .map(|pair| pair[1].as_str());
        assert_eq!(look_ahead, Some("0"));
        let forced_idr = qsv_args
            .windows(2)
            .find(|pair| pair[0] == "-forced_idr")
            .map(|pair| pair[1].as_str());
        assert_eq!(forced_idr, Some("1"));
    }

    #[test]
    fn keyframe_request_avoids_restarting_during_active_stream() {
        assert!(!should_restart_for_keyframe(0, None, None));
        assert!(!should_restart_for_keyframe(10, None, None));
        assert!(!should_restart_for_keyframe(60, Some(Instant::now()), None));
        assert!(should_restart_for_keyframe(
            60,
            Some(Instant::now() - Duration::from_secs(2)),
            None
        ));
        assert!(!should_restart_for_keyframe(
            60,
            Some(Instant::now() - Duration::from_secs(2)),
            Some(Instant::now())
        ));
    }

    #[test]
    fn reference_loss_restarts_promptly_with_short_debounce() {
        assert!(!should_restart_for_reference_loss(0, None));
        assert!(should_restart_for_reference_loss(5, None));
        assert!(!should_restart_for_reference_loss(5, Some(Instant::now())));
        assert!(should_restart_for_reference_loss(
            5,
            Some(Instant::now() - Duration::from_millis(600))
        ));
    }

    #[test]
    fn build_ffmpeg_command_sets_low_latency_flags() {
        let cmd = build_ffmpeg_command(
            Path::new("ffmpeg"),
            H264Backend::VideoToolbox,
            1600,
            1000,
            30,
            8000,
            None,
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for pair in [
            ("-probesize", "32"),
            ("-analyzeduration", "0"),
            ("-pixel_format", "nv12"),
            ("-profile:v", "high"),
            ("-colorspace", "bt709"),
            ("-color_trc", "iec61966-2-1"),
            ("-g", "30"),
            ("-muxdelay", "0"),
            ("-muxpreload", "0"),
        ] {
            let pos = args.iter().position(|a| a == pair.0).expect(pair.0);
            assert_eq!(args.get(pos + 1).map(String::as_str), Some(pair.1));
        }
        let trc_values: Vec<Option<&str>> = args
            .iter()
            .enumerate()
            .filter_map(|(idx, a)| {
                (a == "-color_trc").then(|| args.get(idx + 1).map(String::as_str))
            })
            .collect();
        assert_eq!(
            trc_values,
            vec![Some("iec61966-2-1"), Some("iec61966-2-1")],
            "输入与输出 -color_trc 均应声明为 sRGB (iec61966-2-1)"
        );
        assert!(
            !args.iter().any(|a| a == "-vf"),
            "应直接输入预转换的 YUV 平面，避免启用 swscale -vf 滤镜：{args:?}"
        );

        let scaled = build_ffmpeg_command(
            Path::new("ffmpeg"),
            H264Backend::LibX264,
            2560,
            1440,
            60,
            40000,
            None,
        );
        let scaled_args: Vec<String> = scaled
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let px_pos = scaled_args
            .iter()
            .position(|a| a == "-pixel_format")
            .expect("-pixel_format");
        assert_eq!(
            scaled_args.get(px_pos + 1).map(String::as_str),
            Some("yuv420p")
        );
        let size_pos = scaled_args
            .iter()
            .position(|a| a == "-video_size")
            .expect("-video_size");
        assert_eq!(
            scaled_args.get(size_pos + 1).map(String::as_str),
            Some("2560x1440")
        );
        let gop_pos = scaled_args.iter().position(|a| a == "-g").expect("-g");
        assert_eq!(scaled_args.get(gop_pos + 1).map(String::as_str), Some("60"));
        let buf_pos = scaled_args
            .iter()
            .position(|a| a == "-bufsize")
            .expect("-bufsize");
        assert_eq!(
            scaled_args.get(buf_pos + 1).map(String::as_str),
            Some("16000k"),
            "40 Mbps @ 60fps 应使用 400ms 低延迟 VBV 缓冲（16000k）"
        );
    }

    #[test]
    fn low_latency_vbv_bufsize_clamps_burst_to_400ms_and_single_frame_floor() {
        assert_eq!(low_latency_vbv_bufsize_kbps(20_000, 60), 8_000);
        assert_eq!(low_latency_vbv_bufsize_kbps(10_000, 60), 4_000);
        assert_eq!(low_latency_vbv_bufsize_kbps(6_000, 30), 2_400);
        assert_eq!(low_latency_vbv_bufsize_kbps(2_500, 30), 1_000);
        assert_eq!(low_latency_vbv_bufsize_kbps(1_000, 30), 500);
        // 极低帧率下仍不能低于单帧预算
        assert_eq!(low_latency_vbv_bufsize_kbps(2_000, 1), 2_000);
    }

    #[test]
    fn ffmpeg_stdin_pipe_holds_at_least_two_4k_nv12_frames() {
        let frame_4k = 3840 * 2160 * 3 / 2;
        assert!(ffmpeg_stdin_pipe_bytes(3840, 2160) >= frame_4k * 2);
        assert_eq!(ffmpeg_stdin_pipe_bytes(1920, 1080), 8 * 1024 * 1024);
    }

    #[test]
    fn probe_dimensions_are_hardware_safe_macroblock_aligned() {
        assert!(PROBE_WIDTH >= 320 && PROBE_HEIGHT >= 240);
        assert_eq!(PROBE_WIDTH % 16, 0);
        assert_eq!(PROBE_HEIGHT % 16, 0);
        assert!(PROBE_TIMEOUT >= Duration::from_secs(3));
    }

    #[test]
    fn amf_disables_frame_skipping_and_bounds_latency_and_au_size() {
        let args = H264Backend::Amf.low_latency_args(60, 20_000, 60);
        for (flag, expected) in [
            ("-usage", "transcoding"),
            ("-latency", "1"),
            ("-quality", "speed"),
            ("-rc", "cbr"),
            ("-preanalysis", "0"),
            ("-vbaq", "0"),
            ("-filler_data", "0"),
            ("-frame_skipping", "0"),
            ("-async_depth", "1"),
        ] {
            let val = args
                .windows(2)
                .find(|pair| pair[0] == flag)
                .map(|pair| pair[1].as_str());
            assert_eq!(val, Some(expected), "AMF 应设置 {flag} {expected}");
        }
        let max_au = args
            .windows(2)
            .find(|pair| pair[0] == "-max_au_size")
            .and_then(|pair| pair[1].parse::<u32>().ok())
            .expect("AMF 应设置 -max_au_size");
        assert_eq!(max_au, amf_max_au_size_bits(20_000, 60));
        assert!(max_au >= 1_500_000 && max_au <= 2_500_000);
    }
}
