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
//! 同一时刻只服务一个主控端：被占用时后来的连接会收到 `Reject{Busy}`。
//! 采集与编码跑在独立的阻塞线程上，避免拖慢 tokio 运行时。

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use neardesk_capture::{FrameSource, XcapSource};
use neardesk_codec::{select_encoder, EncoderConfig, VideoEncoder};
use neardesk_input::InputPump;
use neardesk_protocol::{
    check_frame_size, ControlMessage, FrameHeader, InputEvent, PeerInfo, RejectReason, ScreenInfo,
    VideoFormat, CONTROL_PORT, FRAME_HEADER_LEN, PROTOCOL_VERSION,
};
use serde::Serialize;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

/// 采集源工厂。默认用真实屏幕，测试可替换成 [`neardesk_capture::MockFrameSource`]。
pub type SourceFactory = Arc<dyn Fn(Option<u32>) -> Result<Box<dyn FrameSource>> + Send + Sync>;

/// 默认采集源：真实显示器。
pub fn default_source_factory() -> SourceFactory {
    Arc::new(|display_id| Ok(Box::new(XcapSource::new(display_id)?) as Box<dyn FrameSource>))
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
    pub source_factory: SourceFactory,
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
            source_factory: default_source_factory(),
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
            .finish()
    }
}

/// 推流统计快照。
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct StreamStats {
    pub fps: f32,
    pub kbps: f32,
    pub frames: u64,
    pub dropped: u64,
    pub screen_width: u32,
    pub screen_height: u32,
}

/// 会话生命周期事件，交给上层（Tauri）转成前端事件。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    ClientConnected { peer: String, client: String },
    ClientDisconnected { reason: String },
    StreamStarted {
        width: u32,
        height: u32,
        format: VideoFormat,
        encoder: String,
    },
    Stats { stats: StreamStats },
    Clipboard { text: String },
    Error { message: String },
}

/// 运行中的被控端服务。
pub struct HostServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    stats: Arc<Mutex<StreamStats>>,
    task: Option<JoinHandle<()>>,
}

