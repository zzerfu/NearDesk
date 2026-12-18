//! 局域网设备发现。
//!
//! - 被控端在 [`DISCOVERY_PORT`] 上监听 UDP 请求并回传 [`PeerInfo`]。
//! - 主控端枚举本机所有物理 IPv4 网卡，为每张网卡绑定独立 UDP 套接字发送子网定向广播
//!   与全局广播，避免多网卡或代理 TUN 虚拟网卡劫持默认路由。
//! - 收包后按 `instance_id` 去重合并同一台设备，并按「同子网物理网段 > 私网段 > 虚拟网段」
//!   自动优选主连接地址，避免 Windows 多适配器（WSL2 / Hyper-V / 双网卡）出现重复条目或选错 IP。

use anyhow::{Context, Result};
use if_addrs::{get_if_addrs, IfAddr};
use neardesk_protocol::{
    decode_discovery_reply, encode_discovery_reply, is_discovery_request, PeerInfo,
    DISCOVERY_MAX_DATAGRAM, DISCOVERY_PORT,
};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

const DISCOVERY_CANDIDATE_CAPACITY: usize = 256;

/// 扫描到的一台设备（已按设备身份去重并优选主地址）。
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredPeer {
    /// 优选后的对端控制端口地址（IP 取自应答报文来源）。
    pub addr: SocketAddr,
    /// 同一台设备在其它网卡上的备用地址（按优先级降序）。
    pub alt_addrs: Vec<SocketAddr>,
    pub info: PeerInfo,
}

/// 本机可用的物理 IPv4 接口信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicSubnet {
    pub ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub broadcast: Option<Ipv4Addr>,
    /// 系统接口索引，用于把 Socket 真正绑定到指定网卡。
    pub index: Option<u32>,
}

impl NicSubnet {
    pub fn contains(self, target: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        mask != 0 && (u32::from(self.ip) & mask) == (u32::from(target) & mask)
    }

    pub fn directed_broadcast(self) -> Option<Ipv4Addr> {
        let mask = u32::from(self.netmask);
        // 排除 /32 与 /31 点对点接口
        if mask == 0 || mask >= 0xffff_fffe {
            return None;
        }
        Some(
            self.broadcast
                .unwrap_or_else(|| Ipv4Addr::from(u32::from(self.ip) | !mask)),
        )
    }
}

fn bind_socket_to_interface(socket: &UdpSocket, nic: &NicSubnet) -> std::io::Result<()> {
    let Some(index) = nic.index else {
        return Ok(());
    };

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{setsockopt, IPPROTO_IP, IP_UNICAST_IF};

        let interface_index = index.to_be();
        let result = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                IPPROTO_IP,
                IP_UNICAST_IF,
                (&interface_index as *const u32).cast(),
                std::mem::size_of::<u32>() as i32,
            )
        };
        return if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        };
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos"
    ))]
    {
        let index = std::num::NonZeroU32::new(index).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "网卡索引不能为 0")
        })?;
        socket2::SockRef::from(socket).bind_device_by_index_v4(Some(index))
    }

    #[cfg(not(any(
        windows,
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos"
    )))]
    {
        Ok(())
    }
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
pub async fn spawn_responder(peer: Arc<RwLock<PeerInfo>>, port: u16) -> Result<DiscoveryResponder> {
    let socket = UdpSocket::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("无法监听发现端口 UDP {port}"))?;
    let bound_port = socket.local_addr()?.port();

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
        port: bound_port,
        shutdown,
        task: Some(task),
    })
}

/// 扫描局域网设备（不过滤特定 `instance_id`）。
pub async fn scan_peers(timeout: Duration) -> Result<Vec<DiscoveredPeer>> {
    scan_peers_on(DISCOVERY_PORT, timeout, None).await
}

/// 扫描局域网设备，并自动过滤与 `self_instance_id` 相同的本机回包。
pub async fn scan_peers_excluding(
    timeout: Duration,
    self_instance_id: Option<&str>,
) -> Result<Vec<DiscoveredPeer>> {
    scan_peers_on(DISCOVERY_PORT, timeout, self_instance_id).await
}

