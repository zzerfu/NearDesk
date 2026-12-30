//! 控制与视频会话。
//!
//! 被控端在 [`CONTROL_PORT`](neardesk_protocol::CONTROL_PORT) 上跑一个 WebSocket 服务：
//!
//! ```text
//! Viewer(WebView)  --ws://host:9527-->  HostServer
//!         握手: Hello / Welcome / Reject          (JSON 文本帧)
//!         视频: 28 字节头 + H.264/JPEG 载荷       (二进制帧)
//!         输入: Input{event}                      (JSON 文本帧)
//!         统计: Stats / Ping / Pong               (JSON 文本帧)
//! ```
//!
//! 同一时刻只服务一个主控端：被占用时后来的连接会收到 `Reject{Busy}`；
//! 若旧会话因 Wi-Fi 掉线处于半开僵死状态（超过 5 秒无任何来包），允许新连接抢占接管。
//! 采集与编码跑在独立的阻塞线程上，避免拖慢 tokio 运行时。

use crate::transfer::{default_download_dir, ChunkOutcome, FileReceiver, OfferOutcome};
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use neardesk_capture::{
    is_silent_s16le, AudioSource, CaptureOptions, FrameSource, RawFrame, SystemAudioSource,
    XcapSource,
};
use neardesk_codec::{select_encoder, EncodedFrame, EncoderConfig, VideoEncoder};
use neardesk_input::InputPump;
use neardesk_protocol::{
    auth_proof, check_audio_frame_size, check_file_chunk_size, check_frame_size, constant_time_eq,
    hex_encode, AudioFormat, AudioFrameHeader, AudioStreamInfo, ControlMessage, DisplayOption,
    FileChunkHeader, FrameHeader, InputEvent, PeerInfo, RejectReason, ScreenInfo, VideoFormat,
    AUDIO_FRAME_HEADER_LEN, CONTROL_PORT, FILE_FRAME_HEADER_LEN, FILE_FRAME_MAGIC,
    FRAME_HEADER_LEN, PROTOCOL_VERSION,
};
use serde::Serialize;
use socket2::{SockRef, TcpKeepalive};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse as HandshakeErrorResponse, Request as HandshakeRequest,
    Response as HandshakeResponse,
};
use tokio_tungstenite::tungstenite::http::{Response as HttpResponse, StatusCode};
use tokio_tungstenite::tungstenite::Message;

/// 主控端心跳（3 秒一次）超过此时间无任何入站消息则判定断线。
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(12);
/// 旧会话超过此时间无任何入站消息时，允许新连接抢占接管，避免半开连接把被控端锁死在 Busy。
const STALE_PREEMPT_MS: u64 = 8_000;
/// 两次抢占尝试的最小间隔，避免恶意连接频繁重置活跃会话槽位。
const PREEMPT_COOLDOWN: Duration = Duration::from_secs(3);
/// 同一来源在统计窗口内允许的密码失败次数。
const AUTH_MAX_FAILURES: u32 = 5;
/// 密码失败次数统计窗口。
const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// 连续失败后的锁定时长。
const AUTH_LOCKOUT: Duration = Duration::from_secs(60);
/// 鉴权失败时的人为延迟，降低暴力枚举速度。
const AUTH_FAILURE_DELAY: Duration = Duration::from_millis(250);
/// WebSocket 单次发送超时，防止半开链路永久阻塞发送任务。
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 局域网低延迟推流 TCP 发送缓冲区大小（512 KiB）：
/// 拥塞排队由基于 `FrameAck` 的 `FlowControl`（最多 8 帧在途）与编码器单帧上限控制；
/// 512 KiB 可确保 4K 周期性 IDR / 切屏帧（150~300 KiB）一次写入内核发送窗口，
/// 避免 192 KiB 过小缓冲在 Wi-Fi（10~40ms RTT）下把单个关键帧拆成多轮 RTT 停顿。
const TCP_SEND_BUFFER_BYTES: usize = 512 * 1024;
/// 接收缓冲区保持 512 KiB，确保控制信令与文件上传接收窗口充足且不引入发送侧膨胀。
const TCP_RECV_BUFFER_BYTES: usize = 512 * 1024;
/// H.264 信用流控最大在途帧数。
const H264_MAX_IN_FLIGHT: u32 = 8;
/// JPEG 信用流控最大在途帧数。
const JPEG_MAX_IN_FLIGHT: u32 = 3;
/// H.264 视频通道容量：必须严格大于 `H264_MAX_IN_FLIGHT` 并为编码器 `drain_pending()` 突发排空留足余量，
/// 避免尚未触发 FlowControl 时通道先满而被迫丢弃已编码的 P 帧。
const H264_VIDEO_CHANNEL_CAP: usize = 16;
/// JPEG 视频通道容量（帧间独立，浅缓冲保低延迟）。
const JPEG_VIDEO_CHANNEL_CAP: usize = 3;
/// 编码前等待视频发送队列释放空位的最长阻塞时间（优先在编码前丢弃/跳过原始帧，不破坏 H.264 参考链）。
const PRE_ENCODE_BACKPRESSURE_WAIT: Duration = Duration::from_millis(50);
/// 已编码 H.264 包遭遇瞬态满队时的最长保序等待时间，仅在极端卡死时才转入 `awaiting_idr` 丢弃恢复。
const H264_SEND_WAIT_LIMIT: Duration = Duration::from_millis(200);

/// 采集源工厂。默认用真实屏幕，测试可替换成 [`neardesk_capture::MockFrameSource`]。
pub type SourceFactory = Arc<dyn Fn(CaptureOptions) -> Result<Box<dyn FrameSource>> + Send + Sync>;

/// 默认采集源：真实显示器。
pub fn default_source_factory() -> SourceFactory {
    Arc::new(|opts| Ok(Box::new(XcapSource::with_options(opts)?) as Box<dyn FrameSource>))
}

/// 音频采集源工厂。默认用系统音频，测试可替换成 [`neardesk_capture::MockAudioSource`]。
pub type AudioSourceFactory = Arc<dyn Fn() -> Result<Box<dyn AudioSource>> + Send + Sync>;

/// 默认音频采集源：真实系统音频输出。
pub fn default_audio_source_factory() -> AudioSourceFactory {
    Arc::new(|| Ok(Box::new(SystemAudioSource::new()?) as Box<dyn AudioSource>))
}

/// 会话参数。
#[derive(Clone)]
pub struct SessionOptions {
    pub port: u16,
    /// `None` 表示跟随主屏。
    pub display_id: Option<u32>,
    pub encoder: EncoderConfig,
    /// 空字符串表示不需要密码。
    pub token: String,
    /// 是否把 Cmd 与 Ctrl 互换（mac ↔ Windows 互控时通常需要）。
    pub swap_cmd_ctrl: bool,
    /// 是否允许主控端注入键鼠；关掉就是纯观看模式。
    pub allow_input: bool,
    /// 是否向主控端分享系统音频。
    pub enable_audio: bool,
    /// 被控连接期间是否静音本机扬声器（不影响向主控端共享系统音频）。
    pub mute_host_audio: bool,
    /// 文件接收根目录（默认为系统「下载/NearDesk」）。
    pub receive_dir: PathBuf,
    /// 被控端可选显示器列表（供主控端会话中切换）。
    pub displays: Vec<DisplayOption>,
    pub source_factory: SourceFactory,
    pub audio_source_factory: AudioSourceFactory,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            port: CONTROL_PORT,
            display_id: None,
            encoder: EncoderConfig::default(),
            token: String::new(),
            swap_cmd_ctrl: true,
            allow_input: true,
            enable_audio: true,
            mute_host_audio: false,
            receive_dir: default_download_dir(),
            displays: Vec::new(),
            source_factory: default_source_factory(),
            audio_source_factory: default_audio_source_factory(),
        }
    }
}

impl std::fmt::Debug for SessionOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionOptions")
            .field("port", &self.port)
            .field("display_id", &self.display_id)
            .field("encoder", &self.encoder)
            .field("token_set", &!self.token.is_empty())
            .field("swap_cmd_ctrl", &self.swap_cmd_ctrl)
            .field("allow_input", &self.allow_input)
            .field("enable_audio", &self.enable_audio)
            .field("mute_host_audio", &self.mute_host_audio)
            .field("receive_dir", &self.receive_dir)
            .finish()
    }
}

/// 推流统计快照。
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct StreamStats {
    /// 实际编码并送入发送通道的帧率。
    pub fps: f32,
    /// 真实捕获到的新画面帧率（不含静止超时占位帧）。
    pub capture_fps: f32,
    pub kbps: f32,
    pub frames: u64,
    pub dropped: u64,
    /// 本统计窗口内活跃推流帧之间的最大发送间隔（毫秒），用于暴露瞬时卡顿。
    pub max_frame_gap_ms: u32,
    pub screen_width: u32,
    pub screen_height: u32,
}

/// 会话生命周期事件，交给上层（Tauri）转成前端事件。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    ClientConnected {
        peer: String,
        client: String,
    },
    ClientDisconnected {
        reason: String,
    },
    StreamStarted {
        width: u32,
        height: u32,
        format: VideoFormat,
        encoder: String,
    },
    Stats {
        stats: StreamStats,
    },
    Clipboard {
        text: String,
    },
    TextReceived {
        text: String,
    },
    FileIncoming {
        transfer_id: u32,
        path: String,
        size: u64,
        is_dir: bool,
    },
    FileProgress {
        transfer_id: u32,
        received_bytes: u64,
        total_bytes: u64,
    },
    FileReceived {
        transfer_id: u32,
        path: String,
        saved_path: String,
        size: u64,
        is_dir: bool,
    },
    FileFailed {
        transfer_id: u32,
        message: String,
    },
    FileSignal {
        message: ControlMessage,
    },
    Error {
        message: String,
    },
}

#[derive(Clone)]
struct ActiveOutbox {
    ctrl_tx: mpsc::Sender<Message>,
    file_tx: mpsc::Sender<Message>,
}

struct ActiveSessionHandle {
    last_activity_ms: Arc<AtomicU64>,
    cancel: Arc<Notify>,
    cancel_reason: Arc<Mutex<Option<String>>>,
}

/// 运行中的被控端服务。
pub struct HostServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    stats: Arc<Mutex<StreamStats>>,
    outbox: Arc<Mutex<Option<ActiveOutbox>>>,
    active_session: Arc<Mutex<Option<ActiveSessionHandle>>>,
    receive_dir: Arc<RwLock<PathBuf>>,
    task: Option<JoinHandle<()>>,
}

