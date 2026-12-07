pub use neardesk_capture as capture;
pub use neardesk_codec as codec;
pub use neardesk_input as input;
pub use neardesk_net as net;
pub use neardesk_protocol as protocol;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub swap_cmd_ctrl: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            fps: 60,
            bitrate_kbps: 12_000,
            swap_cmd_ctrl: true,
        }
    }
}
