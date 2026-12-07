use anyhow::Result;
use neardesk_protocol::{PeerInfo, DISCOVERY_MAGIC, DISCOVERY_PORT};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::UdpSocket;

#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub addr: SocketAddr,
    pub info: PeerInfo,
}

/// 扫描局域网内在线的 NearDesk 被控端
pub async fn scan_peers(timeout: Duration) -> Result<Vec<DiscoveredPeer>> {
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    sock.set_broadcast(true)?;
    sock.send_to(DISCOVERY_MAGIC, format!("255.255.255.255:{}", DISCOVERY_PORT))
        .await?;

    let mut peers = Vec::new();
    let mut buf = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + timeout;

    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await {
            Ok(Ok((len, addr))) => {
                if let Ok(info) = bincode::deserialize::<PeerInfo>(&buf[..len]) {
                    peers.push(DiscoveredPeer { addr, info });
                }
            }
            _ => break,
        }
    }
    Ok(peers)
}
