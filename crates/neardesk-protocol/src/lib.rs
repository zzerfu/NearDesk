//! NearDesk 线协议。
//!
//! 这里定义三样东西，其余 crate 都以此为准：
//!
//! 1. **局域网发现**：UDP 广播请求 + 单播回包，回包用 bincode 序列化的 [`PeerInfo`]。
//! 2. **控制通道**：WebSocket 文本帧承载的 JSON [`ControlMessage`]（握手、输入、心跳、统计）。
//! 3. **视频通道**：WebSocket 二进制帧 = 固定 28 字节头 [`FrameHeader`] + 编码后的图像载荷。
//!
//! 用 JSON 承载控制消息是为了让前端 WebView 与 Rust 共用同一份协议定义，
//! 视频帧走二进制是为了避免 base64 带来的 33% 带宽浪费。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// 协议版本。握手时版本不一致会被直接拒绝，避免两端对着不兼容的字段互相误判。
pub const PROTOCOL_VERSION: u16 = 2;

/// 控制 / 视频 WebSocket 端口。
pub const CONTROL_PORT: u16 = 9527;
/// 局域网发现 UDP 端口。
pub const DISCOVERY_PORT: u16 = 9528;

/// 发现请求的固定载荷。
pub const DISCOVERY_MAGIC: &[u8] = b"NEARDESK_DISCOVER_V1";
/// 发现回包的魔数前缀。
pub const PEER_MAGIC: &[u8] = b"NEARDESK_PEER_V1";

/// 二进制帧魔数 `"ND"`。
pub const FRAME_MAGIC: u16 = 0x4E44;
/// 二进制帧头长度。
pub const FRAME_HEADER_LEN: usize = 28;
/// 单帧载荷上限，防止对端发送超大帧把内存打爆。
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// 二进制音频帧魔数 `"NA"`。
pub const AUDIO_FRAME_MAGIC: u16 = 0x4E41;
/// 二进制音频帧头长度。
pub const AUDIO_FRAME_HEADER_LEN: usize = 24;
/// 单包音频载荷上限。
pub const MAX_AUDIO_FRAME_BYTES: usize = 512 * 1024;
/// 二进制文件分片帧魔数 `"NF"`。
pub const FILE_FRAME_MAGIC: u16 = 0x4E46;
/// 二进制文件分片帧头长度。
pub const FILE_FRAME_HEADER_LEN: usize = 24;
/// 单片文件载荷上限（1 MiB）。
pub const MAX_FILE_CHUNK_BYTES: usize = 1024 * 1024;
/// 文件分片标志位：该分片为当前文件最后一块。
pub const FILE_FLAG_EOF: u32 = 1;
/// 单条发现回包的上限，超过即丢弃。
pub const DISCOVERY_MAX_DATAGRAM: usize = 1400;

/// 把字节转成小写十六进制字符串。
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 用连接密码对握手随机数计算 HMAC-SHA256 证明，避免密码明文出现在局域网中。
pub fn auth_proof(token: &str, nonce: &str) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut block_key = [0u8; BLOCK_SIZE];
    let key = token.as_bytes();
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        block_key[..digest.len()].copy_from_slice(&digest);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }

    let mut inner_pad = [0x36u8; BLOCK_SIZE];
    let mut outer_pad = [0x5cu8; BLOCK_SIZE];
    for idx in 0..BLOCK_SIZE {
        inner_pad[idx] ^= block_key[idx];
        outer_pad[idx] ^= block_key[idx];
    }

    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(nonce.as_bytes());
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    hex_encode(&outer.finalize())
}

/// 常量时间字节比较，避免通过响应耗时逐字节推断密码证明。
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    let max_len = left.len().max(right.len());
    for idx in 0..max_len {
        let a = left.get(idx).copied().unwrap_or(0);
        let b = right.get(idx).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("数据包长度不足，无法解析")]
    Truncated,
    #[error("魔数不匹配，不是 NearDesk 数据包")]
    BadMagic,
    #[error("协议版本不兼容：本机 v{local}，对端 v{remote}")]
    VersionMismatch { local: u16, remote: u16 },
    #[error("视频帧过大：{size} 字节（上限 {limit} 字节）")]
    Oversized { size: usize, limit: usize },
    #[error("未知视频格式标记：{0}")]
    UnknownFormat(u8),
    #[error("未知音频格式标记：{0}")]
    UnknownAudioFormat(u8),
    #[error("载荷编解码失败：{0}")]
    Codec(String),
}

