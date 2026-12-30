//! NearDesk 会话编排核心。
//!
//! 把协议、采集、编码、输入、网络五个 crate 组装成可直接被宿主（Tauri）调用的能力：
//!
//! * [`Engine::start_host`] / [`Engine::stop_host`]：把本机变成被控端（仅桌面端 `host` 特性启用）。
//! * [`Engine::scan_peers`]：发现局域网内其它被控端（桌面端与 Android 控制端共用）。
//!
//! 主控端本身不需要在 Rust 侧建连：画面与输入都跑在 WebView 里，
//! 前端直接用 `WebSocket` 连被控端的 9527 端口，避免多一次内存拷贝。

use anyhow::Result;
use neardesk_net::scan_peers_excluding;
#[cfg(feature = "host")]
use neardesk_net::{
    advertise, spawn_responder, DiscoveryResponder, HostServer, SessionEvent, SessionOptions,
};
#[cfg(feature = "host")]
pub use neardesk_net::StreamStats;
#[cfg(feature = "host")]
use neardesk_protocol::{ControlMessage, DisplayOption, PeerInfo};
use neardesk_protocol::{ScreenInfo, VideoCodecPreference, CONTROL_PORT, PROTOCOL_VERSION};
#[cfg(feature = "host")]
use neardesk_protocol::DISCOVERY_PORT;
use serde::{Deserialize, Serialize};
#[cfg(feature = "host")]
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(feature = "host")]
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(feature = "host")]
use tokio::sync::mpsc;
#[cfg(feature = "host")]
use tokio::sync::Mutex as AsyncMutex;

pub mod autostart;

#[cfg(feature = "host")]
pub use neardesk_capture as capture;
#[cfg(feature = "host")]
pub use neardesk_codec as codec;
#[cfg(feature = "host")]
pub use neardesk_input as input;
pub use neardesk_net as net;
pub use neardesk_net::{default_download_dir, ChunkOutcome, FileReceiver, OfferOutcome};
pub use neardesk_protocol as protocol;

/// 当前编译目标是否支持作为被控端（Host）运行。
pub const fn host_supported() -> bool {
    cfg!(feature = "host")
}

/// 纯控制端构建下的推流统计占位结构，与桌面端字段保持一致以便前端复用。
#[cfg(not(feature = "host"))]
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct StreamStats {
    pub fps: f32,
    pub capture_fps: f32,
    pub kbps: f32,
    pub frames: u64,
    pub dropped: u64,
    pub max_frame_gap_ms: u32,
    pub screen_width: u32,
    pub screen_height: u32,
}

fn default_bitrate_kbps() -> u32 {
    20_000
}

fn default_enable_audio() -> bool {
    true
}

/// 被控端启动参数（对应前端「本机被控」面板）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostConfig {
    /// 控制端口，默认 9527。
    pub port: u16,
    /// 要共享的显示器 id，`None` 表示主屏。
    pub display_id: Option<u32>,
    pub fps: u32,
    /// 输出画面宽度上限。
    pub max_width: u32,
    pub jpeg_quality: u8,
    /// H.264 目标码率（kbps）。
    #[serde(default = "default_bitrate_kbps")]
    pub bitrate_kbps: u32,
    /// 视频编码策略（auto / h264 / jpeg）。
    #[serde(default)]
    pub codec: VideoCodecPreference,
    /// 连接密码，空字符串表示免密码。
    pub token: String,
    /// Cmd / Ctrl 互换。
    pub swap_cmd_ctrl: bool,
    /// 是否允许主控端操作本机。
    pub allow_input: bool,
    /// 是否向主控端共享系统声音。
    #[serde(default = "default_enable_audio")]
    pub enable_audio: bool,
    /// 被控连接期间是否静音本机扬声器。
    #[serde(default)]
    pub mute_host_audio: bool,
    /// 文件接收目录；为空或 None 时使用系统「下载/NearDesk」。
    #[serde(default)]
    pub receive_dir: Option<String>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            port: CONTROL_PORT,
            display_id: None,
            fps: 60,
            max_width: 2560,
            jpeg_quality: 78,
            bitrate_kbps: default_bitrate_kbps(),
            codec: VideoCodecPreference::Auto,
            token: String::new(),
            swap_cmd_ctrl: true,
            allow_input: true,
            enable_audio: default_enable_audio(),
            mute_host_audio: false,
            receive_dir: None,
        }
    }
}