impl HostServer {
    /// 绑定端口并开始接受连接；立即返回，不阻塞调用方。
    pub async fn start(
        opts: SessionOptions,
        events: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", opts.port))
            .await
            .with_context(|| format!("控制端口 TCP {} 无法监听，可能已被占用", opts.port))?;
        let addr = listener.local_addr()?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(StreamStats::default()));
        let outbox = Arc::new(Mutex::new(None));
        let busy = Arc::new(AtomicBool::new(false));
        let active_session = Arc::new(Mutex::new(None));
        let receive_dir = Arc::new(RwLock::new(opts.receive_dir.clone()));
        let server_started = Instant::now();
        let auth_limiter = Arc::new(AuthLimiter::default());

        let task = tokio::spawn(accept_loop(
            listener,
            opts,
            events,
            shutdown.clone(),
            stats.clone(),
            outbox.clone(),
            busy,
            active_session.clone(),
            receive_dir.clone(),
            server_started,
            auth_limiter,
        ));

        Ok(Self {
            addr,
            shutdown,
            stats,
            outbox,
            active_session,
            receive_dir,
            task: Some(task),
        })
    }

    /// 热更新被控端文件接收目录，无需重启监听服务或断开当前主控会话。
    pub fn set_receive_dir(&self, dir: PathBuf) {
        *self.receive_dir.write().unwrap_or_else(|p| p.into_inner()) = dir;
    }

    /// 主动断开当前已连接的主控端会话，但保持被控端监听服务继续运行。
    pub fn disconnect_client(&self) -> bool {
        let handle = {
            let guard = self
                .active_session
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard
                .as_ref()
                .map(|h| (h.cancel.clone(), h.cancel_reason.clone()))
        };
        if let Some((cancel, cancel_reason)) = handle {
            *cancel_reason.lock().unwrap_or_else(|p| p.into_inner()) =
                Some("被控端主动断开连接".to_string());
            cancel.notify_waiters();
            true
        } else {
            false
        }
    }

    /// 向当前已连接的主控端发送控制消息（用于文件传输信令等）。
    pub async fn send_control(&self, msg: ControlMessage) -> Result<()> {
        let ctrl_tx = self
            .outbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|o| o.ctrl_tx.clone())
            .context("当前没有已连接的主控端")?;
        let json = serde_json::to_string(&msg)?;
        ctrl_tx
            .send(Message::Text(json.into()))
            .await
            .map_err(|_| anyhow::anyhow!("发送通道已关闭"))
    }

    /// 向当前已连接的主控端发送一个文件分片。
    pub async fn send_file_chunk(
        &self,
        transfer_id: u32,
        offset: u64,
        eof: bool,
        data: Vec<u8>,
    ) -> Result<()> {
        check_file_chunk_size(data.len())?;
        let file_tx = self
            .outbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|o| o.file_tx.clone())
            .context("当前没有已连接的主控端")?;
        let header = FileChunkHeader::new(transfer_id, offset, data.len() as u32, eof);
        let mut buf = Vec::with_capacity(FILE_FRAME_HEADER_LEN + data.len());
        buf.extend_from_slice(&header.to_bytes());
        buf.extend_from_slice(&data);
        file_tx
            .send(Message::Binary(buf))
            .await
            .map_err(|_| anyhow::anyhow!("文件发送通道已关闭"))
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn snapshot(&self) -> StreamStats {
        *self
            .stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 通知服务退出；已建立的会话会立刻被取消并随连接关闭而结束。
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let handle = {
            let guard = self
                .active_session
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard
                .as_ref()
                .map(|h| (h.cancel.clone(), h.cancel_reason.clone()))
        };
        if let Some((cancel, cancel_reason)) = handle {
            *cancel_reason.lock().unwrap_or_else(|p| p.into_inner()) =
                Some("被控端已停止服务".to_string());
            cancel.notify_waiters();
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub async fn join(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for HostServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn elapsed_ms(origin: Instant) -> u64 {
    origin.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// 配置 TCP 套接字：关闭 Nagle、开启 TCP Keepalive 并增大收发缓冲区。
fn configure_tcp_stream(stream: &TcpStream) {
    // 禁用 Nagle 算法，消除高频鼠标指令与心跳包的 40~200ms 延迟抖动。
    let _ = stream.set_nodelay(true);

    let sock = SockRef::from(stream);
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(5))
        .with_interval(Duration::from_secs(2));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let keepalive = keepalive.with_retries(3);
    let _ = sock.set_tcp_keepalive(&keepalive);
    let _ = sock.set_send_buffer_size(TCP_SEND_BUFFER_BYTES);
    let _ = sock.set_recv_buffer_size(TCP_RECV_BUFFER_BYTES);
}

const ALLOWED_WEB_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:5173",
    "http://127.0.0.1:5173",
];

fn is_allowed_origin(origin: &str) -> bool {
    ALLOWED_WEB_ORIGINS.contains(&origin)
}

fn check_origin(
    request: &HandshakeRequest,
    response: HandshakeResponse,
) -> std::result::Result<HandshakeResponse, HandshakeErrorResponse> {
    let origin = request
        .headers()
        .get("origin")
        .and_then(|value| value.to_str().ok());
    if origin.is_some_and(|value| !is_allowed_origin(value)) {
        let mut denied = HttpResponse::new(Some("Origin not allowed".to_string()));
        *denied.status_mut() = StatusCode::FORBIDDEN;
        return Err(denied);
    }
    Ok(response)
}

async fn accept_client_ws(
    stream: TcpStream,
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>> {
    tokio_tungstenite::accept_hdr_async(stream, check_origin)
        .await
        .context("WebSocket 握手失败")
}

fn generate_nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| anyhow::anyhow!("生成握手随机数失败：{err}"))?;
    Ok(hex_encode(&bytes))
}

struct AuthFailure {
    failures: u32,
    window_start: Instant,
    blocked_until: Option<Instant>,
}

#[derive(Default)]
struct AuthLimiter {
    entries: Mutex<HashMap<IpAddr, AuthFailure>>,
}

impl AuthLimiter {
    fn is_blocked(&self, ip: IpAddr) -> bool {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if let Some(entry) = guard.get_mut(&ip) {
            if let Some(until) = entry.blocked_until {
                if now < until {
                    return true;
                }
                guard.remove(&ip);
            }
        }
        false
    }

    fn record_failure(&self, ip: IpAddr) {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if guard.len() >= 256 {
            guard.retain(|_, entry| {
                entry.blocked_until.is_some_and(|until| until > now)
                    || now.duration_since(entry.window_start) < AUTH_FAILURE_WINDOW
            });
        }
        let entry = guard.entry(ip).or_insert_with(|| AuthFailure {
            failures: 0,
            window_start: now,
            blocked_until: None,
        });
        if now.duration_since(entry.window_start) > AUTH_FAILURE_WINDOW {
            entry.failures = 0;
            entry.window_start = now;
            entry.blocked_until = None;
        }
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= AUTH_MAX_FAILURES {
            entry.failures = 0;
            entry.blocked_until = Some(now + AUTH_LOCKOUT);
        }
    }

    fn record_success(&self, ip: IpAddr) {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&ip);
    }
}

#[allow(clippy::too_many_arguments)]
async fn accept_loop(
    listener: TcpListener,
    opts: SessionOptions,
    events: mpsc::UnboundedSender<SessionEvent>,
    shutdown: Arc<AtomicBool>,
    stats: Arc<Mutex<StreamStats>>,
    outbox: Arc<Mutex<Option<ActiveOutbox>>>,
    busy: Arc<AtomicBool>,
    active_session: Arc<Mutex<Option<ActiveSessionHandle>>>,
    receive_dir: Arc<RwLock<PathBuf>>,
    server_started: Instant,
    auth_limiter: Arc<AuthLimiter>,
) {
    let mut last_preempt: Option<Instant> = None;
    while !shutdown.load(Ordering::SeqCst) {
        let accepted = tokio::time::timeout(Duration::from_millis(250), listener.accept()).await;
        let (stream, peer) = match accepted {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "接受连接失败");
                continue;
            }
            // 超时只是为了周期性检查 shutdown 标记。
            Err(_) => continue,
        };

        configure_tcp_stream(&stream);

        if auth_limiter.is_blocked(peer.ip()) {
            tokio::spawn(reject_connection(stream, RejectReason::TooManyAttempts));
            continue;
        }

        if busy.swap(true, Ordering::SeqCst) {
            // 若旧连接超过 STALE_PREEMPT_MS 无任何入站包（如 Wi-Fi 掉线半开），主动断开并让位；
            // 同时限制抢占频率，避免被恶意连接反复重置会话。
            let preempt_allowed = last_preempt
                .map(|at| at.elapsed() >= PREEMPT_COOLDOWN)
                .unwrap_or(true);
            let stale_cancel = if preempt_allowed {
                let guard = active_session.lock().unwrap_or_else(|p| p.into_inner());
                guard.as_ref().and_then(|handle| {
                    let now_ms = elapsed_ms(server_started);
                    let last_ms = handle.last_activity_ms.load(Ordering::Relaxed);
                    (now_ms.saturating_sub(last_ms) >= STALE_PREEMPT_MS)
                        .then(|| handle.cancel.clone())
                })
            } else {
                None
            };

            let mut claimed = false;
            if let Some(cancel) = stale_cancel {
                last_preempt = Some(Instant::now());
                tracing::info!(%peer, "检测到旧连接疑似僵死，尝试抢占释放会话槽位");
                cancel.notify_waiters();
                let wait_until = Instant::now() + Duration::from_millis(600);
                while Instant::now() < wait_until {
                    if busy
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        claimed = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }

            if !claimed {
                tokio::spawn(reject_connection(stream, RejectReason::Busy));
                continue;
            }
        }

        let last_activity_ms = Arc::new(AtomicU64::new(elapsed_ms(server_started)));
        let session_cancel = Arc::new(Notify::new());
        let cancel_reason = Arc::new(Mutex::new(None));
        *active_session.lock().unwrap_or_else(|p| p.into_inner()) = Some(ActiveSessionHandle {
            last_activity_ms: last_activity_ms.clone(),
            cancel: session_cancel.clone(),
            cancel_reason: cancel_reason.clone(),
        });

        let opts = opts.clone();
        let events = events.clone();
        let stats = stats.clone();
        let outbox = outbox.clone();
        let busy = busy.clone();
        let active_session = active_session.clone();
        let receive_dir = receive_dir.clone();
        let server_shutdown = shutdown.clone();
        let auth_limiter = auth_limiter.clone();
        tokio::spawn(async move {
            handle_client(
                stream,
                peer,
                opts,
                events,
                stats,
                outbox,
                receive_dir,
                server_shutdown,
                server_started,
                last_activity_ms,
                session_cancel,
                cancel_reason,
                auth_limiter,
            )
            .await;
            *active_session.lock().unwrap_or_else(|p| p.into_inner()) = None;
            busy.store(false, Ordering::SeqCst);
        });
    }
}