impl From<Box<bincode::ErrorKind>> for ProtocolError {
    fn from(err: Box<bincode::ErrorKind>) -> Self {
        ProtocolError::Codec(err.to_string())
    }
}

impl From<serde_json::Error> for ProtocolError {
    fn from(err: serde_json::Error) -> Self {
        ProtocolError::Codec(err.to_string())
    }
}

/// 视频编码策略偏好（前后端设置与被控端配置共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecPreference {
    /// 自动协商：主控端支持 H.264 且本机硬件编码可用时走 H.264，否则回落 JPEG。
    #[default]
    Auto,
    /// 优先使用 H.264（若两端协商失败仍会安全回落 JPEG）。
    H264,
    /// 强制使用软件 JPEG。
    Jpeg,
}

/// 视频编码格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoFormat {
    /// 软件 JPEG，兼容所有 WebView，作为硬件 H.264 不可用时的兜底。
    Jpeg,
    /// H.264（Annex-B），由 VideoToolbox / AMF / NVENC / QSV 等硬编码产出，前端走 WebCodecs 硬解。
    H264,
}

impl VideoFormat {
    pub const fn as_u8(self) -> u8 {
        match self {
            VideoFormat::Jpeg => 1,
            VideoFormat::H264 => 2,
        }
    }

    pub fn from_u8(value: u8) -> Result<Self, ProtocolError> {
        match value {
            1 => Ok(VideoFormat::Jpeg),
            2 => Ok(VideoFormat::H264),
            other => Err(ProtocolError::UnknownFormat(other)),
        }
    }

    /// 该格式的 MIME 类型。
    pub const fn mime(self) -> &'static str {
        match self {
            VideoFormat::Jpeg => "image/jpeg",
            VideoFormat::H264 => "video/avc",
        }
    }
}

/// 音频编码格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    /// 交错小端 16 位有符号 PCM。
    PcmS16Le,
}

impl AudioFormat {
    pub const fn as_u8(self) -> u8 {
        match self {
            AudioFormat::PcmS16Le => 1,
        }
    }

    pub fn from_u8(value: u8) -> Result<Self, ProtocolError> {
        match value {
            1 => Ok(AudioFormat::PcmS16Le),
            other => Err(ProtocolError::UnknownAudioFormat(other)),
        }
    }
}

/// 音频流参数，由被控端在 Welcome 中下发给主控端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStreamInfo {
    pub format: AudioFormat,
    pub sample_rate: u32,
    pub channels: u8,
}

/// 屏幕逻辑尺寸与虚拟桌面原点，握手时下发给主控端做坐标换算与画布比例。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenInfo {
    /// 物理像素宽度（Retina 下是逻辑点数的 2 倍）。
    pub width: u32,
    /// 物理像素高度。
    pub height: u32,
    /// 系统缩放因子，macOS Retina 通常为 2.0。
    pub scale_factor: f32,
    /// 显示器在虚拟桌面坐标系中的原点 X（macOS 为逻辑点，Windows 为物理像素）。
    #[serde(default)]
    pub origin_x: i32,
    /// 显示器在虚拟桌面坐标系中的原点 Y。
    #[serde(default)]
    pub origin_y: i32,
}

impl ScreenInfo {
    /// 逻辑宽度：注入鼠标坐标时要用的值（enigo 在 macOS 上按逻辑点工作）。
    pub fn logical_width(&self) -> f32 {
        self.width as f32 / self.scale_factor.max(0.1)
    }

    pub fn logical_height(&self) -> f32 {
        self.height as f32 / self.scale_factor.max(0.1)
    }
}

impl Default for ScreenInfo {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        }
    }
}

/// 被控端向局域网广播的自身信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub name: String,
    /// `"macos"` / `"windows"` / `"linux"` / `"android"`。
    pub os: String,
    pub version: String,
    pub control_port: u16,
    pub screen: Option<ScreenInfo>,
    /// 是否已启动被控服务（未启动时仍会被发现，但无法连接）。
    pub serving: bool,
    /// 是否设置了连接密码。
    pub requires_token: bool,
    /// 实例唯一标识，用于在多网卡环境下合并同一台设备并过滤本机回环。
    #[serde(default)]
    pub instance_id: String,
}

impl PeerInfo {
    pub fn new(name: impl Into<String>, os: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            os: os.into(),
            version: version.into(),
            control_port: CONTROL_PORT,
            screen: None,
            serving: false,
            requires_token: false,
            instance_id: String::new(),
        }
    }

    pub fn with_instance_id(mut self, instance_id: impl Into<String>) -> Self {
        self.instance_id = instance_id.into();
        self
    }
}

