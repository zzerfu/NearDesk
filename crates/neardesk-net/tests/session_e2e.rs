//! 会话端到端测试。
//!
//! 不碰真实屏幕：被控端用 [`MockFrameSource`] 生成画面，主控端用 tokio-tungstenite
//! 直接连本地随机端口。验证握手、鉴权、推流、输入与断线重连这五条主路径。

use futures_util::{SinkExt, StreamExt};
use neardesk_capture::MockFrameSource;
use neardesk_codec::{EncoderConfig, VideoCodecPreference};
use neardesk_net::{HostServer, SessionEvent, SessionOptions, SourceFactory};
use neardesk_protocol::{
    ControlMessage, FrameHeader, InputEvent, MouseBtn, RejectReason, VideoFormat,
    FRAME_HEADER_LEN, PROTOCOL_VERSION,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn mock_options(token: &str) -> SessionOptions {
    let factory: SourceFactory =
        Arc::new(|_| Ok(Box::new(MockFrameSource::new(320, 200)) as Box<_>));
    SessionOptions {
        port: 0, // 交给系统分配空闲端口，避免测试之间抢占
        display_id: None,
        encoder: EncoderConfig {
            fps: 20,
            max_width: 320,
            jpeg_quality: 60,
            bitrate_kbps: 4000,
            codec: VideoCodecPreference::Auto,
        },
        token: token.to_string(),
        swap_cmd_ctrl: true,
        // 测试不碰系统辅助功能接口，避免 macOS 权限弹窗把用例挂住
        allow_input: false,
        source_factory: factory,
    }
}

async fn connect(port: u16) -> Client {
    let url = format!("ws://127.0.0.1:{port}");
    let (client, _response) = connect_async(url).await.expect("连接被控端失败");
    client
}

async fn send_json(client: &mut Client, message: &ControlMessage) {
    let json = serde_json::to_string(message).unwrap();
    client.send(Message::Text(json.into())).await.unwrap();
}

async fn next_control(client: &mut Client, timeout: Duration) -> ControlMessage {
    loop {
        let message = tokio::time::timeout(timeout, client.next())
            .await
            .expect("等待消息超时")
            .expect("连接已关闭")
            .expect("读取消息失败");
        match message {
            Message::Text(text) => {
                return serde_json::from_str(text.as_str()).expect("控制消息不是合法 JSON")
            }
            Message::Binary(_) => continue,
            Message::Close(_) => panic!("对端提前关闭连接"),
            _ => continue,
        }
    }
}

async fn next_binary(client: &mut Client, timeout: Duration) -> Vec<u8> {
    loop {
        let message = tokio::time::timeout(timeout, client.next())
            .await
            .expect("等待视频帧超时")
            .expect("连接已关闭")
            .expect("读取消息失败");
        match message {
            Message::Binary(bytes) => return bytes,
            Message::Text(_) => continue,
            Message::Close(_) => panic!("对端提前关闭连接"),
            _ => continue,
        }
    }
}

async fn start_host(token: &str) -> (HostServer, u16, mpsc::UnboundedReceiver<SessionEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let server = HostServer::start(mock_options(token), tx)
        .await
        .expect("启动被控端失败");
    let port = server.addr().port();
    (server, port, rx)
}

#[tokio::test]
async fn streams_frames_and_accepts_input() {
    let (server, port, mut events) = start_host("").await;
    let mut client = connect(port).await;

    send_json(
        &mut client,
        &ControlMessage::Hello {
            version: PROTOCOL_VERSION,
            client: "integration-test".into(),
            token: String::new(),
            codecs: vec![VideoFormat::Jpeg],
        },
    )
    .await;

    let welcome = next_control(&mut client, Duration::from_secs(3)).await;
    match welcome {
        ControlMessage::Welcome {
            screen,
            format,
            fps,
            encoder,
            ..
        } => {
            assert_eq!((screen.width, screen.height), (320, 200));
            assert_eq!(fps, 20);
            assert_eq!(format, VideoFormat::Jpeg);
            assert_eq!(encoder, "jpeg");
        }
        other => panic!("期望 Welcome，实际 {other:?}"),
    }

    // 第一帧必须是完整 JPEG
    let frame = next_binary(&mut client, Duration::from_secs(5)).await;
    assert!(frame.len() > FRAME_HEADER_LEN);
    let header = FrameHeader::from_bytes(&frame[..FRAME_HEADER_LEN]).expect("帧头解析失败");
    assert_eq!((header.width, header.height), (320, 200));
    assert!(header.keyframe);
    assert_eq!(&frame[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 2], &[0xFF, 0xD8]);

    // 输入事件不应打断会话
    send_json(
        &mut client,
        &ControlMessage::Input {
            event: InputEvent::MouseMove {
                x_ratio: 0.5,
                y_ratio: 0.5,
            },
        },
    )
    .await;
    send_json(
        &mut client,
        &ControlMessage::Input {
            event: InputEvent::MouseButton {
                button: MouseBtn::Left,
                down: true,
            },
        },
    )
    .await;
    send_json(&mut client, &ControlMessage::RequestKeyframe).await;

    // 心跳要能拿回同一个时间戳
    send_json(&mut client, &ControlMessage::Ping { ts_ms: 42 }).await;
    loop {
        let message = next_control(&mut client, Duration::from_secs(3)).await;
        match message {
            ControlMessage::Pong { ts_ms } => {
                assert_eq!(ts_ms, 42);
                break;
            }
            ControlMessage::Stats { .. } => continue,
            other => panic!("期望 Pong，实际 {other:?}"),
        }
    }

    // 会话事件里应当出现「已连接」与「已开始推流」
    let mut saw_connected = false;
    while let Ok(event) = events.try_recv() {
        if matches!(event, SessionEvent::ClientConnected { .. }) {
            saw_connected = true;
        }
    }
    assert!(saw_connected, "缺少 ClientConnected 事件");

    send_json(
        &mut client,
        &ControlMessage::Bye {
            reason: "测试结束".into(),
        },
    )
    .await;
    drop(client);
    server.stop();
}

#[tokio::test]
async fn rejects_wrong_token_and_frees_slot_for_next_client() {
    let (server, port, _events) = start_host("s3cret").await;

    // 1) 密码错误必须被拒绝
    let mut bad = connect(port).await;
    send_json(
        &mut bad,
        &ControlMessage::Hello {
            version: PROTOCOL_VERSION,
            client: "intruder".into(),
            token: "wrong".into(),
            codecs: vec![],
        },
    )
    .await;
    match next_control(&mut bad, Duration::from_secs(3)).await {
        ControlMessage::Reject { reason } => assert_eq!(reason, RejectReason::BadToken),
        other => panic!("期望 Reject(BadToken)，实际 {other:?}"),
    }
    drop(bad);

    // 2) 正确密码可以连上，说明上面的拒绝没有把占位标记漏掉
    let mut good = connect(port).await;
    send_json(
        &mut good,
        &ControlMessage::Hello {
            version: PROTOCOL_VERSION,
            client: "owner".into(),
            token: "s3cret".into(),
            codecs: vec![],
        },
    )
    .await;
    assert!(matches!(
        next_control(&mut good, Duration::from_secs(3)).await,
        ControlMessage::Welcome { .. }
    ));

    drop(good);
    server.stop();
}

#[tokio::test]
async fn rejects_mismatched_protocol_version() {
    let (server, port, _events) = start_host("").await;
    let mut client = connect(port).await;
    send_json(
        &mut client,
        &ControlMessage::Hello {
            version: PROTOCOL_VERSION + 1,
            client: "future".into(),
            token: String::new(),
            codecs: vec![],
        },
    )
    .await;
    match next_control(&mut client, Duration::from_secs(3)).await {
        ControlMessage::Reject { reason } => assert_eq!(reason, RejectReason::VersionMismatch),
        other => panic!("期望 Reject(VersionMismatch)，实际 {other:?}"),
    }
    server.stop();
}

#[tokio::test]
async fn frame_ack_flow_control_keeps_stream_flowing() {
    let (server, port, _events) = start_host("").await;
    let mut client = connect(port).await;

    send_json(
        &mut client,
        &ControlMessage::Hello {
            version: PROTOCOL_VERSION,
            client: "ack-test".into(),
            token: String::new(),
            codecs: vec![VideoFormat::Jpeg],
        },
    )
    .await;

    assert!(matches!(
        next_control(&mut client, Duration::from_secs(3)).await,
        ControlMessage::Welcome { .. }
    ));

    let mut prev_seq = 0u32;
    for _ in 0..4 {
        let frame = next_binary(&mut client, Duration::from_secs(5)).await;
        let header = FrameHeader::from_bytes(&frame[..FRAME_HEADER_LEN]).expect("帧头解析失败");
        assert!(header.sequence > prev_seq);
        prev_seq = header.sequence;
        send_json(
            &mut client,
            &ControlMessage::FrameAck {
                sequence: header.sequence,
            },
        )
        .await;
    }

    drop(client);
    server.stop();
}