async fn reject_connection(stream: TcpStream, reason: RejectReason) {
    let Ok(ws) = accept_client_ws(stream).await else {
        return;
    };
    let (mut sink, _stream) = ws.split();
    let msg = ControlMessage::Reject { reason };
    if let Ok(json) = serde_json::to_string(&msg) {
        let _ = sink.send(Message::Text(json.into())).await;
    }
    let _ = sink.close().await;
}

#[derive(Default)]
struct Counters {
    captured: AtomicU64,
    frames: AtomicU64,
    bytes: AtomicU64,
    dropped: AtomicU64,
    max_frame_gap_ms: AtomicU32,
}

/// 基于主控端 `FrameAck` 的信用窗口流控，避免 TCP 发送缓冲膨胀堆积出数秒延迟。
///
/// 在收到首条 `FrameAck` 前保持未激活状态，确保向后兼容旧版主控端与集成测试。
struct FlowControl {
    enabled: AtomicBool,
    acked_seq: AtomicU32,
    notify_lock: Mutex<()>,
    notify_cvar: Condvar,
}

impl FlowControl {
    fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            acked_seq: AtomicU32::new(0),
            notify_lock: Mutex::new(()),
            notify_cvar: Condvar::new(),
        }
    }

    #[allow(deprecated)]
    fn ack(&self, seq: u32) {
        if !self.enabled.swap(true, Ordering::AcqRel) {
            self.acked_seq.store(seq, Ordering::Release);
            self.notify_all();
            return;
        }
        let updated = self
            .acked_seq
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let diff = seq.wrapping_sub(cur);
                if diff > 0 && diff < u32::MAX / 2 {
                    Some(seq)
                } else {
                    None
                }
            });
        if updated.is_ok() {
            self.notify_all();
        }
    }

    fn notify_all(&self) {
        let _guard = self.notify_lock.lock();
        self.notify_cvar.notify_all();
    }

    fn is_congested(&self, last_sent_seq: u32, max_in_flight: u32) -> bool {
        if last_sent_seq == 0 || !self.enabled.load(Ordering::Acquire) {
            return false;
        }
        let acked = self.acked_seq.load(Ordering::Acquire);
        last_sent_seq.wrapping_sub(acked) >= max_in_flight
    }

    /// 阻塞等待信用窗口释放或超时，收到 FrameAck / 关停信号立即唤醒。
    /// 若收到 `keyframe_request` 且发送队列尚有空位（`allow_keyframe_bypass`），允许优先放行一帧关键帧以解救卡住的解码器；
    /// 队列本身已满时不绕过流控，防止继续向满队列灌帧引发丢帧雪崩。
    #[allow(clippy::too_many_arguments)]
    fn wait_for_credit(
        &self,
        last_sent_seq: u32,
        last_sent_at: Instant,
        max_in_flight: u32,
        shutdown: &AtomicBool,
        keyframe_request: &AtomicBool,
        allow_keyframe_bypass: bool,
        max_wait: Duration,
    ) -> bool {
        let mut waited = false;
        let Ok(mut guard) = self.notify_lock.lock() else {
            return false;
        };
        loop {
            if shutdown.load(Ordering::SeqCst)
                || (allow_keyframe_bypass && keyframe_request.load(Ordering::Acquire))
            {
                break;
            }
            if !self.is_congested(last_sent_seq, max_in_flight) {
                break;
            }
            let elapsed = last_sent_at.elapsed();
            if elapsed >= max_wait {
                break;
            }
            waited = true;
            let remaining = (max_wait - elapsed).min(Duration::from_millis(25));
            let Ok((next_guard, _)) = self.notify_cvar.wait_timeout(guard, remaining) else {
                break;
            };
            guard = next_guard;
        }
        waited
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_client(
    stream: TcpStream,
    peer: SocketAddr,
    opts: SessionOptions,
    events: mpsc::UnboundedSender<SessionEvent>,
    stats: Arc<Mutex<StreamStats>>,
    outbox: Arc<Mutex<Option<ActiveOutbox>>>,
    receive_dir: Arc<RwLock<PathBuf>>,
    server_shutdown: Arc<AtomicBool>,
    server_started: Instant,
    last_activity_ms: Arc<AtomicU64>,
    session_cancel: Arc<Notify>,
    cancel_reason: Arc<Mutex<Option<String>>>,
    auth_limiter: Arc<AuthLimiter>,
) {
    match run_session(
        stream,
        peer,
        opts,
        events.clone(),
        stats,
        outbox,
        receive_dir,
        server_shutdown,
        server_started,
        last_activity_ms,
        session_cancel,
        cancel_reason,
        auth_limiter,
    )
    .await
    {
        Ok(reason) => {
            let _ = events.send(SessionEvent::ClientDisconnected { reason });
        }
        Err(err) => {
            tracing::warn!(error = %err, %peer, "会话异常结束");
            let _ = events.send(SessionEvent::Error {
                message: format!("{err:#}"),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    stream: TcpStream,
    peer: SocketAddr,
    opts: SessionOptions,
    events: mpsc::UnboundedSender<SessionEvent>,
    stats: Arc<Mutex<StreamStats>>,
    outbox: Arc<Mutex<Option<ActiveOutbox>>>,
    receive_dir: Arc<RwLock<PathBuf>>,
    server_shutdown: Arc<AtomicBool>,
    server_started: Instant,
    last_activity_ms: Arc<AtomicU64>,
    session_cancel: Arc<Notify>,
    cancel_reason: Arc<Mutex<Option<String>>>,
    auth_limiter: Arc<AuthLimiter>,
) -> Result<String> {
    let ws = tokio::time::timeout(Duration::from_secs(5), accept_client_ws(stream))
        .await
        .context("WebSocket 握手超时")??;
    let (mut sink, mut incoming) = ws.split();

    // ---- 握手：先下发随机挑战，主控端用 HMAC-SHA256(token, nonce) 应答，密码本身不上线 ----
    let nonce = generate_nonce()?;
    let challenge = ControlMessage::Challenge {
        nonce: nonce.clone(),
    };
    sink.send(Message::Text(serde_json::to_string(&challenge)?.into()))
        .await
        .context("发送握手挑战失败")?;

    let hello = match read_hello(&mut incoming).await? {
        Some(hello) => hello,
        None => return Ok("对端在握手阶段断开".to_string()),
    };
    last_activity_ms.store(elapsed_ms(server_started), Ordering::Relaxed);

    let (version, client, proof, client_codecs, client_audio) = match hello {
        ControlMessage::Hello {
            version,
            client,
            proof,
            codecs,
            audio,
        } => (version, client, proof, codecs, audio),
        other => {
            send_reject(&mut sink, RejectReason::VersionMismatch).await;
            return Err(anyhow::anyhow!("握手消息非法：{other:?}"));
        }
    };

    if version != PROTOCOL_VERSION {
        send_reject(&mut sink, RejectReason::VersionMismatch).await;
        return Ok(format!(
            "协议版本不一致（对端 v{version}，本机 v{PROTOCOL_VERSION}）"
        ));
    }

    if !opts.token.is_empty() {
        let expected = auth_proof(&opts.token, &nonce);
        if !constant_time_eq(expected.as_bytes(), proof.as_bytes()) {
            auth_limiter.record_failure(peer.ip());
            tokio::time::sleep(AUTH_FAILURE_DELAY).await;
            send_reject(&mut sink, RejectReason::BadToken).await;
            return Ok("连接密码错误".to_string());
        }
    }
    auth_limiter.record_success(peer.ip());

    // ---- 准备采集源（可能触发 macOS 录屏权限提示） ----
    let config = opts.encoder.clone().sanitized();
    let factory = opts.source_factory.clone();
    let capture_opts = CaptureOptions {
        display_id: opts.display_id,
        fps: config.fps,
        max_width: config.max_width,
    };
    let source = match tokio::task::spawn_blocking(move || factory(capture_opts)).await {
        Ok(Ok(source)) => source,
        Ok(Err(err)) => {
            send_reject(&mut sink, RejectReason::Unavailable).await;
            return Err(err.context("初始化采集源失败，请检查录屏权限"));
        }
        Err(err) => {
            send_reject(&mut sink, RejectReason::Unavailable).await;
            return Err(anyhow::anyhow!("采集源初始化任务失败：{err}"));
        }
    };

    let display = source.display().clone();
    let screen = ScreenInfo {
        width: display.width,
        height: display.height,
        scale_factor: display.scale_factor.max(0.1),
        origin_x: display.x,
        origin_y: display.y,
    };
    let shared_screen = Arc::new(Mutex::new(screen));

    // 在阻塞线程中完成硬件编码器选择/首次探测，避免阻塞 tokio 运行时。
    let config_for_encoder = config.clone();
    let codecs_for_encoder = client_codecs.clone();
    let encoder = tokio::task::spawn_blocking(move || {
        select_encoder(config_for_encoder, &codecs_for_encoder)
    })
    .await
    .context("初始化视频编码器任务失败")?;

    let video_format = encoder.format();
    let encoder_name = encoder.backend_name().to_string();

    // 音频初始化失败不阻断画面控制：降级为纯画面推流并在 Welcome 中将 audio 设为 None。
    let (audio_source, welcome_audio) = if opts.enable_audio && client_audio {
        let audio_factory = opts.audio_source_factory.clone();
        match tokio::task::spawn_blocking(move || audio_factory()).await {
            Ok(Ok(src)) => {
                let fmt = src.format();
                (
                    Some(src),
                    Some(AudioStreamInfo {
                        format: AudioFormat::PcmS16Le,
                        sample_rate: fmt.sample_rate,
                        channels: fmt.channels,
                    }),
                )
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "系统音频采集不可用，本次会话仅推流画面");
                (None, None)
            }
            Err(err) => {
                tracing::warn!(error = %err, "系统音频采集初始化任务失败，本次会话仅推流画面");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    let displays = if opts.displays.is_empty() {
        Vec::new()
    } else {
        tokio::task::spawn_blocking(neardesk_capture::list_displays)
            .await
            .ok()
            .and_then(|res| res.ok())
            .map(|list| {
                list.into_iter()
                    .map(|d| DisplayOption {
                        id: d.id,
                        name: d.name,
                        width: d.width,
                        height: d.height,
                        is_primary: d.is_primary,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| opts.displays.clone())
    };

    let initial_host_mute = if opts.mute_host_audio {
        match tokio::task::spawn_blocking(neardesk_capture::HostAudioMuteGuard::mute).await {
            Ok(Ok(guard)) => Some(guard),
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "静音被控端本机扬声器失败，本次会话将保持原音量");
                None
            }
            Err(err) => {
                tracing::warn!(error = %err, "静音被控端本机扬声器任务失败");
                None
            }
        }
    } else {
        None
    };
    let host_audio_muted = initial_host_mute.is_some();
    let host_mute_guard = Arc::new(tokio::sync::Mutex::new(initial_host_mute));

    let welcome = ControlMessage::Welcome {
        version: PROTOCOL_VERSION,
        host: host_name(),
        os: std::env::consts::OS.to_string(),
        screen,
        fps: config.fps,
        bitrate_kbps: config.bitrate_kbps,
        max_width: config.max_width,
        format: video_format,
        encoder: encoder_name.clone(),
        audio: welcome_audio,
        displays,
        active_display_id: Some(display.id),
        swap_cmd_ctrl: opts.swap_cmd_ctrl,
        allow_input: opts.allow_input,
        host_audio_muted,
    };
    sink.send(Message::Text(serde_json::to_string(&welcome)?.into()))
        .await
        .context("发送 Welcome 失败")?;

    let _ = events.send(SessionEvent::ClientConnected {
        peer: peer.to_string(),
        client,
    });
    let _ = events.send(SessionEvent::StreamStarted {
        width: screen.width,
        height: screen.height,
        format: video_format,
        encoder: encoder_name,
    });

    // ---- 四通道分离：高优先级控制信令 + 低延迟音频流 + 视频流 + 低优先级文件传输 ----
    // 只要客户端支持 H.264，即按 H264_VIDEO_CHANNEL_CAP 分配通道（兼容会话中从 JPEG 切到 H.264），
    // 确保通道容量严格大于 FlowControl 的 max_in_flight，不在通道层误丢已编码 P 帧。
    let video_cap = if video_format == VideoFormat::H264
        || client_codecs.contains(&VideoFormat::H264)
    {
        H264_VIDEO_CHANNEL_CAP
    } else {
        JPEG_VIDEO_CHANNEL_CAP
    };
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<Message>(32);
    let (audio_tx, audio_rx) = mpsc::channel::<Message>(16);
    let (video_tx, video_rx) = mpsc::channel::<Message>(video_cap);
    let (file_tx, file_rx) = mpsc::channel::<Message>(16);
    let (capture_done_tx, mut capture_done_rx) = oneshot::channel::<String>();

    *outbox.lock().unwrap_or_else(|p| p.into_inner()) = Some(ActiveOutbox {
        ctrl_tx: ctrl_tx.clone(),
        file_tx,
    });

    let input = InputPump::spawn(shared_screen.clone(), opts.swap_cmd_ctrl, opts.allow_input);
    let input_tx = input.tx.clone();
    let shutdown = Arc::new(AtomicBool::new(false));
    let keyframe_request = Arc::new(AtomicBool::new(true));
    let audio_enabled = Arc::new(AtomicBool::new(true));
    let counters = Arc::new(Counters::default());
    let flow = Arc::new(FlowControl::new());

    let (reconfig_tx, reconfig_rx) = mpsc::channel::<CaptureCommand>(8);
    let mut writer = tokio::spawn(writer_loop(ctrl_rx, audio_rx, video_rx, file_rx, sink));
    let mut reader = tokio::spawn(reader_loop(
        incoming,
        input_tx,
        ctrl_tx.clone(),
        keyframe_request.clone(),
        audio_enabled.clone(),
        host_mute_guard.clone(),
        flow.clone(),
        events.clone(),
        receive_dir,
        server_started,
        last_activity_ms,
        reconfig_tx,
    ));

    let audio_handle = if let Some(src) = audio_source {
        Some(spawn_audio(
            src,
            audio_tx,
            shutdown.clone(),
            audio_enabled,
            counters.clone(),
        ))
    } else {
        drop(audio_tx);
        None
    };

    let capture = spawn_capture(
        source,
        encoder,
        config,
        opts.source_factory.clone(),
        client_codecs,
        shared_screen.clone(),
        video_tx,
        shutdown.clone(),
        keyframe_request.clone(),
        counters.clone(),
        flow.clone(),
        events.clone(),
        capture_done_tx,
        reconfig_rx,
    );

    let stats_task = tokio::spawn(stats_loop(
        ctrl_tx.clone(),
        counters.clone(),
        stats.clone(),
        events.clone(),
        shared_screen.clone(),
        shutdown.clone(),
    ));

    // 任一方向结束、采集线程异常退出、旧会话被抢占、或者被控端停止服务，会话即结束。
    let mut stop_poll = tokio::time::interval(Duration::from_millis(300));
    stop_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let reason = tokio::select! {
        result = &mut reader => result.unwrap_or_else(|err| format!("读取任务失败：{err}")),
        result = &mut writer => result.unwrap_or_else(|err| format!("发送任务失败：{err}")),
        capture_reason = &mut capture_done_rx => {
            capture_reason.unwrap_or_else(|_| "画面采集线程已停止".to_string())
        }
        _ = session_cancel.notified() => {
            cancel_reason
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
                .unwrap_or_else(|| "被新连接接管（旧连接无响应）".to_string())
        }
        _ = async {
            loop {
                stop_poll.tick().await;
                if server_shutdown.load(Ordering::SeqCst) {
                    break;
                }
            }
        } => "被控端已停止服务".to_string(),
    };

    if let Ok(json) = serde_json::to_string(&ControlMessage::Bye {
        reason: reason.clone(),
    }) {
        let _ = ctrl_tx.try_send(Message::Text(json.into()));
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    *outbox.lock().unwrap_or_else(|p| p.into_inner()) = None;
    shutdown.store(true, Ordering::SeqCst);
    flow.notify_all();
    stats_task.abort();
    reader.abort();
    writer.abort();
    if let Some(handle) = audio_handle {
        let _ = handle.join();
    }
    if let Some(guard) = host_mute_guard.lock().await.take() {
        let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
    }
    drop(capture);
    drop(input);
    let end_screen = screen_snapshot(&shared_screen);
    *stats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = StreamStats {
        screen_width: end_screen.width,
        screen_height: end_screen.height,
        ..Default::default()
    };

    Ok(reason)
}

async fn read_hello<S>(incoming: &mut S) -> Result<Option<ControlMessage>>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let next = tokio::time::timeout_at(deadline, incoming.next()).await;
        match next {
            Err(_) => anyhow::bail!("等待握手消息超时"),
            Ok(None) => return Ok(None),
            Ok(Some(Err(err))) => anyhow::bail!("握手消息读取失败：{err}"),
            Ok(Some(Ok(Message::Text(text)))) => {
                let msg: ControlMessage =
                    serde_json::from_str(text.as_str()).context("握手消息不是合法 JSON")?;
                return Ok(Some(msg));
            }
            Ok(Some(Ok(_))) => continue,
        }
    }
}

async fn send_reject<S>(sink: &mut S, reason: RejectReason)
where
    S: futures_util::Sink<Message> + Unpin,
{
    let msg = ControlMessage::Reject { reason };
    if let Ok(json) = serde_json::to_string(&msg) {
        let _ = sink.send(Message::Text(json.into())).await;
        let _ = sink.close().await;
    }
}

async fn writer_loop(
    mut ctrl_rx: mpsc::Receiver<Message>,
    mut audio_rx: mpsc::Receiver<Message>,
    mut video_rx: mpsc::Receiver<Message>,
    mut file_rx: mpsc::Receiver<Message>,
    mut sink: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<TcpStream>,
        Message,
    >,
) -> String {
    let mut audio_open = true;
    let mut file_open = true;
    loop {
        // 调度优先级：ctrl（键鼠/心跳/统计）→ video（低延迟画面）→ audio（PCM 音频）→ file（文件分片）。
        // 视频优先于音频，避免 48kHz 未压缩 PCM 音频小包突发插队拖慢视频帧到达间隔；
        // 视频受 60fps 节拍控制，音频在帧间隙依然能及时发出而不断音。
        let message = tokio::select! {
            biased;
            msg = ctrl_rx.recv() => match msg {
                Some(m) => m,
                None => break,
            },
            msg = video_rx.recv() => match msg {
                Some(m) => m,
                None => break,
            },
            msg = audio_rx.recv(), if audio_open => match msg {
                Some(m) => m,
                None => {
                    audio_open = false;
                    continue;
                }
            },
            msg = file_rx.recv(), if file_open => match msg {
                Some(m) => m,
                None => {
                    file_open = false;
                    continue;
                }
            },
        };
        match tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(message)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return "网络发送失败".to_string(),
            Err(_) => return "网络发送超时，连接可能已中断".to_string(),
        }
    }
    let _ = sink.close().await;
    "会话已关闭".to_string()
}

fn send_ctrl_msg(ctrl_tx: &mpsc::Sender<Message>, msg: &ControlMessage) {
    if let Ok(json) = serde_json::to_string(msg) {
        let _ = ctrl_tx.try_send(Message::Text(json.into()));
    }
}

#[allow(clippy::too_many_arguments)]
async fn reader_loop(
    mut incoming: futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<TcpStream>>,
    input_tx: mpsc::Sender<InputEvent>,
    ctrl_tx: mpsc::Sender<Message>,
    keyframe_request: Arc<AtomicBool>,
    audio_enabled: Arc<AtomicBool>,
    host_mute_guard: Arc<tokio::sync::Mutex<Option<neardesk_capture::HostAudioMuteGuard>>>,
    flow: Arc<FlowControl>,
    events: mpsc::UnboundedSender<SessionEvent>,
    receive_dir: Arc<RwLock<PathBuf>>,
    server_started: Instant,
    last_activity_ms: Arc<AtomicU64>,
    reconfig_tx: mpsc::Sender<CaptureCommand>,
) -> String {
    // 主控端每 3 秒发一次 Ping；12 秒收不到任何消息即判定掉线，避免长时间占死会话槽位。
    let initial_dir = receive_dir
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let mut file_receiver = FileReceiver::new(initial_dir);
    loop {
        let next = tokio::time::timeout(SESSION_IDLE_TIMEOUT, incoming.next()).await;
        let message = match next {
            Err(_) => return "心跳超时，主控端可能已离线".to_string(),
            Ok(None) => return "主控端已断开".to_string(),
            Ok(Some(Err(err))) => return format!("连接异常：{err}"),
            Ok(Some(Ok(message))) => {
                last_activity_ms.store(elapsed_ms(server_started), Ordering::Relaxed);
                message
            }
        };

        match message {
            Message::Text(text) => {
                let Ok(command) = serde_json::from_str::<ControlMessage>(text.as_str()) else {
                    tracing::debug!("忽略无法解析的控制消息");
                    continue;
                };
                match command {
                    ControlMessage::Input { event } => {
                        if let InputEvent::Text { ref content } = event {
                            let _ = events.send(SessionEvent::TextReceived {
                                text: content.clone(),
                            });
                        }
                        // 输入队列满了就丢弃这一条，宁可丢事件也不阻塞画面。
                        let _ = input_tx.try_send(event);
                    }
                    ControlMessage::RequestKeyframe => {
                        keyframe_request.store(true, Ordering::SeqCst);
                    }
                    ControlMessage::SetAudio {
                        enabled,
                        host_muted,
                    } => {
                        audio_enabled.store(enabled, Ordering::Release);
                        if let Some(should_mute_host) = host_muted {
                            let mut slot = host_mute_guard.lock().await;
                            if should_mute_host {
                                if slot.is_none() {
                                    match tokio::task::spawn_blocking(
                                        neardesk_capture::HostAudioMuteGuard::mute,
                                    )
                                    .await
                                    {
                                        Ok(Ok(guard)) => *slot = Some(guard),
                                        Ok(Err(err)) => {
                                            tracing::warn!(
                                                error = %err,
                                                "动态静音被控端本机扬声器失败"
                                            );
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                error = %err,
                                                "动态静音被控端本机扬声器任务失败"
                                            );
                                        }
                                    }
                                }
                            } else {
                                let guard = slot.take();
                                let _ = tokio::task::spawn_blocking(move || {
                                    drop(guard);
                                    let _ = neardesk_capture::unmute_host_audio();
                                })
                                .await;
                            }
                        }
                    }
                    ControlMessage::SetQuality {
                        fps,
                        bitrate_kbps,
                        max_width,
                        jpeg_quality,
                    } => {
                        let _ = reconfig_tx.try_send(CaptureCommand::Quality {
                            fps: fps.clamp(1, 60),
                            bitrate_kbps: bitrate_kbps.clamp(500, 100_000),
                            max_width: max_width.clamp(320, 3840),
                            jpeg_quality: jpeg_quality.clamp(20, 95),
                        });
                    }
                    ControlMessage::SetDisplay { display_id } => {
                        let _ = reconfig_tx.try_send(CaptureCommand::Display { display_id });
                    }
                    ControlMessage::FrameAck { sequence } => {
                        flow.ack(sequence);
                    }
                    ControlMessage::Ping { ts_ms } => {
                        send_ctrl_msg(&ctrl_tx, &ControlMessage::Pong { ts_ms });
                    }
                    ControlMessage::Clipboard { text } => {
                        let _ = events.send(SessionEvent::Clipboard { text });
                    }
                    ControlMessage::FileOffer {
                        transfer_id,
                        path,
                        size,
                        is_dir,
                    } => {
                        let current_dir = receive_dir
                            .read()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone();
                        file_receiver.set_root(current_dir);
                        let _ = events.send(SessionEvent::FileIncoming {
                            transfer_id,
                            path: path.clone(),
                            size,
                            is_dir,
                        });
                        match file_receiver.offer(transfer_id, &path, size, is_dir) {
                            Ok(OfferOutcome::Accepted) => {
                                send_ctrl_msg(
                                    &ctrl_tx,
                                    &ControlMessage::FileAccept { transfer_id },
                                );
                            }
                            Ok(OfferOutcome::Completed { saved_path }) => {
                                send_ctrl_msg(
                                    &ctrl_tx,
                                    &ControlMessage::FileComplete {
                                        transfer_id,
                                        saved_path: saved_path.clone(),
                                    },
                                );
                                let _ = events.send(SessionEvent::FileReceived {
                                    transfer_id,
                                    path,
                                    saved_path,
                                    size,
                                    is_dir,
                                });
                            }
                            Err(err) => {
                                let message = format!("{err:#}");
                                send_ctrl_msg(
                                    &ctrl_tx,
                                    &ControlMessage::FileError {
                                        transfer_id,
                                        message: message.clone(),
                                    },
                                );
                                let _ = events.send(SessionEvent::FileFailed {
                                    transfer_id,
                                    message,
                                });
                            }
                        }
                    }
                    ControlMessage::FileCancel { transfer_id } => {
                        if file_receiver.cancel(transfer_id).is_some() {
                            let _ = events.send(SessionEvent::FileFailed {
                                transfer_id,
                                message: "发送端已取消".to_string(),
                            });
                        } else {
                            let _ = events.send(SessionEvent::FileSignal {
                                message: ControlMessage::FileCancel { transfer_id },
                            });
                        }
                    }
                    msg @ (ControlMessage::FileAccept { .. }
                    | ControlMessage::FileAck { .. }
                    | ControlMessage::FileComplete { .. }
                    | ControlMessage::FileError { .. }) => {
                        let _ = events.send(SessionEvent::FileSignal { message: msg });
                    }
                    ControlMessage::Bye { reason } => {
                        return format!("主控端主动断开：{reason}");
                    }
                    ControlMessage::Pong { .. } => {}
                    other => tracing::debug!(?other, "忽略未处理的控制消息"),
                }
            }
            Message::Binary(bytes) => {
                if bytes.len() >= FILE_FRAME_HEADER_LEN
                    && u16::from_be_bytes([bytes[0], bytes[1]]) == FILE_FRAME_MAGIC
                {
                    let header = match FileChunkHeader::from_bytes(&bytes[..FILE_FRAME_HEADER_LEN])
                    {
                        Ok(h) => h,
                        Err(err) => {
                            tracing::warn!(error = %err, "忽略非法文件分片帧头");
                            continue;
                        }
                    };
                    let payload = &bytes[FILE_FRAME_HEADER_LEN..];
                    if payload.len() != header.length as usize
                        || check_file_chunk_size(payload.len()).is_err()
                    {
                        let message = "文件分片长度与帧头不匹配".to_string();
                        let _ = file_receiver.cancel(header.transfer_id);
                        send_ctrl_msg(
                            &ctrl_tx,
                            &ControlMessage::FileError {
                                transfer_id: header.transfer_id,
                                message: message.clone(),
                            },
                        );
                        let _ = events.send(SessionEvent::FileFailed {
                            transfer_id: header.transfer_id,
                            message,
                        });
                        continue;
                    }

                    let (rel_path, expected_size) = file_receiver
                        .active_info(header.transfer_id)
                        .map(|(p, s)| (p.to_string(), s))
                        .unwrap_or_default();

                    match file_receiver.write_chunk(
                        header.transfer_id,
                        header.offset,
                        payload,
                        header.is_eof(),
                    ) {
                        Ok(ChunkOutcome::Progress {
                            received_bytes,
                            should_ack,
                        }) => {
                            let _ = events.send(SessionEvent::FileProgress {
                                transfer_id: header.transfer_id,
                                received_bytes,
                                total_bytes: expected_size,
                            });
                            if should_ack {
                                send_ctrl_msg(
                                    &ctrl_tx,
                                    &ControlMessage::FileAck {
                                        transfer_id: header.transfer_id,
                                        received_bytes,
                                    },
                                );
                            }
                        }
                        Ok(ChunkOutcome::Completed {
                            saved_path,
                            total_bytes,
                        }) => {
                            send_ctrl_msg(
                                &ctrl_tx,
                                &ControlMessage::FileComplete {
                                    transfer_id: header.transfer_id,
                                    saved_path: saved_path.clone(),
                                },
                            );
                            let _ = events.send(SessionEvent::FileReceived {
                                transfer_id: header.transfer_id,
                                path: rel_path,
                                saved_path,
                                size: total_bytes,
                                is_dir: false,
                            });
                        }
                        Err(err) => {
                            let message = format!("{err:#}");
                            send_ctrl_msg(
                                &ctrl_tx,
                                &ControlMessage::FileError {
                                    transfer_id: header.transfer_id,
                                    message: message.clone(),
                                },
                            );
                            let _ = events.send(SessionEvent::FileFailed {
                                transfer_id: header.transfer_id,
                                message,
                            });
                        }
                    }
                }
            }
            Message::Ping(payload) => {
                let _ = ctrl_tx.try_send(Message::Pong(payload));
            }
            Message::Close(_) => return "主控端关闭了连接".to_string(),
            _ => {}
        }
    }
}

struct CaptureExitGuard {
    tx: Option<oneshot::Sender<String>>,
    reason: String,
}

impl Drop for CaptureExitGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(std::mem::take(&mut self.reason));
        }
    }
}

/// Windows 采集会话期间将系统定时器精度提升至 1ms，避免默认 15.6ms 粒度导致 sleep 过睡掉帧。
#[cfg(windows)]
struct HighResTimerGuard(bool);

#[cfg(windows)]
impl HighResTimerGuard {
    fn acquire() -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(period: u32) -> u32;
        }
        Self(unsafe { timeBeginPeriod(1) } == 0)
    }
}

