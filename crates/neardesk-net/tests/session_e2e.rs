//! 会话端到端测试。
//!
//! 不碰真实屏幕：被控端用 [`MockFrameSource`] 生成画面，主控端用 tokio-tungstenite
//! 直接连本地随机端口。验证握手、鉴权、推流、输入与断线重连这五条主路径。

use futures_util::{SinkExt, StreamExt};
use neardesk_capture::{
    CaptureFallbackState, DisplayInfo, FrameSource, MockAudioSource, MockFrameSource, RawFrame,
};
use neardesk_codec::{EncoderConfig, VideoCodecPreference};
use neardesk_net::{AudioSourceFactory, HostServer, SessionEvent, SessionOptions, SourceFactory};
use neardesk_protocol::{
    auth_proof, AudioFormat, AudioFrameHeader, AudioStreamInfo, ControlMessage, FileChunkHeader,
    FrameHeader, InputEvent, MouseBtn, RejectReason, VideoFormat, AUDIO_FRAME_HEADER_LEN,
    AUDIO_FRAME_MAGIC, FILE_FRAME_HEADER_LEN, FILE_FRAME_MAGIC, FRAME_HEADER_LEN, FRAME_MAGIC,
    PROTOCOL_VERSION,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn mock_options(token: &str) -> SessionOptions {
    let factory: SourceFactory =
        Arc::new(|_| Ok(Box::new(MockFrameSource::new(320, 200)) as Box<_>));
    let audio_factory: AudioSourceFactory =
        Arc::new(|| Ok(Box::new(MockAudioSource::new()) as Box<_>));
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
        enable_audio: false,
        mute_host_audio: false,
        receive_dir: std::env::temp_dir().join("neardesk_e2e_default"),
        displays: Vec::new(),
        source_factory: factory,
        audio_source_factory: audio_factory,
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

async fn send_hello(
    client: &mut Client,
    version: u16,
    client_name: &str,
    token: &str,
    codecs: Vec<VideoFormat>,
    audio: bool,
) {
    let nonce = match next_control(client, Duration::from_secs(3)).await {
        ControlMessage::Challenge { nonce } => nonce,
        other => panic!("期望 Challenge，实际 {other:?}"),
    };
    send_json(
        client,
        &ControlMessage::Hello {
            version,
            client: client_name.into(),
            proof: auth_proof(token, &nonce),
            codecs,
            audio,
        },
    )
    .await;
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

    send_hello(
        &mut client,
        PROTOCOL_VERSION,
        "integration-test",
        "",
        vec![VideoFormat::Jpeg],
        false,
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
    assert_eq!(
        &frame[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 2],
        &[0xFF, 0xD8]
    );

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
    send_json(
        &mut client,
        &ControlMessage::Input {
            event: InputEvent::Text {
                content: "你好 NearDesk".into(),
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

    // 会话事件里应当出现「已连接」与「收到文本」
    let mut saw_connected = false;
    let mut saw_text = false;
    while let Ok(event) = events.try_recv() {
        match event {
            SessionEvent::ClientConnected { .. } => saw_connected = true,
            SessionEvent::TextReceived { text } if text == "你好 NearDesk" => saw_text = true,
            _ => {}
        }
    }
    assert!(saw_connected, "缺少 ClientConnected 事件");
    assert!(saw_text, "缺少 TextReceived 事件");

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
    send_hello(
        &mut bad,
        PROTOCOL_VERSION,
        "intruder",
        "wrong",
        vec![],
        false,
    )
    .await;
    match next_control(&mut bad, Duration::from_secs(3)).await {
        ControlMessage::Reject { reason } => assert_eq!(reason, RejectReason::BadToken),
        other => panic!("期望 Reject(BadToken)，实际 {other:?}"),
    }
    drop(bad);

    // 2) 正确密码可以连上，说明上面的拒绝没有把占位标记漏掉
    let mut good = connect(port).await;
    send_hello(
        &mut good,
        PROTOCOL_VERSION,
        "owner",
        "s3cret",
        vec![],
        false,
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
async fn rejects_disallowed_web_origin() {
    let (server, port, _events) = start_host("").await;
    let url = format!("ws://127.0.0.1:{port}");
    let mut request = url.into_client_request().expect("构造握手请求失败");
    request
        .headers_mut()
        .insert("Origin", "http://evil.example".parse().unwrap());
    let result = connect_async(request).await;
    match result {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 403, "非白名单 Origin 应返回 403");
        }
        Err(other) => panic!("期望 HTTP 403，实际错误 {other:?}"),
        Ok(_) => panic!("非白名单 Origin 不应建立连接"),
    }
    server.stop();
}

#[tokio::test]
async fn rejects_mismatched_protocol_version() {
    let (server, port, _events) = start_host("").await;
    let mut client = connect(port).await;
    send_hello(
        &mut client,
        PROTOCOL_VERSION + 1,
        "future",
        "",
        vec![],
        false,
    )
    .await;
    match next_control(&mut client, Duration::from_secs(3)).await {
        ControlMessage::Reject { reason } => assert_eq!(reason, RejectReason::VersionMismatch),
        other => panic!("期望 Reject(VersionMismatch)，实际 {other:?}"),
    }
    server.stop();
}

#[tokio::test]
async fn stats_report_capture_and_encoded_fps() {
    let (server, port, _events) = start_host("").await;
    let mut client = connect(port).await;

    send_hello(
        &mut client,
        PROTOCOL_VERSION,
        "stats-test",
        "",
        vec![VideoFormat::Jpeg],
        false,
    )
    .await;

    match next_control(&mut client, Duration::from_secs(3)).await {
        ControlMessage::Welcome {
            fps,
            bitrate_kbps,
            max_width,
            ..
        } => {
            assert_eq!(fps, 20);
            assert_eq!(bitrate_kbps, 4000);
            assert_eq!(max_width, 320);
        }
        other => panic!("期望 Welcome，实际 {other:?}"),
    }

    let mut saw_stats = false;
    for _ in 0..6 {
        match next_control(&mut client, Duration::from_secs(3)).await {
            ControlMessage::Stats {
                fps, capture_fps, ..
            } => {
                // tokio interval 的首个 tick 可能早于采集线程启动，先等待有统计数据的窗口。
                if fps > 0.0 && capture_fps > 0.0 {
                    saw_stats = true;
                    break;
                }
            }
            ControlMessage::Pong { .. } | ControlMessage::CursorState { .. } => {}
            other => panic!("期望 Stats，实际 {other:?}"),
        }
    }
    assert!(saw_stats, "三个统计窗口内应收到采集和编码发送帧率");

    drop(client);
    server.stop();
}

#[tokio::test]
async fn frame_ack_flow_control_keeps_stream_flowing() {
    let (server, port, _events) = start_host("").await;
    let mut client = connect(port).await;

    send_hello(
        &mut client,
        PROTOCOL_VERSION,
        "ack-test",
        "",
        vec![VideoFormat::Jpeg],
        false,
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

#[tokio::test]
async fn streams_audio_and_honors_set_audio_toggle() {
    let mut opts = mock_options("");
    opts.enable_audio = true;
    let (tx, _rx) = mpsc::unbounded_channel();
    let server = HostServer::start(opts, tx).await.expect("启动被控端失败");
    let port = server.addr().port();

    let mut client = connect(port).await;
    send_hello(
        &mut client,
        PROTOCOL_VERSION,
        "audio-test",
        "",
        vec![VideoFormat::Jpeg],
        true,
    )
    .await;

    match next_control(&mut client, Duration::from_secs(3)).await {
        ControlMessage::Welcome { audio, .. } => {
            assert_eq!(
                audio,
                Some(AudioStreamInfo {
                    format: AudioFormat::PcmS16Le,
                    sample_rate: 48_000,
                    channels: 2,
                })
            );
        }
        other => panic!("期望 Welcome，实际 {other:?}"),
    }

    // 等待收到至少一包二进制音频帧，同时确认视频帧也能正常解码
    let mut saw_audio = false;
    let mut saw_video = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while (!saw_audio || !saw_video) && tokio::time::Instant::now() < deadline {
        let bin = next_binary(&mut client, Duration::from_secs(2)).await;
        let magic = u16::from_be_bytes([bin[0], bin[1]]);
        if magic == AUDIO_FRAME_MAGIC {
            let hdr = AudioFrameHeader::from_bytes(&bin[..AUDIO_FRAME_HEADER_LEN])
                .expect("音频帧头解析失败");
            assert_eq!(hdr.format, AudioFormat::PcmS16Le);
            assert_eq!(hdr.sample_rate, 48_000);
            assert_eq!(hdr.channels, 2);
            assert_eq!(bin.len() - AUDIO_FRAME_HEADER_LEN, 960 * 4);
            saw_audio = true;
        } else if magic == FRAME_MAGIC {
            saw_video = true;
        }
    }
    assert!(saw_audio && saw_video, "应同时收到音频帧和视频帧");

    // 暂停音频推流后，排空已在途缓冲，随后不应再收到新的音频帧
    send_json(
        &mut client,
        &ControlMessage::SetAudio {
            enabled: false,
            host_muted: None,
        },
    )
    .await;
    let drain_until = tokio::time::Instant::now() + Duration::from_millis(120);
    while tokio::time::Instant::now() < drain_until {
        let _ = tokio::time::timeout(Duration::from_millis(20), client.next()).await;
    }

    let quiet_until = tokio::time::Instant::now() + Duration::from_millis(160);
    while tokio::time::Instant::now() < quiet_until {
        if let Ok(Some(Ok(Message::Binary(bin)))) =
            tokio::time::timeout(Duration::from_millis(40), client.next()).await
        {
            let magic = u16::from_be_bytes([bin[0], bin[1]]);
            assert_ne!(
                magic, AUDIO_FRAME_MAGIC,
                "SetAudio(false) 后不应再发送音频帧"
            );
        }
    }

    // 恢复音频推流后应能继续收到音频帧
    send_json(
        &mut client,
        &ControlMessage::SetAudio {
            enabled: true,
            host_muted: None,
        },
    )
    .await;
    let mut resumed = false;
    let resume_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < resume_deadline {
        let bin = next_binary(&mut client, Duration::from_secs(2)).await;
        if u16::from_be_bytes([bin[0], bin[1]]) == AUDIO_FRAME_MAGIC {
            resumed = true;
            break;
        }
    }
    assert!(resumed, "SetAudio(true) 后应恢复音频推流");

    drop(client);
    server.stop();
}

async fn next_non_stats_control(client: &mut Client, timeout: Duration) -> ControlMessage {
    loop {
        let msg = next_control(client, timeout).await;
        if !matches!(
            msg,
            ControlMessage::Stats { .. } | ControlMessage::CursorState { .. }
        ) {
            return msg;
        }
    }
}

#[tokio::test]
async fn viewer_transfers_file_and_nested_folder_to_host() {
    let recv_dir = std::env::temp_dir().join(format!(
        "neardesk_e2e_recv_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut opts = mock_options("");
    opts.receive_dir = recv_dir.clone();

    let (tx, mut events) = mpsc::unbounded_channel();
    let server = HostServer::start(opts, tx).await.expect("启动被控端失败");
    let port = server.addr().port();

    let mut client = connect(port).await;
    send_hello(
        &mut client,
        PROTOCOL_VERSION,
        "file-viewer",
        "",
        vec![VideoFormat::Jpeg],
        false,
    )
    .await;
    assert!(matches!(
        next_non_stats_control(&mut client, Duration::from_secs(3)).await,
        ControlMessage::Welcome { .. }
    ));

    // 1) 空文件夹
    send_json(
        &mut client,
        &ControlMessage::FileOffer {
            transfer_id: 1,
            path: "bundle/empty_dir".into(),
            size: 0,
            is_dir: true,
        },
    )
    .await;
    match next_non_stats_control(&mut client, Duration::from_secs(3)).await {
        ControlMessage::FileComplete { transfer_id, .. } => assert_eq!(transfer_id, 1),
        other => panic!("期望 FileComplete(1)，实际 {other:?}"),
    }
    assert!(recv_dir.join("bundle/empty_dir").is_dir());

    // 2) 嵌套目录中的多分片文件
    let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    send_json(
        &mut client,
        &ControlMessage::FileOffer {
            transfer_id: 3,
            path: "bundle/sub/hello.bin".into(),
            size: payload.len() as u64,
            is_dir: false,
        },
    )
    .await;
    match next_non_stats_control(&mut client, Duration::from_secs(3)).await {
        ControlMessage::FileAccept { transfer_id } => assert_eq!(transfer_id, 3),
        other => panic!("期望 FileAccept(3)，实际 {other:?}"),
    }

    let split = 4096usize;
    for (offset, chunk, eof) in [
        (0u64, &payload[..split], false),
        (split as u64, &payload[split..], true),
    ] {
        let hdr = FileChunkHeader::new(3, offset, chunk.len() as u32, eof);
        let mut frame = Vec::with_capacity(FILE_FRAME_HEADER_LEN + chunk.len());
        frame.extend_from_slice(&hdr.to_bytes());
        frame.extend_from_slice(chunk);
        client.send(Message::Binary(frame)).await.unwrap();
    }

    match next_non_stats_control(&mut client, Duration::from_secs(3)).await {
        ControlMessage::FileComplete {
            transfer_id,
            saved_path,
        } => {
            assert_eq!(transfer_id, 3);
            assert_eq!(std::fs::read(&saved_path).unwrap(), payload);
        }
        other => panic!("期望 FileComplete(3)，实际 {other:?}"),
    }

    let mut saw_received = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, SessionEvent::FileReceived { transfer_id: 3, .. }) {
            saw_received = true;
        }
    }
    assert!(saw_received, "缺少 FileReceived(3) 会话事件");

    drop(client);
    server.stop();
    let _ = std::fs::remove_dir_all(&recv_dir);
}

#[tokio::test]
async fn host_transfers_file_to_viewer() {
    let (server, port, mut events) = start_host("").await;
    let mut client = connect(port).await;

    send_hello(
        &mut client,
        PROTOCOL_VERSION,
        "file-rx-viewer",
        "",
        vec![VideoFormat::Jpeg],
        false,
    )
    .await;
    assert!(matches!(
        next_non_stats_control(&mut client, Duration::from_secs(3)).await,
        ControlMessage::Welcome { .. }
    ));

    // 等待服务端完成连接登记，确保 outbox 已就绪
    let mut connected = false;
    for _ in 0..20 {
        while let Ok(ev) = events.try_recv() {
            if matches!(ev, SessionEvent::ClientConnected { .. }) {
                connected = true;
            }
        }
        if connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(connected);

    let data = b"hello from host".to_vec();
    server
        .send_control(ControlMessage::FileOffer {
            transfer_id: 2,
            path: "from_host/note.txt".into(),
            size: data.len() as u64,
            is_dir: false,
        })
        .await
        .unwrap();

    match next_non_stats_control(&mut client, Duration::from_secs(3)).await {
        ControlMessage::FileOffer {
            transfer_id,
            path,
            size,
            is_dir,
        } => {
            assert_eq!(transfer_id, 2);
            assert_eq!(path, "from_host/note.txt");
            assert_eq!(size, data.len() as u64);
            assert!(!is_dir);
        }
        other => panic!("期望 FileOffer(2)，实际 {other:?}"),
    }

    send_json(&mut client, &ControlMessage::FileAccept { transfer_id: 2 }).await;
    server
        .send_file_chunk(2, 0, true, data.clone())
        .await
        .unwrap();

    let mut received_payload = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let bin = next_binary(&mut client, Duration::from_secs(2)).await;
        if u16::from_be_bytes([bin[0], bin[1]]) == FILE_FRAME_MAGIC {
            let hdr = FileChunkHeader::from_bytes(&bin[..FILE_FRAME_HEADER_LEN]).unwrap();
            assert_eq!(hdr.transfer_id, 2);
            assert!(hdr.is_eof());
            received_payload = Some(bin[FILE_FRAME_HEADER_LEN..].to_vec());
            break;
        }
    }
    assert_eq!(received_payload.as_deref(), Some(data.as_slice()));

    drop(client);
    server.stop();
}

struct UacSimSource {
    info: DisplayInfo,
    started: std::time::Instant,
    state: CaptureFallbackState,
    tick: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl FrameSource for UacSimSource {
    fn display(&self) -> &DisplayInfo {
        &self.info
    }

    fn next_frame(&mut self) -> anyhow::Result<RawFrame> {
        let step = self.tick.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pts = self.started.elapsed().as_millis() as u64;
        // 前 4 帧模拟正在打开 UAC 时连接（采集被安全桌面拒绝），随后恢复实时画面。
        if step < 4 {
            std::thread::sleep(Duration::from_millis(25));
            Ok(self
                .state
                .on_capture_unavailable(self.info.width, self.info.height, pts))
        } else {
            let mut rgba = vec![0u8; (self.info.width * self.info.height * 4) as usize];
            let v = ((step * 17) % 255) as u8;
            for px in rgba.chunks_exact_mut(4) {
                px[0] = v;
                px[1] = 200;
                px[2] = 90;
                px[3] = 255;
            }
            Ok(self
                .state
                .on_polling_frame(self.info.width, self.info.height, rgba, pts))
        }
    }
}

#[tokio::test]
async fn secure_desktop_hold_keeps_session_alive_and_recovers() {
    let tick = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let factory: SourceFactory = Arc::new(move |_| {
        Ok(Box::new(UacSimSource {
            info: DisplayInfo {
                id: 1,
                name: "UAC Display".into(),
                x: 0,
                y: 0,
                width: 320,
                height: 200,
                scale_factor: 1.0,
                is_primary: true,
            },
            started: std::time::Instant::now(),
            state: CaptureFallbackState::new(320),
            tick: tick.clone(),
        }) as Box<_>)
    });
    let mut opts = mock_options("");
    opts.source_factory = factory;

    let (tx, _rx) = mpsc::unbounded_channel();
    let server = HostServer::start(opts, tx).await.unwrap();
    let port = server.addr().port();

    let mut client = connect(port).await;
    send_hello(
        &mut client,
        PROTOCOL_VERSION,
        "uac-viewer",
        "",
        vec![VideoFormat::Jpeg],
        false,
    )
    .await;

    assert!(matches!(
        next_non_stats_control(&mut client, Duration::from_secs(3)).await,
        ControlMessage::Welcome { .. }
    ));

    // 在安全桌面占位 + 恢复阶段，应至少收到占位首帧以及恢复后的后续画面帧，且不触发断连。
    let mut received_sequences = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline && received_sequences.len() < 3 {
        let bin = next_binary(&mut client, Duration::from_secs(2)).await;
        if u16::from_be_bytes([bin[0], bin[1]]) == FRAME_MAGIC {
            let hdr = FrameHeader::from_bytes(&bin[..FRAME_HEADER_LEN]).unwrap();
            received_sequences.push(hdr.sequence);
        }
    }
    assert!(
        received_sequences.len() >= 3,
        "预期至少收到 3 帧恢复视频流，实际 {:?}",
        received_sequences
    );

    drop(client);
    server.stop();
}

#[tokio::test]
async fn host_disconnect_client_kicks_viewer_and_keeps_server_running() {
    let (server, port, mut events) = start_host("").await;
    let mut client = connect(port).await;

    send_hello(
        &mut client,
        PROTOCOL_VERSION,
        "kick-test",
        "",
        vec![VideoFormat::Jpeg],
        false,
    )
    .await;

    assert!(matches!(
        next_non_stats_control(&mut client, Duration::from_secs(3)).await,
        ControlMessage::Welcome { .. }
    ));

    // 由被控端主动断开当前主控端，主控端应收到 Bye 且被控服务继续监听。
    assert!(server.disconnect_client());

    let bye = next_non_stats_control(&mut client, Duration::from_secs(3)).await;
    assert!(
        matches!(bye, ControlMessage::Bye { ref reason } if reason.contains("被控端")),
        "主控端应收到被控端主动断开的 Bye，实际 {bye:?}"
    );
    drop(client);

    let mut saw_disconnected = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await
        {
            if matches!(ev, SessionEvent::ClientDisconnected { .. }) {
                saw_disconnected = true;
                break;
            }
        }
    }
    assert!(saw_disconnected, "预期收到 ClientDisconnected 事件");

    let mut client2 = connect(port).await;
    send_hello(
        &mut client2,
        PROTOCOL_VERSION,
        "reconnect-after-kick",
        "",
        vec![VideoFormat::Jpeg],
        false,
    )
    .await;
    assert!(matches!(
        next_non_stats_control(&mut client2, Duration::from_secs(3)).await,
        ControlMessage::Welcome { .. }
    ));

    drop(client2);
    server.stop();
}