#[derive(Deserialize)]
struct LegacyPeerInfo {
    name: String,
    os: String,
    version: String,
    control_port: u16,
    screen: Option<ScreenInfo>,
    serving: bool,
    requires_token: bool,
}

/// 把 [`PeerInfo`] 打包成发现回包。
pub fn encode_discovery_reply(info: &PeerInfo) -> Result<Vec<u8>, ProtocolError> {
    let body = bincode::serialize(info)?;
    let mut out = Vec::with_capacity(PEER_MAGIC.len() + body.len());
    out.extend_from_slice(PEER_MAGIC);
    out.extend_from_slice(&body);
    Ok(out)
}

/// 解析发现回包（兼容未携带 `instance_id` 的旧版回包）。
pub fn decode_discovery_reply(buf: &[u8]) -> Result<PeerInfo, ProtocolError> {
    let body = buf
        .strip_prefix(PEER_MAGIC)
        .ok_or(ProtocolError::BadMagic)?;
    if let Ok(info) = bincode::deserialize::<PeerInfo>(body) {
        return Ok(info);
    }
    let legacy: LegacyPeerInfo = bincode::deserialize(body)?;
    Ok(PeerInfo {
        name: legacy.name,
        os: legacy.os,
        version: legacy.version,
        control_port: legacy.control_port,
        screen: legacy.screen,
        serving: legacy.serving,
        requires_token: legacy.requires_token,
        instance_id: String::new(),
    })
}

/// 判断一个 UDP 载荷是不是发现请求。
pub fn is_discovery_request(buf: &[u8]) -> bool {
    buf == DISCOVERY_MAGIC
}

/// 拒绝连接的原因，前端据此给出可读提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// 密码错误。
    BadToken,
    /// 已有主控端在连接。
    Busy,
    /// 协议版本不一致。
    VersionMismatch,
    /// 被控端正在关闭。
    ShuttingDown,
    /// 被控端无法采集画面（多半是没给录屏权限）。
    Unavailable,
    /// 同一来源连续多次密码错误，暂时锁定握手。
    TooManyAttempts,
}

/// 被控端显示器简要信息（会话内切换显示器用）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayOption {
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub is_primary: bool,
}