#[cfg(windows)]
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.0 {
            #[link(name = "winmm")]
            extern "system" {
                fn timeEndPeriod(period: u32) -> u32;
            }
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

#[cfg(not(windows))]
struct HighResTimerGuard;

#[cfg(not(windows))]
impl HighResTimerGuard {
    fn acquire() -> Self {
        Self
    }
}

/// Windows 远控会话期间阻止系统因空闲进入 S3 睡眠或自动息屏，会话结束时自动恢复原有电源策略。
/// 必须在同一条专用 OS 线程（`neardesk-capture`）上获取与释放，符合 `SetThreadExecutionState` 的线程作用域要求。
#[cfg(windows)]
struct KeepAwakeGuard(bool);

#[cfg(windows)]
impl KeepAwakeGuard {
    fn acquire() -> Self {
        const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
        const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        #[link(name = "kernel32")]
        extern "system" {
            fn SetThreadExecutionState(es_flags: u32) -> u32;
        }
        let prev = unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)
        };
        Self(prev != 0)
    }
}

#[cfg(windows)]
impl Drop for KeepAwakeGuard {
    fn drop(&mut self) {
        if self.0 {
            const ES_CONTINUOUS: u32 = 0x8000_0000;
            #[link(name = "kernel32")]
            extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

#[cfg(not(windows))]
struct KeepAwakeGuard;

#[cfg(not(windows))]
impl KeepAwakeGuard {
    fn acquire() -> Self {
        Self
    }
}

/// Windows 远控推流期间仅解除 Windows 11 后台进程节能限流（EcoQoS），
/// 不再将进程提升到 `ABOVE_NORMAL_PRIORITY_CLASS`，避免在 CPU 满载的 3D 游戏中与游戏主线程争抢时间片。
#[cfg(windows)]
struct StreamingPriorityGuard {
    disabled_eco_qos: bool,
}

#[cfg(windows)]
impl StreamingPriorityGuard {
    fn acquire() -> Self {
        use std::ffi::c_void;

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
            fn GetCurrentProcess() -> *mut c_void;
            fn SetProcessInformation(
                h_process: *mut c_void,
                process_information_class: i32,
                process_information: *mut c_void,
                process_information_size: u32,
            ) -> i32;
        }

        let proc_handle = unsafe { GetCurrentProcess() };
        let mut throttle = ProcessPowerThrottlingState {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            state_mask: 0,
        };
        let disabled_eco_qos = unsafe {
            SetProcessInformation(
                proc_handle,
                PROCESS_POWER_THROTTLING,
                &mut throttle as *mut _ as *mut c_void,
                std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
            ) != 0
        };

        Self { disabled_eco_qos }
    }
}

#[cfg(windows)]
impl Drop for StreamingPriorityGuard {
    fn drop(&mut self) {
        use std::ffi::c_void;

        const PROCESS_POWER_THROTTLING: i32 = 4;
        const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;

        #[repr(C)]
        struct ProcessPowerThrottlingState {
            version: u32,
            control_mask: u32,
            state_mask: u32,
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn SetProcessInformation(
                h_process: *mut c_void,
                process_information_class: i32,
                process_information: *mut c_void,
                process_information_size: u32,
            ) -> i32;
        }

        if self.disabled_eco_qos {
            let proc_handle = unsafe { GetCurrentProcess() };
            let mut reset = ProcessPowerThrottlingState {
                version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                control_mask: 0,
                state_mask: 0,
            };
            unsafe {
                let _ = SetProcessInformation(
                    proc_handle,
                    PROCESS_POWER_THROTTLING,
                    &mut reset as *mut _ as *mut c_void,
                    std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
                );
            }
        }
    }
}

#[cfg(not(windows))]
struct StreamingPriorityGuard;

#[cfg(not(windows))]
impl StreamingPriorityGuard {
    fn acquire() -> Self {
        Self
    }
}

/// 在调用 `encoder.encode()` 之前检查发送队列余量，必要时短时等待 `writer_loop` 消化积压。
///
/// 在编码前跳过原始帧不会破坏 H.264 帧间参考链（编码器未消费该帧，下一帧依然基于上次成功发出的参考帧编码），
/// 远优于编码后因为通道满而丢弃 P 帧。返回 `true` 表示通道尚有空位可以继续编码。
fn wait_for_video_capacity(
    video_tx: &mpsc::Sender<Message>,
    shutdown: &AtomicBool,
    min_free: usize,
    max_wait: Duration,
) -> bool {
    if video_tx.capacity() >= min_free {
        return true;
    }
    let deadline = Instant::now() + max_wait;
    while !shutdown.load(Ordering::SeqCst) {
        if video_tx.is_closed() {
            return false;
        }
        if video_tx.capacity() >= min_free {
            return true;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    video_tx.capacity() > 0 && !video_tx.is_closed()
}

fn record_sent_frame(
    counters: &Counters,
    len: usize,
    sequence: u32,
    last_sent_seq: &mut u32,
    last_sent_at: &mut Instant,
) {
    let now = Instant::now();
    if *last_sent_seq > 0 {
        let gap_ms = now.saturating_duration_since(*last_sent_at).as_millis();
        // 超过 1 秒的无帧间隔属于静止桌面唤醒，不计作推流卡顿；
        // 活跃推流期间的瞬时停顿（< 1000ms）完整记入窗口最大值。
        if gap_ms < 1000 {
            counters
                .max_frame_gap_ms
                .fetch_max(gap_ms as u32, Ordering::Relaxed);
        }
    }
    counters.frames.fetch_add(1, Ordering::Relaxed);
    counters.bytes.fetch_add(len as u64, Ordering::Relaxed);
    *last_sent_seq = sequence;
    *last_sent_at = now;
}

/// 尝试将已编码的帧送入 `video_tx`；若发生 H.264 参考链断裂返回 `true` 以通知编码器立即重建 IDR。
#[allow(clippy::too_many_arguments)]
fn dispatch_encoded_frame(
    packet: EncodedFrame,
    video_tx: &mpsc::Sender<Message>,
    shutdown: &AtomicBool,
    keyframe_request: &AtomicBool,
    awaiting_idr: &mut bool,
    counters: &Counters,
    last_sent_seq: &mut u32,
    last_sent_at: &mut Instant,
) -> bool {
    if packet.format == VideoFormat::H264 {
        if *awaiting_idr {
            if !packet.keyframe {
                // 上游参考帧已丢失，直接丢弃依赖断链的 P 帧，避免给解码器送入必花屏/报错的数据。
                counters.dropped.fetch_add(1, Ordering::Relaxed);
                keyframe_request.store(true, Ordering::SeqCst);
                return false;
            }
            *awaiting_idr = false;
        }
    } else {
        *awaiting_idr = false;
    }

    // 使用会话级连续序号，编码器重建（画质切换 / 切换显示器）后不会回到 0，
    // 保证 FlowControl 与主控端帧序号始终单调递增。
    let sequence = last_sent_seq.wrapping_add(1);
    let header = FrameHeader::new(
        packet.format,
        packet.keyframe,
        packet.width,
        packet.height,
        sequence,
        packet.pts_ms,
    );
    let payload_len = packet.data.len();
    if check_frame_size(payload_len).is_err() {
        counters.dropped.fetch_add(1, Ordering::Relaxed);
        if packet.format == VideoFormat::H264 {
            *awaiting_idr = true;
            keyframe_request.store(true, Ordering::SeqCst);
            return true;
        }
        return false;
    }

    let mut buffer = Vec::with_capacity(FRAME_HEADER_LEN + payload_len);
    buffer.extend_from_slice(&header.to_bytes());
    buffer.extend_from_slice(&packet.data);
    let len = buffer.len();

    if packet.format == VideoFormat::H264 {
        let mut pending_msg = Message::Binary(buffer);
        let deadline = Instant::now() + H264_SEND_WAIT_LIMIT;
        loop {
            match video_tx.try_send(pending_msg) {
                Ok(()) => {
                    record_sent_frame(counters, len, sequence, last_sent_seq, last_sent_at);
                    return false;
                }
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    if shutdown.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        counters.dropped.fetch_add(1, Ordering::Relaxed);
                        *awaiting_idr = true;
                        keyframe_request.store(true, Ordering::SeqCst);
                        return true;
                    }
                    pending_msg = returned;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    counters.dropped.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
            }
        }
    }

    match video_tx.try_send(Message::Binary(buffer)) {
        Ok(()) => {
            record_sent_frame(counters, len, sequence, last_sent_seq, last_sent_at);
        }
        Err(_) => {
            // JPEG 每帧独立，通道满时直接丢帧保低延迟。
            counters.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    false
}

fn spawn_audio(
    mut source: Box<dyn AudioSource>,
    audio_tx: mpsc::Sender<Message>,
    shutdown: Arc<AtomicBool>,
    audio_enabled: Arc<AtomicBool>,
    counters: Arc<Counters>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("neardesk-audio".into())
        .spawn(move || {
            let mut sequence = 0u32;
            let mut silent_streak = 0u32;
            while !shutdown.load(Ordering::SeqCst) {
                match source.next_chunk(Duration::from_millis(50)) {
                    Ok(None) => continue,
                    Ok(Some(chunk)) => {
                        if !audio_enabled.load(Ordering::Acquire) {
                            silent_streak = 0;
                            continue;
                        }
                        if is_silent_s16le(&chunk.pcm_s16le) {
                            silent_streak = silent_streak.saturating_add(1);
                            // 连续静音超过约 500ms 后暂停发送静音帧，节省局域网带宽。
                            if silent_streak > 25 {
                                continue;
                            }
                        } else {
                            silent_streak = 0;
                        }
                        if check_audio_frame_size(chunk.pcm_s16le.len()).is_err() {
                            continue;
                        }
                        sequence = sequence.wrapping_add(1);
                        let header = AudioFrameHeader::new(
                            AudioFormat::PcmS16Le,
                            chunk.channels,
                            chunk.sample_rate,
                            sequence,
                            chunk.pts_ms,
                        );
                        let mut buffer =
                            Vec::with_capacity(AUDIO_FRAME_HEADER_LEN + chunk.pcm_s16le.len());
                        buffer.extend_from_slice(&header.to_bytes());
                        buffer.extend_from_slice(&chunk.pcm_s16le);
                        let len = buffer.len();
                        if audio_tx.try_send(Message::Binary(buffer)).is_ok() {
                            counters.bytes.fetch_add(len as u64, Ordering::Relaxed);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "系统音频采集已停止，本次会话继续仅推流画面");
                        break;
                    }
                }
            }
        })
        .expect("创建音频采集线程失败")
}

/// 会话进行中的采集/编码重配指令。
enum CaptureCommand {
    Quality {
        fps: u32,
        bitrate_kbps: u32,
        max_width: u32,
        jpeg_quality: u8,
    },
    Display {
        display_id: Option<u32>,
    },
}

fn screen_snapshot(screen: &Arc<Mutex<ScreenInfo>>) -> ScreenInfo {
    *screen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[allow(clippy::too_many_arguments)]
fn spawn_capture(
    source: Box<dyn FrameSource>,
    mut encoder: Box<dyn VideoEncoder>,
    mut config: EncoderConfig,
    factory: SourceFactory,
    client_codecs: Vec<VideoFormat>,
    shared_screen: Arc<Mutex<ScreenInfo>>,
    video_tx: mpsc::Sender<Message>,
    shutdown: Arc<AtomicBool>,
    keyframe_request: Arc<AtomicBool>,
    counters: Arc<Counters>,
    flow: Arc<FlowControl>,
    events: mpsc::UnboundedSender<SessionEvent>,
    capture_done_tx: oneshot::Sender<String>,
    mut reconfig_rx: mpsc::Receiver<CaptureCommand>,
) -> std::thread::JoinHandle<()> {
    let mut source: Option<Box<dyn FrameSource>> = Some(source);
    let mut frame_budget = Duration::from_micros(1_000_000 / u64::from(config.fps.max(1)));
    let mut max_in_flight = if encoder.format() == VideoFormat::H264 {
        H264_MAX_IN_FLIGHT
    } else {
        JPEG_MAX_IN_FLIGHT
    };

    std::thread::Builder::new()
        .name("neardesk-capture".into())
        .spawn(move || {
            let _timer_guard = HighResTimerGuard::acquire();
            let _keep_awake_guard = KeepAwakeGuard::acquire();
            let _priority_guard = StreamingPriorityGuard::acquire();
            let mut exit_guard = CaptureExitGuard {
                tx: Some(capture_done_tx),
                reason: "画面采集已停止".to_string(),
            };
            let mut last_sent_seq = 0u32;
            let mut last_sent_at = Instant::now();
            let mut last_frame: Option<RawFrame> = None;
            let mut awaiting_idr = false;

            while !shutdown.load(Ordering::SeqCst) {
                while let Ok(command) = reconfig_rx.try_recv() {
                    match command {
                        CaptureCommand::Quality {
                            fps,
                            bitrate_kbps,
                            max_width,
                            jpeg_quality,
                        } => {
                            let next = EncoderConfig {
                                fps,
                                bitrate_kbps,
                                max_width,
                                jpeg_quality,
                                codec: config.codec,
                            }
                            .sanitized();
                            let prev_fps = config.fps;
                            let prev_max_width = config.max_width;
                            let needs_source_rebuild =
                                next.fps != prev_fps || next.max_width != prev_max_width;
                            last_frame = None;
                            if needs_source_rebuild {
                                let active_display_id = source.as_ref().map(|s| s.display().id);
                                // 先释放旧采集源，避免 Windows DXGI 重复占用输出或显存句柄；
                                // 同步更新采集层的 fps 与 max_width，确保 GPU 直接按新分辨率输出 NV12，
                                // 不落入单线程 CPU scale_nv12 缩放。
                                drop(source.take());
                                match factory(CaptureOptions {
                                    display_id: active_display_id,
                                    fps: next.fps,
                                    max_width: next.max_width,
                                }) {
                                    Ok(next_source) => {
                                        source = Some(next_source);
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            error = %err,
                                            "画质切换重建采集源失败，尝试恢复原采集配置"
                                        );
                                        if let Ok(restored) = factory(CaptureOptions {
                                            display_id: active_display_id,
                                            fps: prev_fps,
                                            max_width: prev_max_width,
                                        }) {
                                            source = Some(restored);
                                        } else {
                                            exit_guard.reason =
                                                "切换画质后无法恢复采集源".into();
                                            return;
                                        }
                                    }
                                }
                            }
                            let next_encoder = select_encoder(next.clone(), &client_codecs);
                            let format = next_encoder.format();
                            let encoder_name = next_encoder.backend_name().to_string();
                            encoder = next_encoder;
                            config = next;
                            frame_budget =
                                Duration::from_micros(1_000_000 / u64::from(config.fps.max(1)));
                            max_in_flight = if format == VideoFormat::H264 {
                                H264_MAX_IN_FLIGHT
                            } else {
                                JPEG_MAX_IN_FLIGHT
                            };
                            awaiting_idr = false;
                            keyframe_request.store(true, Ordering::SeqCst);
                            let screen = screen_snapshot(&shared_screen);
                            let _ = events.send(SessionEvent::StreamStarted {
                                width: screen.width,
                                height: screen.height,
                                format,
                                encoder: encoder_name,
                            });
                        }
                        CaptureCommand::Display { display_id } => {
                            let prev_display_id = source.as_ref().map(|s| s.display().id);
                            // 先释放旧采集源，避免 Windows DXGI 重复占用输出或显存句柄导致切换失败。
                            drop(source.take());

                            let capture_opts = CaptureOptions {
                                display_id,
                                fps: config.fps,
                                max_width: config.max_width,
                            };
                            match factory(capture_opts) {
                                Ok(next_source) => {
                                    let next_display = next_source.display().clone();
                                    let next_screen = ScreenInfo {
                                        width: next_display.width,
                                        height: next_display.height,
                                        scale_factor: next_display.scale_factor.max(0.1),
                                        origin_x: next_display.x,
                                        origin_y: next_display.y,
                                    };
                                    let next_encoder =
                                        select_encoder(config.clone(), &client_codecs);
                                    let format = next_encoder.format();
                                    let encoder_name = next_encoder.backend_name().to_string();
                                    source = Some(next_source);
                                    encoder = next_encoder;
                                    max_in_flight = if format == VideoFormat::H264 {
                                        H264_MAX_IN_FLIGHT
                                    } else {
                                        JPEG_MAX_IN_FLIGHT
                                    };
                                    *shared_screen
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                        next_screen;
                                    last_frame = None;
                                    awaiting_idr = false;
                                    keyframe_request.store(true, Ordering::SeqCst);
                                    let _ = events.send(SessionEvent::StreamStarted {
                                        width: next_screen.width,
                                        height: next_screen.height,
                                        format,
                                        encoder: encoder_name,
                                    });
                                    tracing::info!(
                                        display_id = next_display.id,
                                        display_name = %next_display.name,
                                        width = next_display.width,
                                        height = next_display.height,
                                        "会话已切换采集显示器"
                                    );
                                }
                                Err(err) => {
                                    let message = format!("切换显示器失败：{err:#}");
                                    tracing::warn!(error = %err, "切换显示器失败");
                                    let _ = events.send(SessionEvent::Error { message });
                                    if let Ok(restored) = factory(CaptureOptions {
                                        display_id: prev_display_id,
                                        fps: config.fps,
                                        max_width: config.max_width,
                                    }) {
                                        source = Some(restored);
                                    } else {
                                        exit_guard.reason = "切换显示器失败且无法恢复原采集源".into();
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }

                let allow_keyframe_bypass = video_tx.capacity() > 0 && !awaiting_idr;
                if flow.wait_for_credit(
                    last_sent_seq,
                    last_sent_at,
                    max_in_flight,
                    &shutdown,
                    &keyframe_request,
                    allow_keyframe_bypass,
                    Duration::from_millis(250),
                ) && shutdown.load(Ordering::SeqCst)
                {
                    break;
                }

                // 编码前背压：为当前帧 + drain_pending 预留发送槽位；
                // 若网络发不出去导致队列全满，直接在编码前跳过，不向 H.264 编码器喂入注定会丢弃的帧。
                let min_free_slots = if encoder.format() == VideoFormat::H264 {
                    2
                } else {
                    1
                };
                if !wait_for_video_capacity(
                    &video_tx,
                    &shutdown,
                    min_free_slots,
                    PRE_ENCODE_BACKPRESSURE_WAIT,
                ) {
                    if video_tx.is_closed() || shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                }

                let iter_start = Instant::now();
                let force_keyframe = keyframe_request.swap(false, Ordering::SeqCst);

                let Some(active_source) = source.as_mut() else {
                    break;
                };
                match active_source.next_frame() {
                    Ok(frame) => {
                        // 仅当真正采到新画面（携带 CPU 像素或零拷贝 IOSurface 缓冲）时才计入采集帧率；
                        // 超时返回的 `RawFrame::unchanged` 占位帧不再虚增 `capture_fps`，防止掩盖掉帧。
                        let encoded = if !frame.unchanged && frame.has_pixels() {
                            counters.captured.fetch_add(1, Ordering::Relaxed);
                            let res = encoder.encode(&frame, force_keyframe);
                            if let Some(old) = last_frame.replace(frame) {
                                active_source.recycle_frame(old);
                            }
                            res
                        } else if force_keyframe || encoder.needs_flush() {
                            if let Some(cached) = last_frame.as_mut() {
                                cached.pts_ms = frame.pts_ms;
                                cached.unchanged = !force_keyframe;
                                encoder.encode(cached, force_keyframe)
                            } else {
                                Ok(None)
                            }
                        } else {
                            Ok(None)
                        };

                        match encoded {
                            Ok(maybe_packet) => {
                                let mut ref_lost = false;
                                if let Some(packet) = maybe_packet {
                                    ref_lost |= dispatch_encoded_frame(
                                        packet,
                                        &video_tx,
                                        &shutdown,
                                        &keyframe_request,
                                        &mut awaiting_idr,
                                        &counters,
                                        &mut last_sent_seq,
                                        &mut last_sent_at,
                                    );
                                }
                                match encoder.drain_pending() {
                                    Ok(extra) => {
                                        for packet in extra {
                                            ref_lost |= dispatch_encoded_frame(
                                                packet,
                                                &video_tx,
                                                &shutdown,
                                                &keyframe_request,
                                                &mut awaiting_idr,
                                                &counters,
                                                &mut last_sent_seq,
                                                &mut last_sent_at,
                                            );
                                        }
                                    }
                                    Err(err) => {
                                        let msg = format!("编码失败：{err:#}");
                                        exit_guard.reason = msg.clone();
                                        let _ = events.send(SessionEvent::Error { message: msg });
                                        break;
                                    }
                                }
                                if ref_lost {
                                    encoder.notify_reference_lost();
                                }
                            }
                            Err(err) => {
                                let msg = format!("编码失败：{err:#}");
                                exit_guard.reason = msg.clone();
                                let _ = events.send(SessionEvent::Error { message: msg });
                                break;
                            }
                        }
                    }
                    Err(err) => {
                        let msg = format!("采集失败：{err:#}");
                        exit_guard.reason = msg.clone();
                        let _ = events.send(SessionEvent::Error { message: msg });
                        break;
                    }
                }

                // 自控节拍的流式采集源（DXGI / ScreenCaptureKit）内部已完成节流，不再补 sleep，
                // 防止 144Hz 交替出来的 13.89ms 快帧被二次睡慢；
                // 仅对 MockFrameSource 及轮询源按目标帧间隔补齐睡眠（剩余不足 1ms 时跳过，避免 OS 调度器过睡）。
                let self_paced = source.as_ref().is_some_and(|s| s.is_self_paced());
                if !self_paced {
                    let sleep_for = frame_budget.saturating_sub(iter_start.elapsed());
                    if sleep_for > Duration::from_millis(1) {
                        std::thread::sleep(sleep_for);
                    }
                }
            }
        })
        .expect("创建采集线程失败")
}

async fn stats_loop(
    ctrl_tx: mpsc::Sender<Message>,
    counters: Arc<Counters>,
    stats: Arc<Mutex<StreamStats>>,
    events: mpsc::UnboundedSender<SessionEvent>,
    shared_screen: Arc<Mutex<ScreenInfo>>,
    shutdown: Arc<AtomicBool>,
) {
    let mut ticker = tokio::time::interval(Duration::from_millis(50));
    let mut ticks: u32 = 0;
    let mut last_stats_at = Instant::now();
    let mut last_frames = 0u64;
    let mut last_captured = 0u64;
    let mut last_bytes = 0u64;
    // 默认桌面态光标可见；仅在光标隐藏或显隐发生变化时推送，避免建连瞬间产生多余控制消息。
    let mut last_cursor_visible = true;

    loop {
        ticker.tick().await;
        if shutdown.load(Ordering::SeqCst) {
            return;
        }

        if let Some(visible) = neardesk_capture::is_system_cursor_visible() {
            if last_cursor_visible != visible {
                last_cursor_visible = visible;
                send_ctrl_msg(&ctrl_tx, &ControlMessage::CursorState { visible });
            }
        }

        // 每 500ms 汇总一次统计（而非 1 秒平均），同时附带窗口内最大帧间隔，
        // 避免 100~300ms 瞬时卡顿被长窗口平均抹平。
        let emit_stats = ticks > 0 && ticks % 10 == 0;
        ticks = ticks.wrapping_add(1);
        if !emit_stats {
            continue;
        }

        let now = Instant::now();
        let elapsed_secs = now.saturating_duration_since(last_stats_at).as_secs_f32().max(0.05);
        last_stats_at = now;

        let frames = counters.frames.load(Ordering::Relaxed);
        let captured = counters.captured.load(Ordering::Relaxed);
        let bytes = counters.bytes.load(Ordering::Relaxed);
        let dropped = counters.dropped.load(Ordering::Relaxed);
        let raw_max_gap = counters.max_frame_gap_ms.swap(0, Ordering::Relaxed);
        let delta_frames = frames.saturating_sub(last_frames);
        let delta_captured = captured.saturating_sub(last_captured);
        let delta_bytes = bytes.saturating_sub(last_bytes);
        last_frames = frames;
        last_captured = captured;
        last_bytes = bytes;

        // 仅在活跃推流窗口（500ms 内至少发出 3 帧，约 >= 6fps）报告帧间最大卡顿间隔，
        // 避免静止桌面偶发单次刷新被误报为卡顿。
        let max_frame_gap_ms = if delta_frames >= 3 { raw_max_gap } else { 0 };

        let screen = screen_snapshot(&shared_screen);
        let snapshot = StreamStats {
            fps: delta_frames as f32 / elapsed_secs,
            capture_fps: delta_captured as f32 / elapsed_secs,
            kbps: delta_bytes as f32 * 8.0 / 1000.0 / elapsed_secs,
            frames,
            dropped,
            max_frame_gap_ms,
            screen_width: screen.width,
            screen_height: screen.height,
        };

        *stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
        let _ = events.send(SessionEvent::Stats { stats: snapshot });

        let message = ControlMessage::Stats {
            fps: snapshot.fps,
            capture_fps: snapshot.capture_fps,
            kbps: snapshot.kbps,
            frames: snapshot.frames,
            dropped: snapshot.dropped,
            max_frame_gap_ms: snapshot.max_frame_gap_ms,
        };
        if let Ok(json) = serde_json::to_string(&message) {
            if ctrl_tx.send(Message::Text(json.into())).await.is_err() {
                return;
            }
        }
    }
}

fn host_name() -> String {
    std::env::var("NEARDESK_HOST_NAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "NearDesk Host".to_string())
}

/// 把本机信息填进 [`PeerInfo`]，供发现应答使用。
pub fn advertise(info: &mut PeerInfo, port: u16, screen: Option<ScreenInfo>, token_required: bool) {
    info.control_port = port;
    info.screen = screen;
    info.serving = true;
    info.requires_token = token_required;
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use std::sync::Arc;

    fn mock_opts() -> SessionOptions {
        let factory: SourceFactory = Arc::new(|_| {
            Ok(Box::new(neardesk_capture::MockFrameSource::new(64, 48)) as Box<dyn FrameSource>)
        });
        SessionOptions {
            port: 0,
            source_factory: factory,
            allow_input: false,
            enable_audio: false,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn start_then_stop_releases_task() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let server = HostServer::start(mock_opts(), tx).await.unwrap();
        server.stop();
        server.join().await;
    }

    struct FastSelfPacedSource {
        info: neardesk_capture::DisplayInfo,
        delivered: Arc<AtomicU32>,
        limit: u32,
        shutdown: Arc<AtomicBool>,
    }

    impl FrameSource for FastSelfPacedSource {
        fn display(&self) -> &neardesk_capture::DisplayInfo {
            &self.info
        }

        fn is_self_paced(&self) -> bool {
            true
        }

        fn next_frame(&mut self) -> Result<RawFrame> {
            let n = self.delivered.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= self.limit {
                self.shutdown.store(true, Ordering::SeqCst);
            }
            Ok(RawFrame::unchanged(
                self.info.width,
                self.info.height,
                u64::from(n),
            ))
        }
    }

    #[test]
    fn spawn_capture_does_not_sleep_for_self_paced_source() {
        let delivered = Arc::new(AtomicU32::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let source = Box::new(FastSelfPacedSource {
            info: neardesk_capture::DisplayInfo {
                id: 1,
                name: "SelfPaced".into(),
                x: 0,
                y: 0,
                width: 64,
                height: 48,
                scale_factor: 1.0,
                is_primary: true,
            },
            delivered: delivered.clone(),
            limit: 6,
            shutdown: shutdown.clone(),
        });
        let encoder = select_encoder(
            EncoderConfig {
                fps: 10,
                codec: neardesk_codec::VideoCodecPreference::Jpeg,
                ..Default::default()
            },
            &[VideoFormat::Jpeg],
        );
        let (video_tx, _video_rx) = mpsc::channel(8);
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let (done_tx, _done_rx) = oneshot::channel();

        let counters = Arc::new(Counters::default());
        let start = Instant::now();
        // fps = 10 对应单帧 100ms；若错误补睡，6 帧会耗时 ~500ms+
        let handle = spawn_capture(
            source,
            encoder,
            EncoderConfig {
                fps: 10,
                codec: neardesk_codec::VideoCodecPreference::Jpeg,
                ..Default::default()
            },
            Arc::new(|_| {
                Ok(Box::new(neardesk_capture::MockFrameSource::new(64, 48))
                    as Box<dyn FrameSource>)
            }),
            vec![VideoFormat::Jpeg],
            Arc::new(Mutex::new(ScreenInfo {
                width: 64,
                height: 48,
                scale_factor: 1.0,
                origin_x: 0,
                origin_y: 0,
            })),
            video_tx,
            shutdown,
            Arc::new(AtomicBool::new(false)),
            counters.clone(),
            Arc::new(FlowControl::new()),
            events_tx,
            done_tx,
            mpsc::channel(1).1,
        );
        handle.join().unwrap();

        assert_eq!(delivered.load(Ordering::SeqCst), 6);
        assert_eq!(
            counters.captured.load(Ordering::Relaxed),
            0,
            "静止超时占位帧不应计入真实采集帧计数"
        );
        assert!(
            start.elapsed() < Duration::from_millis(150),
            "自控节拍采集源不应触发 spawn_capture 二次补睡，实际耗时 {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn h264_channel_capacity_strictly_exceeds_flow_control_window() {
        assert!(
            H264_VIDEO_CHANNEL_CAP >= (H264_MAX_IN_FLIGHT as usize) + 4,
            "H.264 视频通道容量 ({H264_VIDEO_CHANNEL_CAP}) 必须严格大于 FlowControl 窗口 ({H264_MAX_IN_FLIGHT}) 并留足 drain_pending 余量"
        );
    }

    #[test]
    fn dispatch_h264_discards_broken_p_frames_until_next_idr() {
        let (video_tx, mut video_rx) = mpsc::channel(2);
        let shutdown = AtomicBool::new(false);
        let keyframe_request = AtomicBool::new(false);
        let counters = Counters::default();
        let mut last_sent_seq = 0u32;
        let mut last_sent_at = Instant::now();
        let mut awaiting_idr = true;

        let make_pkt = |keyframe: bool, seq: u32| EncodedFrame {
            format: VideoFormat::H264,
            keyframe,
            width: 320,
            height: 240,
            pts_ms: u64::from(seq) * 16,
            sequence: seq,
            data: vec![0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }, 0x88],
        };

        // 处于 awaiting_idr 时，断链后的 P 帧必须被门控丢弃、不得送入通道也不推进序号。
        let ref_lost = dispatch_encoded_frame(
            make_pkt(false, 1),
            &video_tx,
            &shutdown,
            &keyframe_request,
            &mut awaiting_idr,
            &counters,
            &mut last_sent_seq,
            &mut last_sent_at,
        );
        assert!(!ref_lost);
        assert!(awaiting_idr);
        assert_eq!(last_sent_seq, 0);
        assert_eq!(counters.dropped.load(Ordering::Relaxed), 1);
        assert!(video_rx.try_recv().is_err());

        // 收到新 IDR 后立即解除门控并正常发出。
        let ref_lost = dispatch_encoded_frame(
            make_pkt(true, 2),
            &video_tx,
            &shutdown,
            &keyframe_request,
            &mut awaiting_idr,
            &counters,
            &mut last_sent_seq,
            &mut last_sent_at,
        );
        assert!(!ref_lost);
        assert!(!awaiting_idr);
        assert_eq!(last_sent_seq, 1);
        assert!(video_rx.try_recv().is_ok());

        // 恢复后后续 P 帧正常发出。
        let ref_lost = dispatch_encoded_frame(
            make_pkt(false, 3),
            &video_tx,
            &shutdown,
            &keyframe_request,
            &mut awaiting_idr,
            &counters,
            &mut last_sent_seq,
            &mut last_sent_at,
        );
        assert!(!ref_lost);
        assert_eq!(last_sent_seq, 2);
        assert!(video_rx.try_recv().is_ok());
    }

    #[test]
    fn wait_for_video_capacity_respects_full_channel_without_blocking_on_shutdown() {
        let (video_tx, _video_rx) = mpsc::channel(1);
        let shutdown = AtomicBool::new(false);
        assert!(wait_for_video_capacity(
            &video_tx,
            &shutdown,
            1,
            Duration::from_millis(10)
        ));
        video_tx.try_send(Message::Binary(vec![1].into())).unwrap();
        assert!(!wait_for_video_capacity(
            &video_tx,
            &shutdown,
            1,
            Duration::from_millis(10)
        ));
    }

    #[tokio::test]
    async fn set_receive_dir_hot_updates_running_server() {
        let mut opts = SessionOptions::default();
        opts.port = 0;
        let initial = std::env::temp_dir().join("neardesk_recv_initial");
        let updated = std::env::temp_dir().join("neardesk_recv_updated");
        opts.receive_dir = initial.clone();

        let (tx, _rx) = mpsc::unbounded_channel();
        let server = HostServer::start(opts, tx).await.unwrap();
        assert_eq!(
            *server.receive_dir.read().unwrap(),
            initial
        );

        server.set_receive_dir(updated.clone());
        assert_eq!(
            *server.receive_dir.read().unwrap(),
            updated
        );
        assert!(!server.is_stopped());

        server.stop();
        server.join().await;
    }
}