async fn scan_peers_on(
    port: u16,
    timeout: Duration,
    self_instance_id: Option<&str>,
) -> Result<Vec<DiscoveredPeer>> {
    let nics = usable_physical_nics();
    let mut sockets: Vec<(UdpSocket, Vec<SocketAddr>)> = Vec::new();

    // 为每张物理 IPv4 网卡绑定独立 Socket，保证探测包从每张物理适配器真实发出。
    for nic in &nics {
        let Ok(sock) = UdpSocket::bind((nic.ip, 0)).await else {
            continue;
        };
        let _ = sock.set_broadcast(true);
        if let Err(err) = bind_socket_to_interface(&sock, nic) {
            tracing::debug!(
                error = %err,
                ip = %nic.ip,
                interface_index = ?nic.index,
                "无法绑定发现网卡，退回按本机 IP 路由"
            );
        }
        let mut targets = Vec::with_capacity(2);
        if let Some(bcast) = nic.directed_broadcast() {
            targets.push(SocketAddr::new(IpAddr::V4(bcast), port));
        }
        let limited = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port);
        if !targets.contains(&limited) {
            targets.push(limited);
        }
        sockets.push((sock, targets));
    }

    // 兜底 Socket：处理无物理网卡活跃场景，以及本机回环自测（仅在未指定本机 instance_id 时发 127.0.0.1）。
    if let Ok(fallback) = UdpSocket::bind(("0.0.0.0", 0)).await {
        let _ = fallback.set_broadcast(true);
        let mut targets = Vec::new();
        if sockets.is_empty() {
            targets.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port));
        }
        if self_instance_id.is_none() {
            targets.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
        }
        if !targets.is_empty() {
            sockets.push((fallback, targets));
        }
    }

    if sockets.is_empty() {
        anyhow::bail!("无法创建任何局域网发现套接字");
    }

    let (tx, mut rx) =
        tokio::sync::mpsc::channel::<(SocketAddr, PeerInfo)>(DISCOVERY_CANDIDATE_CAPACITY);
    let mut recv_tasks = Vec::with_capacity(sockets.len());

    // 探测包分散在扫描窗口内发送，避开 Wi-Fi DTIM 省电休眠窗口。
    let wave_delays = [
        Duration::ZERO,
        timeout.min(Duration::from_millis(660)) / 3,
        (timeout.min(Duration::from_millis(750)) * 2) / 3,
    ];

    for (sock, targets) in sockets {
        let tx = tx.clone();
        recv_tasks.push(tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let started = Instant::now();
            let mut next_wave = 0usize;

            loop {
                if next_wave < wave_delays.len() {
                    let due = started + wave_delays[next_wave];
                    if Instant::now() >= due {
                        for &target in &targets {
                            let _ = sock
                                .send_to(neardesk_protocol::DISCOVERY_MAGIC, target)
                                .await;
                        }
                        next_wave += 1;
                        continue;
                    }
                    let wait = due.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(wait, sock.recv_from(&mut buf)).await {
                        Ok(Ok((len, addr))) => {
                            if let Ok(info) = decode_discovery_reply(&buf[..len]) {
                                let _ = tx.try_send((addr, info));
                            }
                        }
                        Ok(Err(_)) => break,
                        Err(_) => continue,
                    }
                } else {
                    match sock.recv_from(&mut buf).await {
                        Ok((len, addr)) => {
                            if let Ok(info) = decode_discovery_reply(&buf[..len]) {
                                let _ = tx.try_send((addr, info));
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }));
    }
    drop(tx);

    let deadline = Instant::now() + timeout;
    let mut merged: BTreeMap<String, DiscoveredPeer> = BTreeMap::new();

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some((src_addr, info))) => {
                if let Some(my_id) = self_instance_id {
                    if !my_id.is_empty() && info.instance_id == my_id {
                        continue;
                    }
                    if src_addr.ip().is_loopback() {
                        continue;
                    }
                }
                let control_addr = SocketAddr::new(src_addr.ip(), info.control_port);
                merge_peer(&mut merged, control_addr, info, &nics);
            }
            Ok(None) | Err(_) => break,
        }
    }

    for task in recv_tasks {
        task.abort();
    }

    Ok(merged.into_values().collect())
}