/// 本机被控端状态快照。
#[derive(Debug, Clone, Default, Serialize)]
pub struct HostSnapshot {
    pub running: bool,
    pub port: u16,
    /// 可供主控端填写的地址，如 `192.168.1.20`。
    pub address: Option<String>,
    pub connected: bool,
    pub client: Option<String>,
    pub stats: StreamStats,
    pub last_error: Option<String>,
    pub name: String,
    pub os: String,
    pub version: String,
    pub requires_token: bool,
}

/// 发现的设备（前端列表用）。
#[derive(Debug, Clone, Serialize)]
pub struct PeerView {
    pub name: String,
    pub os: String,
    pub version: String,
    /// 优选局域网 IP，前端拼 `ws://{address}:{port}`。
    pub address: String,
    /// 同一台设备在其它网卡上的备用 IP。
    pub alt_addresses: Vec<String>,
    pub port: u16,
    pub serving: bool,
    pub requires_token: bool,
    pub screen: Option<ScreenInfo>,
}

fn generate_instance_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, seq)
}

/// 会话编排器。整个应用只创建一个，作为 Tauri 托管的全局状态。
pub struct Engine {
    #[cfg(feature = "host")]
    host: AsyncMutex<Option<HostServer>>,
    /// 只用于保活：Drop 时自动关闭 UDP 发现应答器。
    #[cfg(feature = "host")]
    #[allow(dead_code)]
    responder: Mutex<Option<DiscoveryResponder>>,
    snapshot: Arc<Mutex<HostSnapshot>>,
    #[cfg(feature = "host")]
    peer: Arc<RwLock<PeerInfo>>,
    #[cfg(feature = "host")]
    events_tx: mpsc::UnboundedSender<SessionEvent>,
    #[cfg(feature = "host")]
    events_rx: AsyncMutex<Option<mpsc::UnboundedReceiver<SessionEvent>>>,
    name: String,
    instance_id: String,
}

impl Engine {
    /// 创建编排器；桌面端同时启动 UDP 发现应答器，纯控制端（如 Android）不对外广播被控。
    pub async fn new(name: String) -> Self {
        let instance_id = generate_instance_id();
        let os = std::env::consts::OS.to_string();
        let version = env!("CARGO_PKG_VERSION").to_string();

        let snapshot = HostSnapshot {
            name: name.clone(),
            os: os.clone(),
            version: version.clone(),
            port: CONTROL_PORT,
            ..Default::default()
        };

        #[cfg(feature = "host")]
        {
            let (events_tx, events_rx) = mpsc::unbounded_channel();
            let peer = PeerInfo {
                name: name.clone(),
                os,
                version,
                control_port: CONTROL_PORT,
                screen: None,
                serving: false,
                requires_token: false,
                instance_id: instance_id.clone(),
            };
            let peer = Arc::new(RwLock::new(peer));
            let responder = match spawn_responder(peer.clone(), DISCOVERY_PORT).await {
                Ok(responder) => Some(responder),
                Err(err) => {
                    tracing::warn!(error = %err, "局域网发现应答器启动失败，仍可通过 IP 直连");
                    None
                }
            };

            Self {
                host: AsyncMutex::new(None),
                responder: Mutex::new(responder),
                snapshot: Arc::new(Mutex::new(snapshot)),
                peer,
                events_tx,
                events_rx: AsyncMutex::new(Some(events_rx)),
                name,
                instance_id,
            }
        }

        #[cfg(not(feature = "host"))]
        {
            Self {
                snapshot: Arc::new(Mutex::new(snapshot)),
                name,
                instance_id,
            }
        }
    }

    /// 启动被控服务。已经在运行则直接返回当前快照。
    #[cfg(feature = "host")]
    pub async fn start_host(&self, config: HostConfig) -> Result<HostSnapshot> {
        use anyhow::anyhow;

        let mut slot = self.host.lock().await;
        if let Some(server) = slot.as_ref() {
            if !server.is_stopped() {
                return Ok(self.snapshot());
            }
        }
        if let Some(old) = slot.take() {
            old.stop();
            old.join().await;
        }

        let receive_dir = config
            .receive_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_download_dir);