/// 控制通道消息，以 JSON 文本帧收发。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ControlMessage {
    /// 被控端在 WebSocket 建连后立即下发的随机数，主控端需用 `HMAC-SHA256(token, nonce)` 应答。
    Challenge {
        nonce: String,
    },
    /// 主控端发出的第一条消息。
    Hello {
        version: u16,
        client: String,
        /// 对 `Challenge.nonce` 计算得到的 HMAC-SHA256 小写十六进制证明；无密码时为空。
        #[serde(default)]
        proof: String,
        /// 主控端支持的视频解码格式（按偏好顺序，例如 `["h264", "jpeg"]`）。
        /// 省略或为空时视为仅支持 JPEG，保持向后兼容。
        #[serde(default)]
        codecs: Vec<VideoFormat>,
        /// 主控端是否希望接收被控端系统声音。
        #[serde(default)]
        audio: bool,
    },
    /// 被控端接受连接后下发的会话参数。
    Welcome {
        version: u16,
        host: String,
        os: String,
        screen: ScreenInfo,
        fps: u32,
        /// H.264 目标码率（kbps）；JPEG 模式下仅用于界面展示。
        #[serde(default)]
        bitrate_kbps: u32,
        /// 编码输出宽度上限（物理像素）。
        #[serde(default)]
        max_width: u32,
        format: VideoFormat,
        /// 本次会话实际启用的编码后端名称（如 `h264_videotoolbox`、`h264_amf`、`jpeg`）。
        #[serde(default)]
        encoder: String,
        /// 本次会话是否启用了系统音频推送及其格式参数。
        #[serde(default)]
        audio: Option<AudioStreamInfo>,
        /// 被控端可选显示器列表，供主控端会话中动态切换。
        #[serde(default)]
        displays: Vec<DisplayOption>,
        /// 当前正在采集的显示器 id。
        #[serde(default)]
        active_display_id: Option<u32>,
        /// 被控端是否启用了 Cmd/Ctrl 互换（主控端据此显示按键提示）。
        #[serde(default)]
        swap_cmd_ctrl: bool,
        /// 被控端是否允许注入键鼠；false 表示只读观看。
        #[serde(default)]
        allow_input: bool,
        /// 本次会话建立时被控端本机扬声器是否处于静音状态（由被控端默认设置决定）。
        #[serde(default)]
        host_audio_muted: bool,
    },
    /// 主控端动态开关音频推流与被控端扬声器静音状态。
    SetAudio {
        enabled: bool,
        /// 主控端显式控制被控端本机扬声器是否静音；`None` 表示保持现状（向后兼容旧版主控端）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_muted: Option<bool>,
    },
    /// 主控端会话中动态调整画质参数（不切换编码格式）。
    SetQuality {
        fps: u32,
        bitrate_kbps: u32,
        max_width: u32,
        jpeg_quality: u8,
    },
    /// 主控端会话中动态切换被控端共享的显示器。
    SetDisplay {
        display_id: Option<u32>,
    },
    /// 拒绝连接，随后被控端会关闭连接。
    Reject {
        reason: RejectReason,
    },
    /// 主控端请求一个关键帧（画面花屏或刚切回窗口时用）。
    RequestKeyframe,
    /// 主控端确认已收到/渲染的视频帧序号，用于端到端流控、防止 TCP 缓冲膨胀。
    FrameAck {
        sequence: u32,
    },
    /// 一条输入事件。
    Input {
        event: InputEvent,
    },
    /// 剪贴板文本同步。
    Clipboard {
        text: String,
    },
    /// 被控端周期性推送的推流统计（默认每 500ms 一窗）。
    Stats {
        /// 实际编码并发送的帧率。
        fps: f32,
        /// 真实捕获到的新帧速率（不再计入静止超时占位帧），旧版被控端省略时默认 0。
        #[serde(default)]
        capture_fps: f32,
        kbps: f32,
        frames: u64,
        dropped: u64,
        /// 本统计窗口内活跃推流帧之间的最大发送间隔（毫秒，用于暴露 60~999ms 瞬时卡顿），
        /// 旧版被控端省略时默认 0。
        #[serde(default)]
        max_frame_gap_ms: u32,
    },
    /// 被控端系统光标显隐状态变化（用于 3D 游戏打开设置/背包时自动恢复本地鼠标指针）。
    CursorState {
        visible: bool,
    },
    /// 心跳，用于计算往返延迟。
    Ping {
        ts_ms: u64,
    },
    Pong {
        ts_ms: u64,
    },
    /// 主动断开。
    Bye {
        reason: String,
    },
    /// 发起文件或目录传输请求。
    FileOffer {
        transfer_id: u32,
        path: String,
        size: u64,
        #[serde(default)]
        is_dir: bool,
    },
    /// 接收端同意接收该文件。
    FileAccept {
        transfer_id: u32,
    },
    /// 接收端确认已落盘字节进度（用于流控）。
    FileAck {
        transfer_id: u32,
        received_bytes: u64,
    },
    /// 文件或目录接收完成并落盘。
    FileComplete {
        transfer_id: u32,
        saved_path: String,
    },
    /// 文件传输发生错误。
    FileError {
        transfer_id: u32,
        message: String,
    },
    /// 主动取消文件传输。
    FileCancel {
        transfer_id: u32,
    },
}

/// 输入事件，坐标一律使用相对被控端屏幕的比例（0.0 ~ 1.0），避免 DPI 差异。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    MouseMove {
        x_ratio: f64,
        y_ratio: f64,
    },
    /// 相对鼠标位移（3D 游戏视角/指针锁定模式，Windows 下发送原生 `MOUSEEVENTF_MOVE` 相对输入）。
    MouseMoveRel {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        button: MouseBtn,
        down: bool,
    },
    MouseWheel {
        delta_x: i32,
        delta_y: i32,
    },
    /// `code` 是 KeyboardEvent.code（物理键位），`key` 是 KeyboardEvent.key（字符）。
    Key {
        code: String,
        #[serde(default)]
        key: String,
        down: bool,
    },
    Text {
        content: String,
    },
    /// 释放所有可能卡住的修饰键与鼠标按钮（主控窗口失焦或断连时触发）。
    ReleaseModifiers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseBtn {
    Left,
    Middle,
    Right,
}

/// 二进制视频帧头。
///
/// 布局（大端）：
///
/// ```text
/// 0..2   魔数 0x4E44
/// 2..4   协议版本 u16
/// 4      视频格式 u8
/// 5      标志位 u8（bit0 = 关键帧）
/// 6..8   保留 u16
/// 8..12  宽 u32
/// 12..16 高 u32
/// 16..20 序列号 u32
/// 20..28 呈现时间戳（毫秒）u64
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub format: VideoFormat,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
    pub sequence: u32,
    pub pts_ms: u64,
}

