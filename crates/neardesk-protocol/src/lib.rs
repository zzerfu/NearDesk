use serde::{Deserialize, Serialize};

pub const CONTROL_PORT: u16 = 9527;
pub const DISCOVERY_PORT: u16 = 9528;
pub const DISCOVERY_MAGIC: &[u8] = b"NEARDESK_DISCOVER_V1";

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketType {
    VideoFrame = 1,
    ControlInput = 2,
    RequestKeyframe = 3,
    ClipboardSync = 4,
    Heartbeat = 5,
}

impl TryFrom<u8> for PacketType {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::VideoFrame),
            2 => Ok(Self::ControlInput),
            3 => Ok(Self::RequestKeyframe),
            4 => Ok(Self::ClipboardSync),
            5 => Ok(Self::Heartbeat),
            other => Err(other),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub hostname: String,
    pub os: String,
    pub port: u16,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputEvent {
    MouseMove { x_ratio: f64, y_ratio: f64 },
    MouseButton { button: MouseBtn, down: bool },
    MouseWheel { delta_x: i32, delta_y: i32 },
    Key { code: String, down: bool },
    Text { content: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum MouseBtn {
    Left,
    Middle,
    Right,
}