        let token = config.token.trim().to_string();
        let token_required = !token.is_empty();
        let displays = tokio::task::spawn_blocking(capture::list_displays)
            .await
            .ok()
            .and_then(|result| result.ok())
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
            .unwrap_or_default();
        let options = SessionOptions {
            port: config.port,
            display_id: config.display_id,
            encoder: codec::EncoderConfig {
                fps: config.fps,
                max_width: config.max_width,
                jpeg_quality: config.jpeg_quality,
                bitrate_kbps: config.bitrate_kbps,
                codec: config.codec,
            }
            .sanitized(),
            token,
            swap_cmd_ctrl: config.swap_cmd_ctrl,
            allow_input: config.allow_input,
            enable_audio: config.enable_audio,
            mute_host_audio: config.mute_host_audio,
            receive_dir,
            displays,
            source_factory: neardesk_net::default_source_factory(),
            audio_source_factory: neardesk_net::default_audio_source_factory(),
        };

        let server = HostServer::start(options, self.events_tx.clone())
            .await
            .map_err(|err| anyhow!("无法启动被控服务：{err:#}"))?;
        let port = server.addr().port();
        let address = neardesk_net::local_ipv4_addresses().into_iter().next();

        {
            let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
            guard.running = true;
            guard.port = port;
            guard.address = address;
            guard.connected = false;
            guard.client = None;
            guard.stats = StreamStats::default();
            guard.last_error = None;
            guard.requires_token = token_required;
        }

        if let Ok(mut peer) = self.peer.write() {
            advertise(&mut peer, port, None, token_required);
        }