impl FrameHeader {
    pub fn new(
        format: VideoFormat,
        keyframe: bool,
        width: u32,
        height: u32,
        sequence: u32,
        pts_ms: u64,
    ) -> Self {
        Self {
            format,
            keyframe,
            width,
            height,
            sequence,
            pts_ms,
        }
    }

    pub fn to_bytes(self) -> [u8; FRAME_HEADER_LEN] {
        let mut buf = [0u8; FRAME_HEADER_LEN];
        buf[0..2].copy_from_slice(&FRAME_MAGIC.to_be_bytes());
        buf[2..4].copy_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        buf[4] = self.format.as_u8();
        buf[5] = u8::from(self.keyframe);
        buf[8..12].copy_from_slice(&self.width.to_be_bytes());
        buf[12..16].copy_from_slice(&self.height.to_be_bytes());
        buf[16..20].copy_from_slice(&self.sequence.to_be_bytes());
        buf[20..28].copy_from_slice(&self.pts_ms.to_be_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < FRAME_HEADER_LEN {
            return Err(ProtocolError::Truncated);
        }
        let magic = u16::from_be_bytes([buf[0], buf[1]]);
        if magic != FRAME_MAGIC {
            return Err(ProtocolError::BadMagic);
        }
        let version = u16::from_be_bytes([buf[2], buf[3]]);
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::VersionMismatch {
                local: PROTOCOL_VERSION,
                remote: version,
            });
        }
        Ok(Self {
            format: VideoFormat::from_u8(buf[4])?,
            keyframe: buf[5] & 0b1 == 1,
            width: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            height: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
            sequence: u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]),
            pts_ms: u64::from_be_bytes([
                buf[20], buf[21], buf[22], buf[23], buf[24], buf[25], buf[26], buf[27],
            ]),
        })
    }
}

/// 校验帧载荷长度是否在允许范围内。
pub fn check_frame_size(payload_len: usize) -> Result<(), ProtocolError> {
    if payload_len > MAX_FRAME_BYTES {
        return Err(ProtocolError::Oversized {
            size: payload_len,
            limit: MAX_FRAME_BYTES,
        });
    }
    Ok(())
}

/// 二进制音频帧头。
///
/// 布局（大端）：
///
/// ```text
/// 0..2   魔数 0x4E41 ("NA")
/// 2..4   协议版本 u16
/// 4      音频格式 u8
/// 5      声道数 u8
/// 6..8   保留 u16
/// 8..12  采样率 u32
/// 12..16 序列号 u32
/// 16..24 呈现时间戳（毫秒）u64
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFrameHeader {
    pub format: AudioFormat,
    pub channels: u8,
    pub sample_rate: u32,
    pub sequence: u32,
    pub pts_ms: u64,
}

impl AudioFrameHeader {
    pub fn new(
        format: AudioFormat,
        channels: u8,
        sample_rate: u32,
        sequence: u32,
        pts_ms: u64,
    ) -> Self {
        Self {
            format,
            channels,
            sample_rate,
            sequence,
            pts_ms,
        }
    }

    pub fn to_bytes(self) -> [u8; AUDIO_FRAME_HEADER_LEN] {
        let mut buf = [0u8; AUDIO_FRAME_HEADER_LEN];
        buf[0..2].copy_from_slice(&AUDIO_FRAME_MAGIC.to_be_bytes());
        buf[2..4].copy_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        buf[4] = self.format.as_u8();
        buf[5] = self.channels;
        buf[8..12].copy_from_slice(&self.sample_rate.to_be_bytes());
        buf[12..16].copy_from_slice(&self.sequence.to_be_bytes());
        buf[16..24].copy_from_slice(&self.pts_ms.to_be_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < AUDIO_FRAME_HEADER_LEN {
            return Err(ProtocolError::Truncated);
        }
        let magic = u16::from_be_bytes([buf[0], buf[1]]);
        if magic != AUDIO_FRAME_MAGIC {
            return Err(ProtocolError::BadMagic);
        }
        let version = u16::from_be_bytes([buf[2], buf[3]]);
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::VersionMismatch {
                local: PROTOCOL_VERSION,
                remote: version,
            });
        }
        Ok(Self {
            format: AudioFormat::from_u8(buf[4])?,
            channels: buf[5],
            sample_rate: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            sequence: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
            pts_ms: u64::from_be_bytes([
                buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
            ]),
        })
    }
}

/// 校验音频帧载荷长度是否在允许范围内。
pub fn check_audio_frame_size(payload_len: usize) -> Result<(), ProtocolError> {
    if payload_len > MAX_AUDIO_FRAME_BYTES {
        return Err(ProtocolError::Oversized {
            size: payload_len,
            limit: MAX_AUDIO_FRAME_BYTES,
        });
    }
    Ok(())
}

