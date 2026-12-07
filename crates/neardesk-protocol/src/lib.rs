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
use thiserror::Error;

/// 协议版本。握手时版本不一致会被直接拒绝，避免两端对着不兼容的字段互相误判。
pub const PROTOCOL_VERSION: u16 = 1;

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
/// 单条发现回包的上限，超过即丢弃。
pub const DISCOVERY_MAX_DATAGRAM: usize = 1400;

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
    /// `"macos"` / `"windows"` / `"linux"`。
    pub os: String,
    pub version: String,
    pub control_port: u16,
    pub screen: Option<ScreenInfo>,
    /// 是否已启动被控服务（未启动时仍会被发现，但无法连接）。
    pub serving: bool,
    /// 是否设置了连接密码。
    pub requires_token: bool,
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
        }
    }
}

/// 把 [`PeerInfo`] 打包成发现回包。
pub fn encode_discovery_reply(info: &PeerInfo) -> Result<Vec<u8>, ProtocolError> {
    let body = bincode::serialize(info)?;
    let mut out = Vec::with_capacity(PEER_MAGIC.len() + body.len());
    out.extend_from_slice(PEER_MAGIC);
    out.extend_from_slice(&body);
    Ok(out)
}

/// 解析发现回包。
pub fn decode_discovery_reply(buf: &[u8]) -> Result<PeerInfo, ProtocolError> {
    let body = buf
        .strip_prefix(PEER_MAGIC)
        .ok_or(ProtocolError::BadMagic)?;
    Ok(bincode::deserialize(body)?)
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
}

/// 控制通道消息，以 JSON 文本帧收发。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ControlMessage {
    /// 主控端发出的第一条消息。
    Hello {
        version: u16,
        client: String,
        #[serde(default)]
        token: String,
        /// 主控端支持的视频解码格式（按偏好顺序，例如 `["h264", "jpeg"]`）。
        /// 省略或为空时视为仅支持 JPEG，保持向后兼容。
        #[serde(default)]
        codecs: Vec<VideoFormat>,
    },
    /// 被控端接受连接后下发的会话参数。
    Welcome {
        version: u16,
        host: String,
        os: String,
        screen: ScreenInfo,
        fps: u32,
        format: VideoFormat,
        /// 本次会话实际启用的编码后端名称（如 `h264_videotoolbox`、`h264_amf`、`jpeg`）。
        #[serde(default)]
        encoder: String,
    },
    /// 拒绝连接，随后被控端会关闭连接。
    Reject { reason: RejectReason },
    /// 主控端请求一个关键帧（画面花屏或刚切回窗口时用）。
    RequestKeyframe,
    /// 主控端确认已收到/渲染的视频帧序号，用于端到端流控、防止 TCP 缓冲膨胀。
    FrameAck { sequence: u32 },
    /// 一条输入事件。
    Input { event: InputEvent },
    /// 剪贴板文本同步。
    Clipboard { text: String },
    /// 被控端每秒推送一次的推流统计。
    Stats {
        fps: f32,
        kbps: f32,
        frames: u64,
        dropped: u64,
    },
    /// 心跳，用于计算往返延迟。
    Ping { ts_ms: u64 },
    Pong { ts_ms: u64 },
    /// 主动断开。
    Bye { reason: String },
}

/// 输入事件，坐标一律使用相对被控端屏幕的比例（0.0 ~ 1.0），避免 DPI 差异。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    MouseMove { x_ratio: f64, y_ratio: f64 },
    MouseButton { button: MouseBtn, down: bool },
    MouseWheel { delta_x: i32, delta_y: i32 },
    /// `code` 是 KeyboardEvent.code（物理键位），`key` 是 KeyboardEvent.key（字符）。
    Key {
        code: String,
        #[serde(default)]
        key: String,
        down: bool,
    },
    Text { content: String },
    /// 释放所有可能卡住的修饰键与鼠标按键（主控窗口失焦或断连时触发）。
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_peer() -> PeerInfo {
        PeerInfo {
            name: "zzerfu-mbp".into(),
            os: "macos".into(),
            version: "0.1.0".into(),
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
    fn discovery_roundtrip() {
        let peer = sample_peer();
        let datagram = encode_discovery_reply(&peer).unwrap();
        assert!(datagram.len() <= DISCOVERY_MAX_DATAGRAM);
        assert_eq!(decode_discovery_reply(&datagram).unwrap(), peer);
    }

    #[test]
    fn discovery_rejects_foreign_datagram() {
        assert!(decode_discovery_reply(b"HTTP/1.1 200 OK").is_err());
        assert!(is_discovery_request(DISCOVERY_MAGIC));
        assert!(!is_discovery_request(b"hello"));
    }

    #[test]
    fn control_message_json_roundtrip() {
        let msg = ControlMessage::Hello {
            version: PROTOCOL_VERSION,
            client: "NearDesk Viewer".into(),
            token: "1234".into(),
            codecs: vec![VideoFormat::H264, VideoFormat::Jpeg],
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"t\":\"hello\""));
        assert!(json.contains("\"h264\""));
        assert_eq!(serde_json::from_str::<ControlMessage>(&json).unwrap(), msg);
    }

    #[test]
    fn hello_without_codecs_defaults_to_empty() {
        let legacy = r#"{"t":"hello","version":1,"client":"old","token":""}"#;
        let parsed: ControlMessage = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            parsed,
            ControlMessage::Hello {
                version: 1,
                client: "old".into(),
                token: String::new(),
                codecs: Vec::new(),
            }
        );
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
        assert_eq!(json, r#"{"kind":"mouse_button","button":"right","down":true}"#);
    }

    #[test]
    fn oversized_frame_is_rejected() {
        assert!(check_frame_size(MAX_FRAME_BYTES).is_ok());
        assert!(check_frame_size(MAX_FRAME_BYTES + 1).is_err());
    }
}