        *slot = Some(server);
        Ok(self.snapshot())
    }

    /// 主动断开当前已连接的主控端会话，同时保持被控服务继续监听。
    #[cfg(feature = "host")]
    pub async fn disconnect_client(&self) -> Result<HostSnapshot> {
        let slot = self.host.lock().await;
        let server = slot
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("被控端服务未开启"))?;
        server.disconnect_client();
        Ok(self.snapshot())
    }

    /// 停止被控服务，并等待监听端口完全释放。
    #[cfg(feature = "host")]
    pub async fn stop_host(&self) -> HostSnapshot {
        let mut slot = self.host.lock().await;
        if let Some(server) = slot.take() {
            server.stop();
            server.join().await;
        }
        {
            let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
            guard.running = false;
            guard.connected = false;
            guard.client = None;
            guard.stats = StreamStats::default();
        }
        if let Ok(mut peer) = self.peer.write() {
            peer.serving = false;
        }
        self.snapshot()
    }

    pub fn snapshot(&self) -> HostSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 等一条会话事件，同时把事件里的统计写回快照。
    #[cfg(feature = "host")]
    pub async fn next_event(&self) -> Option<SessionEvent> {
        let mut guard = self.events_rx.lock().await;
        let receiver = guard.as_mut()?;
        let event = receiver.recv().await?;
        drop(guard);
        self.apply_event(&event);
        Some(event)
    }

    #[cfg(feature = "host")]
    fn apply_event(&self, event: &SessionEvent) {
        let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
        match event {
            SessionEvent::ClientConnected { peer, .. } => {
                guard.connected = true;
                guard.client = Some(peer.clone());
            }
            SessionEvent::ClientDisconnected { .. } => {
                guard.connected = false;
                guard.client = None;
                guard.stats = StreamStats::default();
            }
            SessionEvent::StreamStarted { width, height, .. } => {
                guard.stats.screen_width = *width;
                guard.stats.screen_height = *height;
            }
            SessionEvent::Stats { stats } => guard.stats = *stats,
            SessionEvent::Clipboard { .. }
            | SessionEvent::TextReceived { .. }
            | SessionEvent::FileIncoming { .. }
            | SessionEvent::FileProgress { .. }
            | SessionEvent::FileReceived { .. }
            | SessionEvent::FileFailed { .. }
            | SessionEvent::FileSignal { .. } => {}
            SessionEvent::Error { message } => guard.last_error = Some(message.clone()),
        }
    }

    /// 热更新运行中被控端的文件接收目录，无需重启监听服务或中断当前会话。
    #[cfg(feature = "host")]
    pub async fn set_receive_dir(&self, dir: PathBuf) {
        let slot = self.host.lock().await;
        if let Some(server) = slot.as_ref() {
            server.set_receive_dir(dir);
        }
    }

    /// 通过当前运行中的被控端向主控端发送一条控制消息（例如文件传输信令）。
    #[cfg(feature = "host")]
    pub async fn send_control(&self, msg: ControlMessage) -> Result<()> {
        let slot = self.host.lock().await;
        let server = slot
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("被控端服务未开启"))?;
        server.send_control(msg).await
    }

    /// 通过当前运行中的被控端向主控端发送一个文件分片。
    #[cfg(feature = "host")]
    pub async fn send_file_chunk(
        &self,
        transfer_id: u32,
        offset: u64,
        eof: bool,
        data: Vec<u8>,
    ) -> Result<()> {
        let slot = self.host.lock().await;
        let server = slot
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("被控端服务未开启"))?;
        server.send_file_chunk(transfer_id, offset, eof, data).await
    }

    /// 局域网扫描（自动过滤本机实例与本机网卡 IP，按设备 ID 去重并优选主地址）。
    pub async fn scan_peers(&self, timeout: Duration) -> Result<Vec<PeerView>> {
        let peers = scan_peers_excluding(timeout, Some(&self.instance_id)).await?;
        let local_ips = neardesk_net::local_ipv4_addresses();
        let mut views: Vec<PeerView> = peers
            .into_iter()
            .filter(|peer| {
                let ip = peer.addr.ip();
                !ip.is_loopback() && !local_ips.contains(&ip.to_string())
            })
            .map(|peer| PeerView {
                name: peer.info.name,
                os: peer.info.os,
                version: peer.info.version,
                address: peer.addr.ip().to_string(),
                alt_addresses: peer
                    .alt_addrs
                    .into_iter()
                    .map(|addr| addr.ip().to_string())
                    .collect(),
                port: peer.info.control_port,
                serving: peer.info.serving,
                requires_token: peer.info.requires_token,
                screen: peer.info.screen,
            })
            .collect();
        views.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(views)
    }

    /// 本机信息，用于界面上展示地址提示与默认主控端名称。
    pub fn local_info(&self) -> PeerView {
        let snapshot = self.snapshot();
        PeerView {
            name: self.name.clone(),
            os: snapshot.os,
            version: snapshot.version,
            address: snapshot
                .address
                .clone()
                .or_else(|| neardesk_net::local_ipv4_addresses().into_iter().next())
                .unwrap_or_else(|| "127.0.0.1".to_string()),
            alt_addresses: Vec::new(),
            port: snapshot.port,
            serving: snapshot.running,
            requires_token: snapshot.requires_token,
            screen: if snapshot.stats.screen_width > 0 {
                Some(ScreenInfo {
                    width: snapshot.stats.screen_width,
                    height: snapshot.stats.screen_height,
                    scale_factor: 1.0,
                    origin_x: 0,
                    origin_y: 0,
                })
            } else {
                None
            },
        }
    }

    /// 本机所有显示器的可读信息（会触发一次录屏权限检查）。
    #[cfg(feature = "host")]
    pub async fn list_displays(&self) -> Result<Vec<capture::DisplayInfo>> {
        tokio::task::spawn_blocking(capture::list_displays)
            .await
            .map_err(|err| anyhow::anyhow!("枚举显示器任务失败：{err}"))?
    }
}

/// 系统默认设备名：优先取环境变量，退化为登录用户名或平台默认名。
pub fn system_name() -> String {
    std::env::var("NEARDESK_HOST_NAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| {
            if cfg!(target_os = "android") {
                "Android".to_string()
            } else {
                "NearDesk".to_string()
            }
        })
}

/// 协议版本，前端握手要用同一个值。
pub fn protocol_version() -> u16 {
    PROTOCOL_VERSION
}