/// 二进制文件分片帧头。
///
/// 布局（大端）：
///
/// ```text
/// 0..2   魔数 0x4E46 ("NF")
/// 2..4   协议版本 u16
/// 4..8   transfer_id u32
/// 8..16  offset u64
/// 16..20 length u32
/// 20..24 flags u32（bit0 = EOF）
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileChunkHeader {
    pub transfer_id: u32,
    pub offset: u64,
    pub length: u32,
    pub flags: u32,
}

impl FileChunkHeader {
    pub fn new(transfer_id: u32, offset: u64, length: u32, eof: bool) -> Self {
        Self {
            transfer_id,
            offset,
            length,
            flags: if eof { FILE_FLAG_EOF } else { 0 },
        }
    }

    pub const fn is_eof(self) -> bool {
        (self.flags & FILE_FLAG_EOF) != 0
    }

    pub fn to_bytes(self) -> [u8; FILE_FRAME_HEADER_LEN] {
        let mut buf = [0u8; FILE_FRAME_HEADER_LEN];
        buf[0..2].copy_from_slice(&FILE_FRAME_MAGIC.to_be_bytes());
        buf[2..4].copy_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        buf[4..8].copy_from_slice(&self.transfer_id.to_be_bytes());
        buf[8..16].copy_from_slice(&self.offset.to_be_bytes());
        buf[16..20].copy_from_slice(&self.length.to_be_bytes());
        buf[20..24].copy_from_slice(&self.flags.to_be_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < FILE_FRAME_HEADER_LEN {
            return Err(ProtocolError::Truncated);
        }
        let magic = u16::from_be_bytes([buf[0], buf[1]]);
        if magic != FILE_FRAME_MAGIC {
            return Err(ProtocolError::BadMagic);
        }
        let version = u16::from_be_bytes([buf[2], buf[3]]);
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::VersionMismatch {
                local: PROTOCOL_VERSION,
                remote: version,
            });
        }
        Ok(Self {
            transfer_id: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            offset: u64::from_be_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]),
            length: u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]),
            flags: u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]),
        })
    }
}

