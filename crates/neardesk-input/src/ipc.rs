//! Windows 提权输入服务 IPC 协议。
//!
//! 非特权桌面进程（`NearDesk.exe`，`asInvoker`）通过本地 Named Pipe 向运行在
//! 当前用户会话内、具备 `NT AUTHORITY\SYSTEM` 权限的 `neardesk-service.exe --agent`
//! 转发 [`InputEvent`]，从而绕过 UIPI 限制向管理员窗口 / UAC 桌面注入键鼠事件。
//!
//! 帧格式：`4 字节小端 u32 长度` + `UTF-8 JSON` 载荷。
//! （`InputEvent` 使用了内部标记枚举 `#[serde(tag = "kind")]`，不能使用 bincode 1.3。）

use anyhow::{bail, Context, Result};
use neardesk_protocol::{InputEvent, ScreenInfo};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Read, Write};

/// Windows SCM 服务名。
pub const SERVICE_NAME: &str = "NearDeskInput";
/// Windows 服务显示名称。
pub const SERVICE_DISPLAY_NAME: &str = "NearDesk Input Service";
/// Windows 服务描述。
pub const SERVICE_DESCRIPTION: &str =
    "Allows NearDesk to inject keyboard and mouse input into elevated Windows applications and UAC prompts.";
/// Named Pipe 端点。
pub const PIPE_NAME: &str = r"\\.\pipe\neardesk-input-v1";
/// IPC 协议版本（v2 起包含安全桌面 SYSTEM 抓屏管道，v3 起包含 3D 游戏相对鼠标位移 `MouseMoveRel`）。
pub const IPC_PROTOCOL_VERSION: u16 = 3;
/// 单条 IPC 帧最大载荷（64 KiB）。
pub const MAX_IPC_FRAME_BYTES: usize = 64 * 1024;

/// 桌面端发给输入代理的请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServiceRequest {
    Ping,
    Configure {
        screen: ScreenInfo,
        swap_cmd_ctrl: bool,
        allow_input: bool,
    },
    Input {
        event: InputEvent,
    },
    ReleaseAll,
}

/// 输入代理返回给桌面端的响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ServiceResponse {
    Pong {
        protocol_version: u16,
        session_id: u32,
        is_system: bool,
    },
    Ok,
    Err {
        message: String,
    },
}

/// 前端与 Tauri 命令层可见的系统输入服务状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputServiceStatus {
    /// 当前操作系统是否需要/支持独立系统服务（Windows 为 true）。
    pub supported: bool,
    /// 服务是否已注册到 SCM。
    pub installed: bool,
    /// SCM 服务是否处于运行中。
    pub running: bool,
    /// 当前桌面会话的 SYSTEM 输入代理管道是否可达且完成握手。
    pub agent_ready: bool,
    /// 当前桌面主进程本身是否以管理员权限运行。
    pub process_elevated: bool,
    /// 本地是否能找到 `neardesk-service.exe`。
    pub binary_found: bool,
}

/// 写入一帧长度前缀 JSON 消息。
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<()> {
    let payload = serde_json::to_vec(msg).context("序列化 IPC 消息失败")?;
    if payload.is_empty() || payload.len() > MAX_IPC_FRAME_BYTES {
        bail!(
            "IPC 消息长度超出范围：{} 字节（上限 {} 字节）",
            payload.len(),
            MAX_IPC_FRAME_BYTES
        );
    }
    let len = payload.len() as u32;
    writer
        .write_all(&len.to_le_bytes())
        .context("写入 IPC 帧长度失败")?;
    writer
        .write_all(&payload)
        .context("写入 IPC 帧载荷失败")?;
    writer.flush().context("刷新 IPC 输出流失败")?;
    Ok(())
}

/// 读取一帧长度前缀 JSON 消息；若对端在帧边界正常关闭，返回 `Ok(None)`。
pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    loop {
        match reader.read(&mut len_buf[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).context("读取 IPC 帧长度失败"),
        }
    }
    reader
        .read_exact(&mut len_buf[1..])
        .context("读取 IPC 帧长度头不完整")?;

    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        bail!("非法 IPC 帧长度：{len} 字节（允许 1..={MAX_IPC_FRAME_BYTES}）");
    }

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .context("读取 IPC 帧载荷不完整")?;
    let parsed = serde_json::from_slice(&payload).context("解析 IPC JSON 消息失败")?;
    Ok(Some(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neardesk_protocol::MouseBtn;
    use std::io::Cursor;

    #[test]
    fn roundtrips_all_request_variants() {
        let requests = vec![
            ServiceRequest::Ping,
            ServiceRequest::Configure {
                screen: ScreenInfo {
                    width: 2560,
                    height: 1440,
                    scale_factor: 1.5,
                    origin_x: -2560,
                    origin_y: 0,
                },
                swap_cmd_ctrl: true,
                allow_input: true,
            },
            ServiceRequest::Input {
                event: InputEvent::MouseMove {
                    x_ratio: 0.25,
                    y_ratio: 0.75,
                },
            },
            ServiceRequest::Input {
                event: InputEvent::MouseMoveRel { dx: 18, dy: -7 },
            },
            ServiceRequest::Input {
                event: InputEvent::MouseButton {
                    button: MouseBtn::Right,
                    down: true,
                },
            },
            ServiceRequest::Input {
                event: InputEvent::MouseWheel {
                    delta_x: -2,
                    delta_y: 3,
                },
            },
            ServiceRequest::Input {
                event: InputEvent::Key {
                    code: "KeyA".into(),
                    key: "a".into(),
                    down: true,
                },
            },
            ServiceRequest::Input {
                event: InputEvent::Text {
                    content: "你好 NearDesk".into(),
                },
            },
            ServiceRequest::Input {
                event: InputEvent::ReleaseModifiers,
            },
            ServiceRequest::ReleaseAll,
        ];

        let mut buf = Vec::new();
        for req in &requests {
            write_frame(&mut buf, req).unwrap();
        }

        let mut cursor = Cursor::new(buf);
        for expected in &requests {
            let decoded: ServiceRequest = read_frame(&mut cursor).unwrap().unwrap();
            assert_eq!(&decoded, expected);
        }
        assert!(read_frame::<_, ServiceRequest>(&mut cursor)
            .unwrap()
            .is_none());
    }

    #[test]
    fn roundtrips_all_response_variants() {
        let responses = vec![
            ServiceResponse::Pong {
                protocol_version: IPC_PROTOCOL_VERSION,
                session_id: 2,
                is_system: true,
            },
            ServiceResponse::Ok,
            ServiceResponse::Err {
                message: "权限不足".into(),
            },
        ];

        let mut buf = Vec::new();
        for resp in &responses {
            write_frame(&mut buf, resp).unwrap();
        }

        let mut cursor = Cursor::new(buf);
        for expected in &responses {
            let decoded: ServiceResponse = read_frame(&mut cursor).unwrap().unwrap();
            assert_eq!(&decoded, expected);
        }
        assert!(read_frame::<_, ServiceResponse>(&mut cursor)
            .unwrap()
            .is_none());
    }

    #[test]
    fn rejects_zero_and_oversized_frames() {
        let zero = 0u32.to_le_bytes();
        let mut cursor = Cursor::new(&zero);
        assert!(read_frame::<_, ServiceRequest>(&mut cursor).is_err());

        let too_big = ((MAX_IPC_FRAME_BYTES as u32) + 1).to_le_bytes();
        let mut cursor = Cursor::new(&too_big);
        assert!(read_frame::<_, ServiceRequest>(&mut cursor).is_err());
    }
}