fn peer_dedup_key(info: &PeerInfo) -> String {
    if !info.instance_id.trim().is_empty() {
        format!("id:{}", info.instance_id.trim())
    } else {
        format!(
            "legacy:{}:{}:{}",
            info.name.to_lowercase(),
            info.os.to_lowercase(),
            info.control_port
        )
    }
}

fn merge_peer(
    merged: &mut BTreeMap<String, DiscoveredPeer>,
    candidate_addr: SocketAddr,
    info: PeerInfo,
    local_nics: &[NicSubnet],
) {
    let key = peer_dedup_key(&info);
    match merged.get_mut(&key) {
        None => {
            merged.insert(
                key,
                DiscoveredPeer {
                    addr: candidate_addr,
                    alt_addrs: Vec::new(),
                    info,
                },
            );
        }
        Some(existing) => {
            // 若后续回包携带更完整的服务状态，更新元信息。
            existing.info = info;

            if existing.addr == candidate_addr || existing.alt_addrs.contains(&candidate_addr) {
                return;
            }

            let current_score = addr_priority(existing.addr.ip(), local_nics);
            let candidate_score = addr_priority(candidate_addr.ip(), local_nics);

            if candidate_score > current_score {
                let demoted = existing.addr;
                existing.addr = candidate_addr;
                existing.alt_addrs.push(demoted);
            } else {
                existing.alt_addrs.push(candidate_addr);
            }

            existing.alt_addrs.sort_by(|a, b| {
                addr_priority(b.ip(), local_nics).cmp(&addr_priority(a.ip(), local_nics))
            });
        }
    }
}

/// 评估候选 IP 的局域网直连优先级（分数越高越优先）。
pub fn addr_priority(ip: IpAddr, local_nics: &[NicSubnet]) -> u32 {
    let IpAddr::V4(v4) = ip else {
        return 1;
    };
    if v4.is_loopback() || v4.is_unspecified() {
        return 0;
    }
    if v4.is_link_local() || is_tun_range(v4) {
        return 10;
    }

    let octets = v4.octets();
    let base = match octets {
        // 标准家用/办公局域网段
        [192, 168, _, _] => 80,
        // 企业内网 / 热点段
        [10, _, _, _] => 60,
        // 172.16.0.0/12 常被 Windows WSL2 / Hyper-V / Docker 默认虚拟交换机占用
        [172, b, _, _] if (16..=31).contains(&b) => 40,
        _ => 50,
    };

    // 与本机某张物理网卡处于同一子网时给予决定性加分
    let same_subnet_bonus = if local_nics.iter().any(|nic| nic.contains(v4)) {
        100
    } else {
        0
    };

    base + same_subnet_bonus
}

fn is_tun_range(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    // 198.18.0.0/15（Clash / Surge 等代理软件常用 Fake-IP / TUN 网段）
    a == 198 && (b & 0xfe) == 18
}

fn is_virtual_interface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "vethernet",
        "wsl",
        "hyper-v",
        "docker",
        "br-",
        "virbr",
        "vmnet",
        "vboxnet",
        "utun",
        "tun",
        "tap",
        "tailscale",
        "zerotier",
        "wireguard",
        "loopback",
        "npcap",
        // Android 蜂窝移动网络、CLAT/464XLAT、IPsec 与虚拟回环接口，仅保留 Wi-Fi / 以太网 / 热点。
        "rmnet",
        "ccmni",
        "clat",
        "pdp",
        "epdg",
        "dummy",
        "ipsec",
        "sit",
    ];
    PATTERNS.iter().any(|pat| lower.contains(pat))
}

