use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecKind {
    H264,
    JpegFallback,
}

pub struct EncodedPacket {
    pub codec: CodecKind,
    pub is_keyframe: bool,
    pub timestamp_us: u64,
    pub data: Vec<u8>,
}

pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

pub trait VideoEncoder: Send {
    fn encode(&mut self, rgba: &[u8], timestamp_us: u64) -> Result<EncodedPacket>;
    fn request_keyframe(&mut self);
}
