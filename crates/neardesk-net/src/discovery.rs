//! 局域网设备发现。
//!
//! 被控端在 [`DISCOVERY_PORT`] 上监听 UDP 广播，收到发现请求就单播回自己的
//! [`PeerInfo`]；主控端广播一次请求并在超时窗口内收集所有应答。
//!
//! 除了网段广播地址，还会往 `127.0.0.1` 发一份，这样同一台机器上开两个实例
//! 也能互相发现，方便本机自测。

use anyhow::{Context, Result};
use neardesk_protocol::{
    decode_discovery_reply, encode_discovery_reply, is_discovery_request, PeerInfo, DISCOVERY_PORT,
    DISCOVERY_MAX_DATAGRAM,
};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

/// 扫描到的一台设备。
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredPeer {
    /// 对端控制端口所在地址（IP 取自应答报文的来源地址）。
    pub addr: SocketAddr,
    pub info: PeerInfo,
}

/// 常驻的发现应答器。被控端启动时创建，`Drop` 时停止。
pub struct DiscoveryResponder {
    port: u16,
    shutdown: Arc<tokio::sync::Notify>,
    task: Option<JoinHandle<()>>,
}

impl DiscoveryResponder {
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn stop(&mut self) {
        self.shutdown.notify_waiters();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for DiscoveryResponder {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// 启动发现应答器。`peer` 是共享的自身信息，调用方可以在启停被控服务时更新它。
pub async fn spawn_responder(
    peer: Arc<RwLock<PeerInfo>>,
    port: u16,
) -> Result<DiscoveryResponder> {
    let socket = UdpSocket::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("无法监听发现端口 UDP {port}"))?;

    let shutdown = Arc::new(tokio::sync::Notify::new());
    let shutdown_for_task = shutdown.clone();
    let task = tokio::spawn(async move {
        let mut buf = [0u8; 512];
        loop {
            let received = tokio::select! {
                _ = shutdown_for_task.notified() => break,
                received = socket.recv_from(&mut buf) => received,
            };
            match received {
                Ok((len, addr)) => {
                    if !is_discovery_request(&buf[..len]) {
                        continue;
                    }
                    let reply = {
                        let guard = match peer.read() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        encode_discovery_reply(&guard).ok()
                    };
                    if let Some(payload) = reply {
                        if payload.len() > DISCOVERY_MAX_DATAGRAM {
                            tracing::warn!(len = payload.len(), "发现回包过大，已跳过");
                            continue;
                        }
                        if let Err(err) = socket.send_to(&payload, addr).await {
                            tracing::debug!(error = %err, %addr, "回送发现应答失败");
                        }
                    }
                }
                Err(err) => {
                    tracing::debug!(error = %err, "发现端口收包失败");
                }
            }
        }
    });

    Ok(DiscoveryResponder {
        port,
        shutdown,
        task: Some(task),
    })
}

/// 广播扫描，返回去重后的设备列表（同一设备只保留第一次应答）。
pub async fn scan_peers(timeout: Duration) -> Result<Vec<DiscoveredPeer>> {
    scan_peers_on(DISCOVERY_PORT, timeout).await
}

async fn scan_peers_on(port: u16, timeout: Duration) -> Result<Vec<DiscoveredPeer>> {
    let socket = UdpSocket::bind(("0.0.0.0", 0))
        .await
        .context("无法创建发现广播套接字")?;
    socket.set_broadcast(true).context("无法开启广播发送")?;

    let deadline = Instant::now() + timeout;
    let broadcast: SocketAddr = format!("255.255.255.255:{port}").parse()?;
    let loopback: SocketAddr = format!("127.0.0.1:{port}").parse()?;

    // 广播连发三波，避开 UDP 丢包与设备刚唤醒的情况。
    for _ in 0..3 {
        if socket
            .send_to(neardesk_protocol::DISCOVERY_MAGIC, broadcast)
            .await
            .is_err()
        {
            // 某些受限网络禁止全局广播，退回只发本机地址。
            tracing::debug!("广播发送失败，仅尝试本机回环");
        }
        let _ = socket
            .send_to(neardesk_protocol::DISCOVERY_MAGIC, loopback)
            .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    let mut found: BTreeMap<String, DiscoveredPeer> = BTreeMap::new();
    let mut buf = [0u8; 2048];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, addr))) => {
                match decode_discovery_reply(&buf[..len]) {
                    Ok(info) => {
                        let control_addr = SocketAddr::new(addr.ip(), info.control_port);
                        found.entry(control_addr.to_string()).or_insert(DiscoveredPeer {
                            addr: control_addr,
                            info,
                        });
                    }
                    Err(err) => tracing::debug!(error = %err, %addr, "忽略非 NearDesk 应答"),
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "发现收包失败");
                break;
            }
            Err(_) => break,
        }
    }

    Ok(found.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use neardesk_protocol::PROTOCOL_VERSION;

    #[tokio::test]
    async fn responder_replies_to_scan() {
        let peer = Arc::new(RwLock::new(PeerInfo {
            name: "unit-test".into(),
            os: "macos".into(),
            version: "0.1.0".into(),
            control_port: 9527,
            screen: None,
            serving: true,
            requires_token: false,
        }));

        // 用高位端口，避免和本机真实的 NearDesk 抢 9528。
        let port = 29528;
        let responder = match spawn_responder(peer, port).await {
            Ok(responder) => responder,
            Err(err) => {
                eprintln!("跳过发现测试：{err}");
                return;
            }
        };

        let found = scan_peers_on(port, Duration::from_millis(800)).await.unwrap();
        responder_stop(responder);

        // 广播可能被系统裁掉，但回环那一份一定能收到。
        assert!(
            found.iter().any(|p| p.info.name == "unit-test"),
            "应当发现本机回环上的应答，实际：{found:?}"
        );
        for peer in &found {
            assert_eq!(peer.info.control_port, 9527);
        }
        let _ = PROTOCOL_VERSION;
    }

    fn responder_stop(mut responder: DiscoveryResponder) {
        responder.stop();
        drop(responder);
    }
}