/// 校验文件分片载荷长度是否在允许范围内。
pub fn check_file_chunk_size(payload_len: usize) -> Result<(), ProtocolError> {
    if payload_len > MAX_FILE_CHUNK_BYTES {
        return Err(ProtocolError::Oversized {
            size: payload_len,
            limit: MAX_FILE_CHUNK_BYTES,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_peer() -> PeerInfo {
        PeerInfo {
            name: "zzerfu-mbp".into(),
            os: "macos".into(),
            version: "0.1.5".into(),
            control_port: CONTROL_PORT,
            screen: Some(ScreenInfo {
                width: 3024,
                height: 1964,
                scale_factor: 2.0,
                origin_x: 0,
                origin_y: 0,
            }),
            serving: true,
            requires_token: false,
            instance_id: "inst-mbp-1".into(),
        }
    }

    #[test]
    fn frame_header_roundtrip() {
        let header = FrameHeader::new(VideoFormat::H264, true, 2560, 1600, 42, 1_234_567);
        let bytes = header.to_bytes();
        assert_eq!(bytes.len(), FRAME_HEADER_LEN);
        assert_eq!(FrameHeader::from_bytes(&bytes).unwrap(), header);
    }

    #[test]
    fn frame_header_rejects_bad_input() {
        assert!(matches!(
            FrameHeader::from_bytes(&[0u8; 4]),
            Err(ProtocolError::Truncated)
        ));

        let mut bytes = FrameHeader::new(VideoFormat::Jpeg, false, 1, 1, 0, 0).to_bytes();
        bytes[0] = 0;
        assert!(matches!(
            FrameHeader::from_bytes(&bytes),
            Err(ProtocolError::BadMagic)
        ));
    }

    #[test]
    fn screen_info_uses_scale_factor() {
        let screen = ScreenInfo {
            width: 3024,
            height: 1964,
            scale_factor: 2.0,
            origin_x: -1920,
            origin_y: 0,
        };
        assert!((screen.logical_width() - 1512.0).abs() < f32::EPSILON);
        assert!((screen.logical_height() - 982.0).abs() < f32::EPSILON);
    }

    #[test]
    fn discovery_roundtrip_and_legacy_fallback() {
        let peer = sample_peer();
        let datagram = encode_discovery_reply(&peer).unwrap();
        assert!(datagram.len() <= DISCOVERY_MAX_DATAGRAM);
        assert_eq!(decode_discovery_reply(&datagram).unwrap(), peer);

        #[derive(Serialize)]
        struct LegacyWire {
            name: String,
            os: String,
            version: String,
            control_port: u16,
            screen: Option<ScreenInfo>,
            serving: bool,
            requires_token: bool,
        }
        let legacy_wire = LegacyWire {
            name: "old-pc".into(),
            os: "windows".into(),
            version: "0.1.5".into(),
            control_port: CONTROL_PORT,
            screen: None,
            serving: true,
            requires_token: false,
        };
        let mut legacy_datagram = Vec::from(PEER_MAGIC);
        legacy_datagram.extend_from_slice(&bincode::serialize(&legacy_wire).unwrap());
        let decoded = decode_discovery_reply(&legacy_datagram).unwrap();
        assert_eq!(decoded.name, "old-pc");
        assert!(decoded.instance_id.is_empty());
    }

    #[test]
    fn discovery_rejects_foreign_datagram() {
        assert!(decode_discovery_reply(b"HTTP/1.1 200 OK").is_err());
        assert!(is_discovery_request(DISCOVERY_MAGIC));
        assert!(!is_discovery_request(b"hello"));
    }

    #[test]
    fn auth_proof_matches_hmac_sha256_vector() {
        assert_eq!(
            auth_proof("s3cret", "0123456789abcdef"),
            "8e4bedf960b3322bf95aa5b463fe50a7a945080a9e5fd8fdf8eaf514cae2d77d"
        );
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn control_message_json_roundtrip() {
        let msg = ControlMessage::Hello {
            version: PROTOCOL_VERSION,
            client: "NearDesk Viewer".into(),
            proof: "deadbeef".into(),
            codecs: vec![VideoFormat::H264, VideoFormat::Jpeg],
            audio: true,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"t\":\"hello\""));
        assert!(json.contains("\"h264\""));
        assert!(json.contains("\"audio\":true"));
        assert_eq!(serde_json::from_str::<ControlMessage>(&json).unwrap(), msg);
    }

    #[test]
    fn hello_without_codecs_defaults_to_empty() {
        let legacy = r#"{"t":"hello","version":1,"client":"old"}"#;
        let parsed: ControlMessage = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            parsed,
            ControlMessage::Hello {
                version: 1,
                client: "old".into(),
                proof: String::new(),
                codecs: Vec::new(),
                audio: false,
            }
        );
    }

    #[test]
    fn legacy_welcome_and_stats_use_safe_defaults() {
        let welcome = r#"{
            "t":"welcome","version":1,"host":"old","os":"macos",
            "screen":{"width":1920,"height":1080,"scale_factor":1},
            "fps":60,"format":"h264"
        }"#;
        let parsed: ControlMessage = serde_json::from_str(welcome).unwrap();
        match parsed {
            ControlMessage::Welcome {
                bitrate_kbps,
                max_width,
                audio,
                ..
            } => {
                assert_eq!(bitrate_kbps, 0);
                assert_eq!(max_width, 0);
                assert_eq!(audio, None);
            }
            other => panic!("期望 Welcome，实际 {other:?}"),
        }

        let stats = r#"{"t":"stats","fps":20,"kbps":3000,"frames":20,"dropped":0}"#;
        let parsed: ControlMessage = serde_json::from_str(stats).unwrap();
        match parsed {
            ControlMessage::Stats {
                capture_fps,
                max_frame_gap_ms,
                ..
            } => {
                assert_eq!(capture_fps, 0.0);
                assert_eq!(max_frame_gap_ms, 0);
            }
            other => panic!("期望 Stats，实际 {other:?}"),
        }
    }

    #[test]
    fn frame_ack_json_roundtrip() {
        let msg = ControlMessage::FrameAck { sequence: 42 };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"t":"frame_ack","sequence":42}"#);
        assert_eq!(serde_json::from_str::<ControlMessage>(&json).unwrap(), msg);
    }

    #[test]
    fn input_event_uses_snake_case_tag() {
        let event = InputEvent::MouseButton {
            button: MouseBtn::Right,
            down: true,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"mouse_button","button":"right","down":true}"#
        );
    }

    #[test]
    fn oversized_frame_is_rejected() {
        assert!(check_frame_size(MAX_FRAME_BYTES).is_ok());
        assert!(check_frame_size(MAX_FRAME_BYTES + 1).is_err());
    }

    #[test]
    fn audio_frame_header_roundtrip() {
        let header = AudioFrameHeader::new(AudioFormat::PcmS16Le, 2, 48_000, 17, 987_654);
        let bytes = header.to_bytes();
        assert_eq!(bytes.len(), AUDIO_FRAME_HEADER_LEN);
        assert_eq!(AudioFrameHeader::from_bytes(&bytes).unwrap(), header);
    }

    #[test]
    fn audio_frame_header_rejects_bad_input() {
        assert!(matches!(
            AudioFrameHeader::from_bytes(&[0u8; 8]),
            Err(ProtocolError::Truncated)
        ));

        let mut bytes = AudioFrameHeader::new(AudioFormat::PcmS16Le, 2, 48_000, 1, 0).to_bytes();
        bytes[0] = 0;
        assert!(matches!(
            AudioFrameHeader::from_bytes(&bytes),
            Err(ProtocolError::BadMagic)
        ));

        let mut bad_fmt = AudioFrameHeader::new(AudioFormat::PcmS16Le, 2, 48_000, 1, 0).to_bytes();
        bad_fmt[4] = 99;
        assert!(matches!(
            AudioFrameHeader::from_bytes(&bad_fmt),
            Err(ProtocolError::UnknownAudioFormat(99))
        ));
    }

    #[test]
    fn set_audio_json_roundtrip() {
        let msg = ControlMessage::SetAudio {
            enabled: false,
            host_muted: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"t":"set_audio","enabled":false}"#);
        assert_eq!(serde_json::from_str::<ControlMessage>(&json).unwrap(), msg);

        let with_host = ControlMessage::SetAudio {
            enabled: true,
            host_muted: Some(true),
        };
        let json2 = serde_json::to_string(&with_host).unwrap();
        assert_eq!(
            json2,
            r#"{"t":"set_audio","enabled":true,"host_muted":true}"#
        );
        assert_eq!(
            serde_json::from_str::<ControlMessage>(&json2).unwrap(),
            with_host
        );
    }

    #[test]
    fn oversized_audio_frame_is_rejected() {
        assert!(check_audio_frame_size(MAX_AUDIO_FRAME_BYTES).is_ok());
        assert!(check_audio_frame_size(MAX_AUDIO_FRAME_BYTES + 1).is_err());
    }

    #[test]
    fn file_chunk_header_roundtrip() {
        let header = FileChunkHeader::new(7, 1024 * 1024 * 5, 262_144, true);
        let bytes = header.to_bytes();
        assert_eq!(bytes.len(), FILE_FRAME_HEADER_LEN);
        let parsed = FileChunkHeader::from_bytes(&bytes).unwrap();
        assert_eq!(parsed, header);
        assert!(parsed.is_eof());
    }

    #[test]
    fn file_chunk_header_rejects_bad_input() {
        assert!(matches!(
            FileChunkHeader::from_bytes(&[0u8; 10]),
            Err(ProtocolError::Truncated)
        ));

        let mut bad_magic = FileChunkHeader::new(1, 0, 128, false).to_bytes();
        bad_magic[1] = 0;
        assert!(matches!(
            FileChunkHeader::from_bytes(&bad_magic),
            Err(ProtocolError::BadMagic)
        ));

        assert!(check_file_chunk_size(MAX_FILE_CHUNK_BYTES).is_ok());
        assert!(check_file_chunk_size(MAX_FILE_CHUNK_BYTES + 1).is_err());
    }

    #[test]
    fn file_control_messages_json_roundtrip() {
        let messages = vec![
            ControlMessage::FileOffer {
                transfer_id: 1,
                path: "docs/readme.txt".into(),
                size: 4096,
                is_dir: false,
            },
            ControlMessage::FileAccept { transfer_id: 1 },
            ControlMessage::FileAck {
                transfer_id: 1,
                received_bytes: 262_144,
            },
            ControlMessage::FileComplete {
                transfer_id: 1,
                saved_path: "/tmp/NearDesk/docs/readme.txt".into(),
            },
            ControlMessage::FileError {
                transfer_id: 1,
                message: "disk full".into(),
            },
            ControlMessage::FileCancel { transfer_id: 1 },
        ];
        for msg in messages {
            let json = serde_json::to_string(&msg).unwrap();
            assert_eq!(serde_json::from_str::<ControlMessage>(&json).unwrap(), msg);
        }

        let legacy_offer = r#"{"t":"file_offer","transfer_id":3,"path":"a.txt","size":10}"#;
        let parsed: ControlMessage = serde_json::from_str(legacy_offer).unwrap();
        assert_eq!(
            parsed,
            ControlMessage::FileOffer {
                transfer_id: 3,
                path: "a.txt".into(),
                size: 10,
                is_dir: false,
            }
        );
    }
}