impl HostServer {
    /// 绑定端口并开始接受连接；立即返回，不阻塞调用方。
    pub async fn start(opts: SessionOptions, events: mpsc::UnboundedSender<SessionEvent>) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", opts.port))
            .await
            .with_context(|| format!("控制端口 TCP {} 无法监听，可能已被占用", opts.port))?;
        let addr = listener.local_addr()?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(StreamStats::default()));
        let busy = Arc::new(AtomicBool::new(false));

        let task = tokio::spawn(accept_loop(
            listener,
            opts,
            events,
            shutdown.clone(),
            stats.clone(),
            busy,
        ));

        Ok(Self {
            addr,
            shutdown,
            stats,
            task: Some(task),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn snapshot(&self) -> StreamStats {
        *self.stats.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 通知服务退出；已建立的会话会随连接关闭而结束。
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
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

async fn accept_loop(
    listener: TcpListener,
    opts: SessionOptions,
    events: mpsc::UnboundedSender<SessionEvent>,
    shutdown: Arc<AtomicBool>,
    stats: Arc<Mutex<StreamStats>>,
    busy: Arc<AtomicBool>,
) {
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

        // 禁用 Nagle 算法，消除高频鼠标指令与心跳包的 40~200ms 延迟抖动。
        let _ = stream.set_nodelay(true);

        if busy.swap(true, Ordering::SeqCst) {
            tokio::spawn(reject_connection(stream, RejectReason::Busy));
            continue;
        }

        let opts = opts.clone();
        let events = events.clone();
        let stats = stats.clone();
        let busy = busy.clone();
        let server_shutdown = shutdown.clone();
        tokio::spawn(async move {
            handle_client(stream, peer, opts, events, stats, server_shutdown).await;
            busy.store(false, Ordering::SeqCst);
        });
    }
}

async fn reject_connection(stream: TcpStream, reason: RejectReason) {
    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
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
    frames: AtomicU64,
    bytes: AtomicU64,
    dropped: AtomicU64,
}

async fn handle_client(
    stream: TcpStream,
    peer: SocketAddr,
    opts: SessionOptions,
    events: mpsc::UnboundedSender<SessionEvent>,
    stats: Arc<Mutex<StreamStats>>,
    server_shutdown: Arc<AtomicBool>,
) {
    match run_session(stream, peer, opts, events.clone(), stats, server_shutdown).await {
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

async fn run_session(
    stream: TcpStream,
    peer: SocketAddr,
    opts: SessionOptions,
    events: mpsc::UnboundedSender<SessionEvent>,
    stats: Arc<Mutex<StreamStats>>,
    server_shutdown: Arc<AtomicBool>,
) -> Result<String> {
    let ws = tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::accept_async(stream))
        .await
        .context("WebSocket 握手超时")?
        .context("WebSocket 握手失败")?;
    let (mut sink, mut incoming) = ws.split();

    // ---- 握手 ----
    let hello = match read_hello(&mut incoming).await? {
        Some(hello) => hello,
        None => return Ok("对端在握手阶段断开".to_string()),
    };

    let (version, client, token, client_codecs) = match hello {
        ControlMessage::Hello {
            version,
            client,
            token,
            codecs,
        } => (version, client, token, codecs),
        other => {
            send_reject(&mut sink, RejectReason::VersionMismatch).await;
            return Err(anyhow::anyhow!("握手消息非法：{other:?}"));
        }
    };

    if version != PROTOCOL_VERSION {
        send_reject(&mut sink, RejectReason::VersionMismatch).await;
        return Ok(format!("协议版本不一致（对端 v{version}，本机 v{PROTOCOL_VERSION}）"));
    }

    if !opts.token.is_empty() && token != opts.token {
        send_reject(&mut sink, RejectReason::BadToken).await;
        return Ok("连接密码错误".to_string());
    }

    // ---- 准备采集源（可能触发 macOS 录屏权限提示） ----
    let factory = opts.source_factory.clone();
    let display_id = opts.display_id;
    let source = match tokio::task::spawn_blocking(move || factory(display_id)).await {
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

    // 在阻塞线程中完成硬件编码器选择/首次探测，避免阻塞 tokio 运行时。
    let config = opts.encoder.clone().sanitized();
    let config_for_encoder = config.clone();
    let encoder = tokio::task::spawn_blocking(move || {
        select_encoder(config_for_encoder, &client_codecs)
    })
    .await
    .context("初始化视频编码器任务失败")?;

    let video_format = encoder.format();
    let encoder_name = encoder.backend_name().to_string();

    let welcome = ControlMessage::Welcome {
        version: PROTOCOL_VERSION,
        host: host_name(),
        os: std::env::consts::OS.to_string(),
        screen,
        fps: config.fps,
        format: video_format,
        encoder: encoder_name.clone(),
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

    // ---- 双通道分离：高优先级控制信令 + 浅缓冲视频流（防止缓冲膨胀） ----
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<Message>(32);
    let (video_tx, video_rx) = mpsc::channel::<Message>(4);
    let (capture_done_tx, mut capture_done_rx) = oneshot::channel::<String>();

    let input = InputPump::spawn(screen, opts.swap_cmd_ctrl, opts.allow_input);
    let input_tx = input.tx.clone();
    let shutdown = Arc::new(AtomicBool::new(false));
    let keyframe_request = Arc::new(AtomicBool::new(true));
    let counters = Arc::new(Counters::default());

    let mut writer = tokio::spawn(writer_loop(ctrl_rx, video_rx, sink));
    let mut reader = tokio::spawn(reader_loop(
        incoming,
        input_tx,
        ctrl_tx.clone(),
        keyframe_request.clone(),
        events.clone(),
    ));

    let capture = spawn_capture(
        source,
        encoder,
        config.fps,
        video_tx,
        shutdown.clone(),
        keyframe_request.clone(),
        counters.clone(),
        events.clone(),
        capture_done_tx,
    );

    let stats_task = tokio::spawn(stats_loop(
        ctrl_tx.clone(),
        counters.clone(),
        stats.clone(),
        events.clone(),
        screen,
        shutdown.clone(),
    ));

    // 任一方向结束、采集线程异常退出、或者被控端停止服务，会话即结束。
    let mut stop_poll = tokio::time::interval(Duration::from_millis(300));
    stop_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let reason = tokio::select! {
        result = &mut reader => result.unwrap_or_else(|err| format!("读取任务失败：{err}")),
        result = &mut writer => result.unwrap_or_else(|err| format!("发送任务失败：{err}")),
        capture_reason = &mut capture_done_rx => {
            capture_reason.unwrap_or_else(|_| "画面采集线程已停止".to_string())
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

    shutdown.store(true, Ordering::SeqCst);
    stats_task.abort();
    reader.abort();
    writer.abort();
    drop(capture);
    drop(input);
    *stats.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = StreamStats {
        screen_width: screen.width,
        screen_height: screen.height,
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
    mut video_rx: mpsc::Receiver<Message>,
    mut sink: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<TcpStream>,
        Message,
    >,
) -> String {
    loop {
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
        };
        if sink.send(message).await.is_err() {
            return "网络发送失败".to_string();
        }
    }
    let _ = sink.close().await;
    "会话已关闭".to_string()
}

async fn reader_loop(
    mut incoming: futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<TcpStream>>,
    input_tx: mpsc::Sender<InputEvent>,
    ctrl_tx: mpsc::Sender<Message>,
    keyframe_request: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<SessionEvent>,
) -> String {
    // 主控端每 3 秒发一次 Ping；45 秒收不到任何消息就认为对方已经掉线。
    let idle_timeout = Duration::from_secs(45);
    loop {
        let next = tokio::time::timeout(idle_timeout, incoming.next()).await;
        let message = match next {
            Err(_) => return "心跳超时，主控端可能已离线".to_string(),
            Ok(None) => return "主控端已断开".to_string(),
            Ok(Some(Err(err))) => return format!("连接异常：{err}"),
            Ok(Some(Ok(message))) => message,
        };

        match message {
            Message::Text(text) => {
                let Ok(command) = serde_json::from_str::<ControlMessage>(text.as_str()) else {
                    tracing::debug!("忽略无法解析的控制消息");
                    continue;
                };
                match command {
                    ControlMessage::Input { event } => {
                        // 输入队列满了就丢弃这一条，宁可丢事件也不阻塞画面。
                        let _ = input_tx.try_send(event);
                    }
                    ControlMessage::RequestKeyframe => {
                        keyframe_request.store(true, Ordering::SeqCst);
                    }
                    ControlMessage::Ping { ts_ms } => {
                        let pong = ControlMessage::Pong { ts_ms };
                        if let Ok(json) = serde_json::to_string(&pong) {
                            let _ = ctrl_tx.try_send(Message::Text(json.into()));
                        }
                    }
                    ControlMessage::Clipboard { text } => {
                        let _ = events.send(SessionEvent::Clipboard { text });
                    }
                    ControlMessage::Bye { reason } => {
                        return format!("主控端主动断开：{reason}");
                    }
                    ControlMessage::Pong { .. } => {}
                    other => tracing::debug!(?other, "忽略未处理的控制消息"),
                }
            }
            Message::Binary(_) => {
                // 视频是单向的，忽略主控端发来的二进制帧。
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

#[allow(clippy::too_many_arguments)]
fn spawn_capture(
    mut source: Box<dyn FrameSource>,
    mut encoder: Box<dyn VideoEncoder>,
    fps: u32,
    video_tx: mpsc::Sender<Message>,
    shutdown: Arc<AtomicBool>,
    keyframe_request: Arc<AtomicBool>,
    counters: Arc<Counters>,
    events: mpsc::UnboundedSender<SessionEvent>,
    capture_done_tx: oneshot::Sender<String>,
) -> std::thread::JoinHandle<()> {
    let frame_budget = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));

    std::thread::Builder::new()
        .name("neardesk-capture".into())
        .spawn(move || {
            let mut exit_guard = CaptureExitGuard {
                tx: Some(capture_done_tx),
                reason: "画面采集已停止".to_string(),
            };
            let mut next_tick = Instant::now();
            while !shutdown.load(Ordering::SeqCst) {
                let force_keyframe = keyframe_request.swap(false, Ordering::SeqCst);

                match source.next_frame() {
                    Ok(frame) => match encoder.encode(&frame, force_keyframe) {
                        Ok(Some(packet)) => {
                            let header = FrameHeader::new(
                                packet.format,
                                packet.keyframe,
                                packet.width,
                                packet.height,
                                packet.sequence,
                                packet.pts_ms,
                            );
                            let payload_len = packet.data.len();
                            if check_frame_size(payload_len).is_err() {
                                counters.dropped.fetch_add(1, Ordering::Relaxed);
                            } else {
                                let mut buffer = Vec::with_capacity(FRAME_HEADER_LEN + payload_len);
                                buffer.extend_from_slice(&header.to_bytes());
                                buffer.extend_from_slice(&packet.data);
                                let len = buffer.len();
                                match video_tx.try_send(Message::Binary(buffer)) {
                                    Ok(()) => {
                                        counters.frames.fetch_add(1, Ordering::Relaxed);
                                        counters.bytes.fetch_add(len as u64, Ordering::Relaxed);
                                    }
                                    Err(_) => {
                                        // 通道满时丢帧保低延迟；H.264 丢帧会破坏参考链，触发关键帧自愈。
                                        counters.dropped.fetch_add(1, Ordering::Relaxed);
                                        if packet.format == VideoFormat::H264 {
                                            keyframe_request.store(true, Ordering::SeqCst);
                                        }
                                    }
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let msg = format!("编码失败：{err:#}");
                            exit_guard.reason = msg.clone();
                            let _ = events.send(SessionEvent::Error { message: msg });
                            break;
                        }
                    },
                    Err(err) => {
                        let msg = format!("采集失败：{err:#}");
                        exit_guard.reason = msg.clone();
                        let _ = events.send(SessionEvent::Error { message: msg });
                        break;
                    }
                }

                next_tick += frame_budget;
                let now = Instant::now();
                if next_tick > now {
                    std::thread::sleep(next_tick - now);
                } else {
                    // 采集慢于目标帧率时不要追帧，否则会让画面呈现不规律的抖动。
                    next_tick = now;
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
    screen: ScreenInfo,
    shutdown: Arc<AtomicBool>,
) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    let mut last_frames = 0u64;
    let mut last_bytes = 0u64;

    loop {
        ticker.tick().await;
        if shutdown.load(Ordering::SeqCst) {
            return;
        }

        let frames = counters.frames.load(Ordering::Relaxed);
        let bytes = counters.bytes.load(Ordering::Relaxed);
        let dropped = counters.dropped.load(Ordering::Relaxed);
        let delta_frames = frames.saturating_sub(last_frames);
        let delta_bytes = bytes.saturating_sub(last_bytes);
        last_frames = frames;
        last_bytes = bytes;

        let snapshot = StreamStats {
            fps: delta_frames as f32,
            kbps: delta_bytes as f32 * 8.0 / 1000.0,
            frames,
            dropped,
            screen_width: screen.width,
            screen_height: screen.height,
        };

        *stats.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
        let _ = events.send(SessionEvent::Stats { stats: snapshot });

        let message = ControlMessage::Stats {
            fps: snapshot.fps,
            kbps: snapshot.kbps,
            frames: snapshot.frames,
            dropped: snapshot.dropped,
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
}