/// 枚举本机可用于局域网直连的物理 IPv4 接口。
pub fn usable_physical_nics() -> Vec<NicSubnet> {
    let Ok(ifaces) = get_if_addrs() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for iface in ifaces {
        if iface.is_loopback() || is_virtual_interface_name(&iface.name) {
            continue;
        }
        let IfAddr::V4(v4) = iface.addr else {
            continue;
        };
        if v4.ip.is_loopback()
            || v4.ip.is_unspecified()
            || v4.ip.is_link_local()
            || is_tun_range(v4.ip)
        {
            continue;
        }
        let subnet = NicSubnet {
            ip: v4.ip,
            netmask: v4.netmask,
            broadcast: v4.broadcast,
            index: iface.index,
        };
        if !out.contains(&subnet) {
            out.push(subnet);
        }
    }

    out.sort_by(|a, b| {
        addr_priority(IpAddr::V4(b.ip), &[]).cmp(&addr_priority(IpAddr::V4(a.ip), &[]))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_info(name: &str, instance_id: &str) -> PeerInfo {
        PeerInfo {
            name: name.into(),
            os: "windows".into(),
            version: "0.1.5".into(),
            control_port: 9527,
            screen: None,
            serving: true,
            requires_token: false,
            instance_id: instance_id.into(),
        }
    }

    #[test]
    fn deduplicates_same_instance_and_prefers_same_subnet_lan_ip() {
        let local_nics = vec![NicSubnet {
            ip: Ipv4Addr::new(192, 168, 1, 15),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: Some(Ipv4Addr::new(192, 168, 1, 255)),
            index: None,
        }];

        let mut merged = BTreeMap::new();
        let wsl_addr: SocketAddr = "172.24.112.1:9527".parse().unwrap();
        let lan_addr: SocketAddr = "192.168.1.20:9527".parse().unwrap();
        let apipa_addr: SocketAddr = "169.254.10.2:9527".parse().unwrap();

        // 模拟 WSL2 虚拟网卡先回包，真实局域网网卡后回包
        merge_peer(
            &mut merged,
            wsl_addr,
            sample_info("Win-PC", "inst-abc"),
            &local_nics,
        );
        merge_peer(
            &mut merged,
            lan_addr,
            sample_info("Win-PC", "inst-abc"),
            &local_nics,
        );
        merge_peer(
            &mut merged,
            apipa_addr,
            sample_info("Win-PC", "inst-abc"),
            &local_nics,
        );

        assert_eq!(merged.len(), 1, "同一 instance_id 必须合并为一个条目");
        let peer = merged.values().next().unwrap();
        assert_eq!(peer.addr, lan_addr, "同子网真实局域网 IP 必须胜出");
        assert_eq!(peer.alt_addrs, vec![wsl_addr, apipa_addr]);
    }

    #[test]
    fn filters_virtual_interface_names() {
        assert!(is_virtual_interface_name("vEthernet (WSL)"));
        assert!(is_virtual_interface_name("vEthernet (Default Switch)"));
        assert!(is_virtual_interface_name("utun4"));
        assert!(is_virtual_interface_name("Tailscale"));
        assert!(is_virtual_interface_name("rmnet_data0"));
        assert!(is_virtual_interface_name("v4-rmnet_data1"));
        assert!(is_virtual_interface_name("ccmni0"));
        assert!(is_virtual_interface_name("dummy0"));
        assert!(!is_virtual_interface_name("WLAN"));
        assert!(!is_virtual_interface_name("wlan0"));
        assert!(!is_virtual_interface_name("以太网"));
        assert!(!is_virtual_interface_name("en0"));
    }

    #[tokio::test]
    async fn responder_replies_and_excludes_self_instance() {
        let peer = Arc::new(RwLock::new(sample_info("unit-test", "self-uuid-001")));

        let responder = spawn_responder(peer, 0).await.unwrap();
        let port = responder.port();

        // 不排除自身时可以扫到
        let found = scan_peers_on(port, Duration::from_millis(600), None)
            .await
            .unwrap();
        assert!(found.iter().any(|p| p.info.instance_id == "self-uuid-001"));

        // 传入自身 instance_id 时自动过滤
        let filtered = scan_peers_on(port, Duration::from_millis(300), Some("self-uuid-001"))
            .await
            .unwrap();
        assert!(!filtered
            .iter()
            .any(|p| p.info.instance_id == "self-uuid-001"));

        responder_stop(responder);
    }

    fn responder_stop(mut responder: DiscoveryResponder) {
        responder.stop();
        drop(responder);
    }
}
