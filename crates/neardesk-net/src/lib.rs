//! 局域网层：设备发现 + 控制/视频会话。

mod discovery;
mod session;
mod transfer;

pub use discovery::{scan_peers, spawn_responder, DiscoveredPeer, DiscoveryResponder};
pub use session::{
    advertise, default_audio_source_factory, default_source_factory, AudioSourceFactory,
    HostServer, SessionEvent, SessionOptions, SourceFactory, StreamStats,
};
pub use transfer::{
    default_download_dir, sanitize_relative_path, unique_file_path, ChunkOutcome, FileReceiver,
    OfferOutcome,
};

use std::net::UdpSocket;

/// 本机在局域网中的 IPv4 地址（取默认路由出口地址）。
///
/// 用「连一个远端地址但不发包」的技巧拿到出口网卡的地址，不需要额外依赖。
pub fn local_ipv4_addresses() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        // UDP connect 不发包，只用于让内核选出默认出口网卡。
        if socket.connect("1.1.1.1:80").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                if !addr.ip().is_loopback() {
                    out.push(addr.ip().to_string());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_ipv4_addresses_are_parseable() {
        for ip in local_ipv4_addresses() {
            assert!(ip.parse::<std::net::Ipv4Addr>().is_ok(), "非法地址：{ip}");
        }
    }
}
