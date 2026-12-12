//! Host-side multi-relay presence daemon (`HostRelayAgent`).
//!
//! Runs alongside the host's `MuxUdpSocket`:
//! * Concurrently registers and sends 20s heartbeats to all enabled `nya-relay` nodes
//!   (falling back to a persistent TCP signaling/relay connection per node if UDP is blocked).
//! * Publishes optional zero-knowledge `ChaCha20-Poly1305` encrypted `DiscoveryCard`s when
//!   `discovery_key` is configured.
//! * Answers `PunchNotify` (deduplicated across multi-relays by `req_id`) with bidirectional
//!   `PunchProbe` / `PunchAck` bursts on the exact same `MuxUdpSocket`.
//! * Registers incoming `RelayIncoming` sessions (UDP `0x1A` or TCP `NYARLY1`) with their
//!   `relay_cap_kbps` ceiling for `abr.rs`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nya_relay_proto::{
    decode_relay_data, encode_direct_frame, encode_signal_msg, encode_signal_msg_with, is_lan_ip,
    is_relay_data_packet, is_signal_packet, parse_wire_frame, random_nonce, sign_registration,
    unix_now_secs, verify_and_decode_auth, DirectFrame, DiscoveryCard, DiscoveryCrypto, NatHint,
    RelayNodeConfig, RelayNodeStatus, RelayTransport, SignalMsg, WireFrame, DEFAULT_RELAY_PORT,
    HEARTBEAT_INTERVAL_SECS, MAX_LAN_ADDRS, TCP_SIGNAL_PREAMBLE,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

use crate::endpoint::resolve_prefer_ipv4;
use crate::identity::Identity;
use crate::mux::{canonical_addr, MuxUdpSocket};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRelaySettings {
    pub relays: Vec<RelayNodeConfig>,
    pub discovery_key: String,
    pub server_name: String,
    /// `"windows"` | `"macos"`
    pub platform: String,
    pub listen_port: u16,
    /// Host-to-relay transport mode (`Auto` / `Udp` / `Tcp`).
    pub transport: RelayTransport,
}

/// Active TCP connection to a `nya-relay` node (`NYARLY1\0` framed).
pub(crate) struct RelayTcpConn {
    pub tx: mpsc::UnboundedSender<Vec<u8>>,
    pub queued: Arc<AtomicUsize>,
    pub sig_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    pub last_io_unix: Arc<AtomicU64>,
    pub closed: Arc<AtomicBool>,
    writer_task: tokio::task::JoinHandle<()>,
    reader_task: tokio::task::JoinHandle<()>,
}

impl Drop for RelayTcpConn {
    fn drop(&mut self) {
        self.writer_task.abort();
        self.reader_task.abort();
    }
}

impl RelayTcpConn {
    pub async fn connect(relay_addr: SocketAddr, mux: Arc<MuxUdpSocket>) -> anyhow::Result<Self> {
        let tcp = tokio::time::timeout(Duration::from_secs(4), TcpStream::connect(relay_addr))
            .await
            .map_err(|_| anyhow::anyhow!("TCP 连接中继 {relay_addr} 超时"))??;
        let _ = tcp.set_nodelay(true);
        let (r_raw, mut w) = tcp.into_split();
        w.write_all(&TCP_SIGNAL_PREAMBLE).await?;

        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let queued = Arc::new(AtomicUsize::new(0));
        let queued_w = queued.clone();
        let last_io_unix = Arc::new(AtomicU64::new(unix_now_secs()));
        let closed = Arc::new(AtomicBool::new(false));
        let last_io_w = last_io_unix.clone();
        let closed_w = closed.clone();

        let writer_task = tokio::spawn(async move {
            let mut w = BufWriter::with_capacity(64 * 1024, w);
            while let Some(frame) = rx.recv().await {
                let mut batch = vec![frame];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                let mut ok = true;
                for f in &batch {
                    queued_w.fetch_sub(f.len(), Ordering::Relaxed);
                    if f.len() > u16::MAX as usize {
                        continue;
                    }
                    if w.write_all(&(f.len() as u16).to_be_bytes()).await.is_err()
                        || w.write_all(f).await.is_err()
                    {
                        ok = false;
                        break;
                    }
                }
                if !ok || w.flush().await.is_err() {
                    break;
                }
                last_io_w.store(unix_now_secs(), Ordering::Relaxed);
            }
            closed_w.store(true, Ordering::Relaxed);
            let _ = w.shutdown().await;
        });

        let (sig_tx, sig_rx) = mpsc::unbounded_channel();
        let last_io_r = last_io_unix.clone();
        let closed_r = closed.clone();
        let reader_task = tokio::spawn(async move {
            let mut r = BufReader::with_capacity(64 * 1024, r_raw);
            let mut len_buf = [0u8; 2];
            while r.read_exact(&mut len_buf).await.is_ok() {
                let flen = u16::from_be_bytes(len_buf) as usize;
                if flen == 0 {
                    continue;
                }
                let mut frame = vec![0u8; flen];
                if r.read_exact(&mut frame).await.is_err() {
                    break;
                }
                last_io_r.store(unix_now_secs(), Ordering::Relaxed);
                if is_relay_data_packet(&frame) {
                    if let Some((sid, quic_pkt)) = decode_relay_data(&frame) {
                        mux.feed_tcp_relay_packet(sid, quic_pkt.to_vec());
                    }
                } else if is_signal_packet(&frame) {
                    if sig_tx.send(frame).is_err() {
                        break;
                    }
                }
            }
            closed_r.store(true, Ordering::Relaxed);
        });

        Ok(Self {
            tx,
            queued,
            sig_rx,
            last_io_unix,
            closed,
            writer_task,
            reader_task,
        })
    }

    pub fn send_control(&self, frame: Vec<u8>) -> bool {
        self.queued.fetch_add(frame.len(), Ordering::Relaxed);
        self.tx.send(frame).is_ok()
    }
}

/// True if `v4` is a genuine RFC 1918 private LAN address (`10/8`, `172.16/12`, `192.168/16`),
/// excluding CGNAT/Tailscale (`100.64/10`), Clash Fake-IP (`198.18/15`), Radmin/Hamachi (`25/8`, `26/8`),
/// loopback, and link-local.
pub fn is_physical_lan_ipv4(v4: Ipv4Addr) -> bool {
    v4.is_private() && !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified()
}

/// True if `v6` is a public routable Global Unicast IPv6 address (`2000::/3`), excluding
/// loopback, link-local, ULA (`fc00::/7`), IPv4-mapped, Teredo (`2001::/32`), 6to4 (`2002::/16`),
/// benchmarking (`2001:2::/48`), and documentation ranges (`2001:db8::/32`, `3fff::/20`).
pub fn is_global_unicast_ipv6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || v6.to_ipv4_mapped().is_some()
    {
        return false;
    }
    let s = v6.segments();
    if (s[0] & 0xe000) != 0x2000 {
        return false;
    }
    if s[0] == 0x2001 && (s[1] == 0x0000 || s[1] == 0x0db8 || (s[1] == 0x0002 && s[2] == 0)) {
        return false;
    }
    if s[0] == 0x2002 {
        return false;
    }
    if s[0] == 0x3fff && (s[1] & 0xf000) == 0 {
        return false;
    }
    true
}

/// Extract a genuine public routable IPv4 address (excluding RFC 1918, loopback, link-local,
/// CGNAT `100.64/10`, and RFC 2544 `198.18/15`), used for reliable multi-relay NAT symmetry comparison.
pub fn public_unicast_ipv4(ip: IpAddr) -> Option<Ipv4Addr> {
    let v4 = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => v6.to_ipv4_mapped()?,
    };
    if is_lan_ip(IpAddr::V4(v4))
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
    {
        return None;
    }
    let o = v4.octets();
    // Exclude RFC 6598 CGNAT / Tailscale (100.64.0.0/10) and RFC 2544 / Fake-IP (198.18.0.0/15).
    if (o[0] == 100 && (o[1] & 0xc0) == 64) || (o[0] == 198 && (o[1] & 0xfe) == 18) {
        return None;
    }
    Some(v4)
}

/// Generate small sequential neighbor ports (`+1..=+4`, `-1`) around a public IPv4 `SocketAddr`
/// to punch sequential-port-allocating Symmetric NATs when paired with a Cone NAT peer.
pub fn sequential_neighbor_addrs(base: SocketAddr) -> Vec<SocketAddr> {
    let Some(v4) = public_unicast_ipv4(base.ip()) else {
        return Vec::new();
    };
    let base_port = base.port();
    let mut out = Vec::with_capacity(5);
    for delta in [1i32, 2, 3, 4, -1] {
        let p = base_port as i32 + delta;
        if (1025..=65535).contains(&p) {
            out.push(SocketAddr::new(IpAddr::V4(v4), p as u16));
        }
    }
    out
}

/// True if `a` and `b` belong to the same local LAN neighborhood (safe to probe for same-Wi-Fi/LAN
/// direct connect without accidentally routing across unrelated subnets into a slow background VPN).
pub fn same_lan_neighborhood(a: IpAddr, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V4(va), IpAddr::V4(vb)) => {
            if va.is_loopback() && vb.is_loopback() {
                return true;
            }
            if !is_physical_lan_ipv4(va) || !is_physical_lan_ipv4(vb) {
                return false;
            }
            let (oa, ob) = (va.octets(), vb.octets());
            oa[0] == ob[0] && oa[1] == ob[1]
        }
        (IpAddr::V6(va), IpAddr::V6(vb)) => {
            if va.is_loopback() && vb.is_loopback() {
                return true;
            }
            va.segments()[..4] == vb.segments()[..4]
        }
        _ => false,
    }
}

#[cfg(unix)]
fn is_virtual_or_tunnel_ifname(name: &str) -> bool {
    let prefixes = [
        "utun", "tun", "tap", "zt", "wg", "tailscale", "ppp", "ipsec", "gif", "stf", "lo",
        "docker", "br-", "veth", "vmnet", "vmenet", "vboxnet", "virbr", "awdl", "llw", "anpi",
    ];
    prefixes.iter().any(|p| name.starts_with(p))
        || ["docker", "vmnet", "vmenet", "vbox", "clash", "mihomo", "sing", "zerotier", "tailscale"]
            .iter()
            .any(|k| name.contains(k))
}

/// Enumerate local physical RFC 1918 LAN IPv4 addresses on `port` (excluding VPN/TUN/overlay virtual NICs).
pub fn local_lan_addrs(port: u16) -> Vec<SocketAddr> {
    let mut ips: Vec<(u8, IpAddr)> = Vec::new();
    #[allow(unused_mut)]
    let mut excluded_v4: HashSet<Ipv4Addr> = HashSet::new();

    #[cfg(unix)]
    {
        unsafe {
            let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
            if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
                let mut cur = ifap;
                while !cur.is_null() {
                    let ifa = &*cur;
                    if !ifa.ifa_addr.is_null() && (ifa.ifa_flags as i32 & libc::IFF_UP) != 0 {
                        let fam = (*ifa.ifa_addr).sa_family as i32;
                        if fam == libc::AF_INET {
                            let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                            let v4 = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                            let name = if !ifa.ifa_name.is_null() {
                                std::ffi::CStr::from_ptr(ifa.ifa_name)
                                    .to_string_lossy()
                                    .to_ascii_lowercase()
                            } else {
                                String::new()
                            };
                            if is_virtual_or_tunnel_ifname(&name) || !is_physical_lan_ipv4(v4) {
                                excluded_v4.insert(v4);
                            } else {
                                let rank = if name.starts_with("en")
                                    || name.starts_with("eth")
                                    || name.starts_with("wlan")
                                {
                                    0 // Physical LAN Wi-Fi / Ethernet first
                                } else {
                                    1
                                };
                                ips.push((rank, IpAddr::V4(v4)));
                            }
                        }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
            }
        }
    }

    // Primary outbound route check (only accepted if it resolves to a non-excluded RFC 1918 LAN IP).
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if s.connect("198.51.100.1:80").is_ok() {
            if let Ok(local) = s.local_addr() {
                if let IpAddr::V4(v4) = local.ip() {
                    if is_physical_lan_ipv4(v4) && !excluded_v4.contains(&v4) {
                        ips.insert(0, (0, IpAddr::V4(v4)));
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    {
        use std::net::ToSocketAddrs;
        if let Ok(host) = std::env::var("COMPUTERNAME") {
            if let Ok(iter) = (host.as_str(), port).to_socket_addrs() {
                for sa in iter {
                    if let IpAddr::V4(v4) = sa.ip() {
                        if is_physical_lan_ipv4(v4) {
                            // Deprioritize typical Hyper-V / WSL / Docker host-only `.1` virtual bridge gateways.
                            let oct = v4.octets();
                            let rank = if oct[0] == 172 && (17..=31).contains(&oct[1]) && oct[3] == 1 {
                                2
                            } else {
                                1
                            };
                            ips.push((rank, IpAddr::V4(v4)));
                        }
                    }
                }
            }
        }
    }

    ips.sort_by_key(|(r, _)| *r);
    let mut out = Vec::new();
    for (_, ip) in ips {
        let sa = SocketAddr::new(ip, port);
        if !out.contains(&sa) {
            out.push(sa);
            if out.len() >= MAX_LAN_ADDRS {
                break;
            }
        }
    }
    out
}

/// Enumerate local Global Public Unicast IPv6 (`2000::/3`) addresses on `port` (excluding VPN/TUN interfaces).
pub fn local_global_ipv6_addrs(mux_local: SocketAddr, port: u16) -> Vec<SocketAddr> {
    let SocketAddr::V6(local_v6) = mux_local else {
        return Vec::new();
    };
    if !local_v6.ip().is_unspecified() {
        return if is_global_unicast_ipv6(*local_v6.ip()) {
            vec![SocketAddr::new(IpAddr::V6(*local_v6.ip()), port)]
        } else {
            Vec::new()
        };
    }

    let mut ips: Vec<(u8, Ipv6Addr)> = Vec::new();
    #[allow(unused_mut)]
    let mut excluded_v6: HashSet<Ipv6Addr> = HashSet::new();

    #[cfg(unix)]
    {
        unsafe {
            let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
            if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
                let mut cur = ifap;
                while !cur.is_null() {
                    let ifa = &*cur;
                    if !ifa.ifa_addr.is_null() && (ifa.ifa_flags as i32 & libc::IFF_UP) != 0 {
                        let fam = (*ifa.ifa_addr).sa_family as i32;
                        if fam == libc::AF_INET6 {
                            let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                            let v6 = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                            let name = if !ifa.ifa_name.is_null() {
                                std::ffi::CStr::from_ptr(ifa.ifa_name)
                                    .to_string_lossy()
                                    .to_ascii_lowercase()
                            } else {
                                String::new()
                            };
                            if is_virtual_or_tunnel_ifname(&name) {
                                excluded_v6.insert(v6);
                            } else if is_global_unicast_ipv6(v6) {
                                let rank = if name.starts_with("en")
                                    || name.starts_with("eth")
                                    || name.starts_with("wlan")
                                {
                                    1
                                } else {
                                    2
                                };
                                ips.push((rank, v6));
                            }
                        }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
            }
        }
    }

    // Kernel RFC 6724 outbound route check (no packet sent): automatically selects the OS's
    // active, non-deprecated preferred global IPv6 address across Windows, macOS, Linux, and Android.
    if let Ok(s) = std::net::UdpSocket::bind("[::]:0") {
        if s.connect("[2606:4700:4700::1111]:80").is_ok() {
            if let Ok(local) = s.local_addr() {
                if let IpAddr::V6(v6) = local.ip() {
                    if is_global_unicast_ipv6(v6) && !excluded_v6.contains(&v6) {
                        ips.insert(0, (0, v6));
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    {
        use std::net::ToSocketAddrs;
        if let Ok(host) = std::env::var("COMPUTERNAME") {
            if let Ok(iter) = (host.as_str(), port).to_socket_addrs() {
                for sa in iter {
                    if let IpAddr::V6(v6) = sa.ip() {
                        if is_global_unicast_ipv6(v6) {
                            ips.push((1, v6));
                        }
                    }
                }
            }
        }
    }

    ips.sort_by_key(|(r, _)| *r);
    let mut out = Vec::new();
    for (_, v6) in ips {
        let sa = SocketAddr::new(IpAddr::V6(v6), port);
        if !out.contains(&sa) {
            out.push(sa);
            if out.len() >= 2 {
                break;
            }
        }
    }
    out
}

/// Build the combined P2P candidate list (physical RFC 1918 LAN IPv4 + up to 2 Global Unicast IPv6
/// addresses when `mux_local` is IPv6-capable), bounded to [`MAX_LAN_ADDRS`] without starving IPv6.
pub fn local_p2p_addrs(mux_local: SocketAddr, port: u16) -> Vec<SocketAddr> {
    if let SocketAddr::V4(v4) = mux_local {
        if !v4.ip().is_unspecified() {
            return if is_physical_lan_ipv4(*v4.ip()) {
                vec![SocketAddr::new(IpAddr::V4(*v4.ip()), port)]
            } else {
                Vec::new()
            };
        }
    }
    let mut v6 = local_global_ipv6_addrs(mux_local, port);
    v6.truncate(2);
    let mut out = if mux_local.ip().is_unspecified() {
        local_lan_addrs(port)
    } else {
        Vec::new()
    };
    out.truncate(MAX_LAN_ADDRS.saturating_sub(v6.len()));
    for a in v6 {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

#[derive(Default)]
struct SharedAgentState {
    statuses: HashMap<String, RelayNodeStatus>,
    /// Observed public IPv4 UDP ports reported by distinct public IPv4 relay servers
    /// (excludes Docker bridge SNAT private IPs, Tailscale/CGNAT, and IPv6).
    observed_ports: HashMap<Ipv4Addr, u16>,
    recent_punch_reqs: VecDeque<(SocketAddr, u64)>,
    recent_punch_targets: VecDeque<(SocketAddr, Instant)>,
    recent_relay_sessions: VecDeque<u64>,
}

impl SharedAgentState {
    fn record_observed_addr(&mut self, relay_addr: SocketAddr, observed: SocketAddr) {
        if let (Some(relay_v4), Some(_obs_v4)) = (
            public_unicast_ipv4(relay_addr.ip()),
            public_unicast_ipv4(observed.ip()),
        ) {
            self.observed_ports.insert(relay_v4, observed.port());
        }
    }

    fn inferred_multi_relay_nat(&self) -> Option<NatHint> {
        if self.observed_ports.len() < 2 {
            return None;
        }
        let mut iter = self.observed_ports.values();
        let first = *iter.next()?;
        if iter.any(|&p| p != first) {
            Some(NatHint::Symmetric)
        } else {
            Some(NatHint::Cone)
        }
    }

    fn mark_punch_req(&mut self, relay_addr: SocketAddr, req_id: u64) -> bool {
        let key = (canonical_addr(relay_addr), req_id);
        if self.recent_punch_reqs.contains(&key) {
            return false;
        }
        if self.recent_punch_reqs.len() >= 128 {
            self.recent_punch_reqs.pop_front();
        }
        self.recent_punch_reqs.push_back(key);
        true
    }

    /// Deduplicate identical target `SocketAddr`s across simultaneous multi-relay `PunchNotify`
    /// bursts within 500ms while still allowing distinct targets (e.g. non-SNAT'd second relay or IPv6).
    fn filter_fresh_punch_targets(&mut self, targets: Vec<SocketAddr>, now: Instant) -> Vec<SocketAddr> {
        while self
            .recent_punch_targets
            .front()
            .is_some_and(|(_, t)| now.saturating_duration_since(*t) > Duration::from_millis(500))
        {
            self.recent_punch_targets.pop_front();
        }
        let mut fresh = Vec::with_capacity(targets.len());
        for addr in targets {
            let canon = canonical_addr(addr);
            if !self.recent_punch_targets.iter().any(|(a, _)| *a == canon) {
                if self.recent_punch_targets.len() >= 128 {
                    self.recent_punch_targets.pop_front();
                }
                self.recent_punch_targets.push_back((canon, now));
                fresh.push(canon);
            }
        }
        fresh
    }

    fn mark_relay_session(&mut self, sid: u64) -> bool {
        if self.recent_relay_sessions.contains(&sid) {
            return false;
        }
        if self.recent_relay_sessions.len() >= 128 {
            self.recent_relay_sessions.pop_front();
        }
        self.recent_relay_sessions.push_back(sid);
        true
    }
}

/// Handle controlling the host's multi-relay background worker tasks.
#[derive(Clone)]
pub struct HostRelayAgent {
    tx: watch::Sender<HostRelaySettings>,
    shared: Arc<Mutex<SharedAgentState>>,
    stop_tx: watch::Sender<bool>,
}

impl HostRelayAgent {
    pub fn spawn(mux: Arc<MuxUdpSocket>, identity: Identity, initial: HostRelaySettings) -> Self {
        let (tx, mut rx) = watch::channel(initial.clone());
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let shared = Arc::new(Mutex::new(SharedAgentState::default()));

        // Background responder for incoming peer-to-peer `PunchProbe` packets on `MuxUdpSocket`.
        let host_fp = identity.fingerprint().0;
        {
            let mux_p = mux.clone();
            let mut sig_rx = mux.subscribe_signals();
            let mut stop_p = stop_rx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop_p.changed() => break,
                        res = sig_rx.recv() => {
                            let Ok((peer, pkt)) = res else { continue };
                            if let Ok(WireFrame::Direct(DirectFrame::PunchProbe { req_id, seq, .. })) = parse_wire_frame(&pkt) {
                                mux_p.mark_hole_punched(peer);
                                let ack = encode_direct_frame(&DirectFrame::PunchAck {
                                    req_id,
                                    responder_fp: host_fp,
                                    seq,
                                });
                                let _ = mux_p.send_signal(&ack, peer).await;
                            }
                        }
                    }
                }
            });
        }

        // Supervisor restarting per-relay workers whenever `HostRelaySettings` changes.
        let shared_sup = shared.clone();
        tokio::spawn(async move {
            let mut cur = initial;
            loop {
                let mut workers = tokio::task::JoinSet::new();
                {
                    let mut guard = shared_sup.lock().unwrap();
                    guard.statuses.clear();
                    guard.observed_ports.clear();
                    for r in &cur.relays {
                        let srv = r.normalized_server();
                        if srv.is_empty() {
                            continue;
                        }
                        let st = if !r.enabled {
                            RelayNodeStatus {
                                server: srv.clone(),
                                state: "disabled".into(),
                                rtt_ms: None,
                                message: "已停用".into(),
                            }
                        } else if r.token.trim().is_empty() {
                            RelayNodeStatus {
                                server: srv.clone(),
                                state: "auth_error".into(),
                                rtt_ms: None,
                                message: "未填写访问密钥".into(),
                            }
                        } else {
                            RelayNodeStatus {
                                server: srv.clone(),
                                state: "connecting".into(),
                                rtt_ms: None,
                                message: "正在连接…".into(),
                            }
                        };
                        guard.statuses.insert(srv, st);
                    }
                }

                for node in cur.relays.iter().filter(|r| r.is_usable()).cloned() {
                    let mux_w = mux.clone();
                    let id_w = identity.clone();
                    let cfg_w = cur.clone();
                    let sh_w = shared_sup.clone();
                    workers.spawn(async move {
                        run_single_relay_worker(mux_w, id_w, node, cfg_w, sh_w).await;
                    });
                }

                tokio::select! {
                    _ = stop_rx.changed() => {
                        workers.abort_all();
                        break;
                    }
                    res = rx.changed() => {
                        workers.abort_all();
                        if res.is_err() {
                            break;
                        }
                        cur = rx.borrow_and_update().clone();
                    }
                }
            }
        });

        Self {
            tx,
            shared,
            stop_tx,
        }
    }

    /// Hot-reload relay list, discovery passphrase, or display name without restarting QUIC.
    pub fn update(&self, settings: HostRelaySettings) {
        if *self.tx.borrow() != settings {
            let _ = self.tx.send(settings);
        }
    }

    /// Current connection status of all configured relay nodes (in configured order).
    pub fn statuses(&self) -> Vec<RelayNodeStatus> {
        let cfg = self.tx.borrow().clone();
        let guard = self.shared.lock().unwrap();
        let mut out = Vec::new();
        for r in &cfg.relays {
            let srv = r.normalized_server();
            if srv.is_empty() {
                continue;
            }
            if let Some(st) = guard.statuses.get(&srv) {
                out.push(st.clone());
            }
        }
        out
    }

    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }
}

fn set_node_status(
    shared: &Arc<Mutex<SharedAgentState>>,
    server_key: &str,
    state: &str,
    rtt_ms: Option<u32>,
    message: impl Into<String>,
) {
    let mut guard = shared.lock().unwrap();
    guard.statuses.insert(
        server_key.to_owned(),
        RelayNodeStatus {
            server: server_key.to_owned(),
            state: state.to_owned(),
            rtt_ms,
            message: message.into(),
        },
    );
}

async fn probe_single_node_nat(
    mux: &MuxUdpSocket,
    relay_addr: SocketAddr,
    probe_port: u16,
    primary_observed: SocketAddr,
) -> NatHint {
    if probe_port == 0 || probe_port == relay_addr.port() {
        return NatHint::Unknown;
    }
    let probe_addr = SocketAddr::new(relay_addr.ip(), probe_port);
    let nonce = random_nonce();
    let mut rx = mux.subscribe_signals();
    let pkt = encode_direct_frame(&DirectFrame::NatProbe { nonce });
    if mux.send_signal(&pkt, probe_addr).await.is_err() {
        return NatHint::Unknown;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(260);
    while let Ok( Ok((peer, raw)) ) = tokio::time::timeout_at(deadline, rx.recv()).await {
        if peer.ip() == probe_addr.ip() {
            if let Ok(WireFrame::Direct(DirectFrame::NatProbeReply { nonce: n, observed })) =
                parse_wire_frame(&raw)
            {
                if n == nonce {
                    return if observed.port() == primary_observed.port() {
                        NatHint::Cone
                    } else {
                        NatHint::Symmetric
                    };
                }
            }
        }
    }
    NatHint::Unknown
}

#[allow(clippy::too_many_arguments)]
fn spawn_host_punch_burst(
    mux: Arc<MuxUdpSocket>,
    shared: Arc<Mutex<SharedAgentState>>,
    host_fp: [u8; 32],
    req_id: u64,
    client_fp: [u8; 32],
    relay_addr: SocketAddr,
    client_pub: Option<SocketAddr>,
    client_lan: Vec<SocketAddr>,
    client_nat_hint: NatHint,
) {
    let mux_local = mux.local_socket_addr();
    let my_lan = local_p2p_addrs(mux_local, mux_local.port());
    let mut raw_targets = Vec::new();
    for a in client_lan {
        let canon = canonical_addr(a);
        if !mux.can_reach(canon) {
            continue;
        }
        let same_lan = my_lan.iter().any(|m| same_lan_neighborhood(m.ip(), canon.ip()));
        let global_v6 = matches!(canon.ip(), IpAddr::V6(v6) if is_global_unicast_ipv6(v6));
        if (same_lan || global_v6) && !raw_targets.contains(&canon) {
            if global_v6 {
                mux.mark_hole_punched(canon);
            }
            raw_targets.push(canon);
        }
    }

    let mut pub_v4_for_spray = None;
    if let Some(pub_raw) = client_pub {
        let pub_a = canonical_addr(pub_raw);
        // Skip bogus container gateway IPs (e.g. `172.17.0.1`) reported when a public `nya-relay`
        // runs inside Docker bridge SNAT without `network_mode: host`.
        let is_relay_snat = !is_lan_ip(relay_addr.ip()) && is_lan_ip(pub_a.ip());
        if !is_relay_snat && mux.can_reach(pub_a) {
            mux.mark_hole_punched(pub_a);
            if !raw_targets.contains(&pub_a) {
                raw_targets.push(pub_a);
            }
            if public_unicast_ipv4(pub_a.ip()).is_some() {
                pub_v4_for_spray = Some(pub_a);
            }
        }
    }

    let mut targets = shared
        .lock()
        .unwrap()
        .filter_fresh_punch_targets(raw_targets, Instant::now());
    if targets.is_empty() {
        return;
    }

    let spray_neighbors = pub_v4_for_spray
        .filter(|base| targets.contains(base))
        .map(sequential_neighbor_addrs)
        .unwrap_or_default();

    tokio::spawn(async move {
        let mut rx = mux.subscribe_signals();
        for seq in 0..16u16 {
            let probe = encode_direct_frame(&DirectFrame::PunchProbe {
                req_id,
                sender_fp: host_fp,
                seq,
            });
            for &dst in &targets {
                let _ = mux.send_signal(&probe, dst).await;
            }
            // Lightweight sequential neighbor-port spray (+1..+4, -1) for sequential Symmetric NATs.
            if !spray_neighbors.is_empty()
                && (client_nat_hint == NatHint::Symmetric || seq >= 2)
                && (1..=4).contains(&seq)
            {
                for &nb in &spray_neighbors {
                    mux.mark_hole_punched(nb);
                    let _ = mux.send_signal(&probe, nb).await;
                }
            }
            let gap = if seq < 4 {
                Duration::from_millis(25)
            } else {
                Duration::from_millis(90)
            };
            let wait = tokio::time::Instant::now() + gap;
            while let Ok(Ok((peer, raw))) = tokio::time::timeout_at(wait, rx.recv()).await {
                match parse_wire_frame(&raw) {
                    Ok(WireFrame::Direct(DirectFrame::PunchAck {
                        req_id: r,
                        responder_fp,
                        ..
                    })) if r == req_id || responder_fp == client_fp => {
                        mux.mark_hole_punched(peer);
                        // Send 2 post-ack confirmation probes directly to `peer` before exiting
                        // so a port-translated client never stalls waiting for confirmation.
                        for tail_seq in [100u16, 101] {
                            let tail = encode_direct_frame(&DirectFrame::PunchProbe {
                                req_id,
                                sender_fp: host_fp,
                                seq: tail_seq,
                            });
                            let _ = mux.send_signal(&tail, peer).await;
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        return;
                    }
                    Ok(WireFrame::Direct(DirectFrame::PunchProbe {
                        req_id: r,
                        sender_fp,
                        ..
                    })) if r == req_id || sender_fp == client_fp => {
                        mux.mark_hole_punched(peer);
                        if mux.can_reach(peer) && !targets.contains(&peer) {
                            targets.push(peer);
                        }
                    }
                    _ => {}
                }
            }
        }
    });
}

fn udp_online_status_msg(relay_addr: SocketAddr, observed_addr: Option<SocketAddr>) -> &'static str {
    if !is_lan_ip(relay_addr.ip())
        && observed_addr.is_some_and(|obs| is_lan_ip(canonical_addr(obs).ip()))
    {
        "UDP 在线（中继容器未开 host 网络，IPv4 打洞受限）"
    } else {
        "UDP 在线"
    }
}

fn build_discovery_payload(
    disc: Option<&DiscoveryCrypto>,
    host_fp: &[u8; 32],
    cfg: &HostRelaySettings,
    lan_addrs: &[SocketAddr],
) -> Option<nya_relay_proto::DiscoveryPayload> {
    let crypto = disc?;
    let card = DiscoveryCard {
        server_name: cfg.server_name.clone(),
        platform: cfg.platform.clone(),
        lan_addrs: lan_addrs.to_vec(),
        proto_major: nya_proto::PROTO_MAJOR,
    };
    crypto.encrypt_card(host_fp, &card).ok()
}

/// Open a dedicated TCP relay stream (`NYARLY1`) for `sid`, bind it as the host leg on `nya-relay`,
/// and clean up automatically once the QUIC session closes or goes idle.
fn spawn_dedicated_tcp_relay_session(
    mux: Arc<MuxUdpSocket>,
    relay_addr: SocketAddr,
    server_key: String,
    token: String,
    sid: u64,
    relay_cap_kbps: u32,
    fallback_udp: bool,
    fallback_control_tcp: Option<(mpsc::UnboundedSender<Vec<u8>>, Arc<AtomicUsize>)>,
) {
    tokio::spawn(async move {
        let cap_opt = (relay_cap_kbps > 0).then_some(relay_cap_kbps);
        match RelayTcpConn::connect(relay_addr, mux.clone()).await {
            Ok(mut sess_tcp) => {
                mux.register_tcp_relay_session(
                    sid,
                    sess_tcp.tx.clone(),
                    sess_tcp.queued.clone(),
                    server_key,
                    cap_opt,
                );
                let bind_pkt = encode_signal_msg(
                    &token,
                    &SignalMsg::RelayBind {
                        session_id: sid,
                        is_host: true,
                    },
                );
                if !sess_tcp.send_control(bind_pkt) {
                    mux.remove_relay_session(sid);
                    return;
                }
                // Wait briefly for RelayBindAck to confirm session_id is still valid.
                let ack_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                while let Ok(Some(raw)) =
                    tokio::time::timeout_at(ack_deadline, sess_tcp.sig_rx.recv()).await
                {
                    if let Ok(WireFrame::AuthRaw {
                        unix_sec,
                        nonce: n,
                        mac,
                        body,
                    }) = parse_wire_frame(&raw)
                    {
                        if let Ok((_, SignalMsg::RelayBindAck { session_id: s, ok })) =
                            verify_and_decode_auth(
                                [token.as_str()],
                                unix_now_secs(),
                                unix_sec,
                                &n,
                                &mac,
                                body,
                            )
                        {
                            if s == sid {
                                if !ok {
                                    mux.remove_relay_session(sid);
                                    return;
                                }
                                break;
                            }
                        }
                    }
                }
                // Active QUIC connections exchange keep-alives every 1s (8s idle timeout).
                // Tear down the dedicated TCP stream once idle for >45s or closed by relay.
                let mut check = tokio::time::interval(Duration::from_secs(10));
                check.tick().await;
                loop {
                    check.tick().await;
                    if sess_tcp.closed.load(Ordering::Relaxed) {
                        break;
                    }
                    let last = sess_tcp.last_io_unix.load(Ordering::Relaxed);
                    if unix_now_secs().saturating_sub(last) > 45 {
                        break;
                    }
                }
                drop(sess_tcp);
                mux.remove_relay_session(sid);
            }
            Err(_) => {
                if let Some((ctrl_tx, ctrl_q)) = fallback_control_tcp {
                    mux.register_tcp_relay_session(sid, ctrl_tx.clone(), ctrl_q, server_key, cap_opt);
                    let bind_pkt = encode_signal_msg(
                        &token,
                        &SignalMsg::RelayBind {
                            session_id: sid,
                            is_host: true,
                        },
                    );
                    let _ = ctrl_tx.send(bind_pkt);
                } else if fallback_udp {
                    mux.register_udp_relay_session(sid, relay_addr, server_key, cap_opt);
                    let bind_pkt = encode_signal_msg(
                        &token,
                        &SignalMsg::RelayBind {
                            session_id: sid,
                            is_host: true,
                        },
                    );
                    let _ = mux.send_signal(&bind_pkt, relay_addr).await;
                }
            }
        }
    });
}

async fn run_single_relay_worker(
    mux: Arc<MuxUdpSocket>,
    identity: Identity,
    node: RelayNodeConfig,
    cfg: HostRelaySettings,
    shared: Arc<Mutex<SharedAgentState>>,
) {
    let server_key = node.normalized_server();
    let token = node.token.trim().to_owned();
    let host_fp = identity.fingerprint().0;
    let disc = DiscoveryCrypto::from_passphrase(&cfg.discovery_key);

    loop {
        let target_str = server_key.clone();
        let resolved =
            tokio::task::spawn_blocking(move || resolve_prefer_ipv4(&target_str, DEFAULT_RELAY_PORT))
                .await
                .ok()
                .and_then(|r| r.ok());

        let Some(relay_addr) = resolved.map(canonical_addr) else {
            set_node_status(&shared, &server_key, "offline", None, "域名解析失败");
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };

        // Step 1: Try UDP Registration (up to 3 attempts, 1.1s each) unless host forced TCP.
        let mut udp_reg = None;
        let mut auth_failed_msg = None;
        let mut sig_rx = mux.subscribe_signals();
        let mut local_nat = shared
            .lock()
            .unwrap()
            .inferred_multi_relay_nat()
            .unwrap_or(NatHint::Unknown);

        if cfg.transport != RelayTransport::Tcp {
            mux.allow_relay_peer(relay_addr, server_key.clone(), None);
            for _ in 0..3 {
            let lan_addrs = local_p2p_addrs(mux.local_socket_addr(), cfg.listen_port);
            let ts = unix_now_secs();
            let nonce = random_nonce();
            let Ok(sig) = sign_registration(&identity.cert_der, &identity.key_der, ts, &nonce)
            else {
                set_node_status(&shared, &server_key, "auth_error", None, "本机证书签名失败");
                return;
            };
            let discovery = build_discovery_payload(disc.as_ref(), &host_fp, &cfg, &lan_addrs);
            let pkt = encode_signal_msg_with(
                &token,
                ts,
                nonce,
                &SignalMsg::Register {
                    cert_der: identity.cert_der.clone(),
                    sig,
                    lan_addrs,
                    nat_hint: local_nat,
                    discovery,
                },
            );
            let t0 = Instant::now();
            if mux.send_signal(&pkt, relay_addr).await.is_err() {
                break;
            }

            let deadline = tokio::time::Instant::now() + Duration::from_millis(1100);
            while let Ok(Ok((peer, raw))) = tokio::time::timeout_at(deadline, sig_rx.recv()).await {
                if peer != relay_addr {
                    continue;
                }
                if let Ok(WireFrame::AuthRaw {
                    unix_sec,
                    nonce: n,
                    mac,
                    body,
                }) = parse_wire_frame(&raw)
                {
                    if let Ok((_, SignalMsg::RegisterAck {
                        ok,
                        host_session_id,
                        observed_addr,
                        relay_cap_kbps,
                        probe_port,
                        message,
                    })) = verify_and_decode_auth([token.as_str()], unix_now_secs(), unix_sec, &n, &mac, body)
                    {
                        if ok {
                            let rtt = t0.elapsed().as_millis().max(1) as u32;
                            udp_reg = Some((
                                host_session_id,
                                rtt,
                                observed_addr,
                                relay_cap_kbps,
                                probe_port,
                            ));
                        } else {
                            auth_failed_msg = Some(message);
                        }
                        break;
                    }
                }
            }
                if udp_reg.is_some() || auth_failed_msg.is_some() {
                    break;
                }
            }
        }

        if let Some(msg) = auth_failed_msg {
            set_node_status(&shared, &server_key, "auth_error", None, msg);
            tokio::time::sleep(Duration::from_secs(15)).await;
            continue;
        }

        // Branch A: UDP online loop.
        if let Some((session_id, rtt_ms, mut last_observed, cap_kbps, probe_port)) = udp_reg {
            mux.allow_relay_peer(
                relay_addr,
                server_key.clone(),
                (cap_kbps > 0).then_some(cap_kbps),
            );
            if let Some(obs) = last_observed {
                {
                    let mut g = shared.lock().unwrap();
                    g.record_observed_addr(relay_addr, obs);
                    if let Some(inferred) = g.inferred_multi_relay_nat() {
                        local_nat = inferred;
                    }
                }
                if local_nat == NatHint::Unknown
                    && probe_port > 0
                    && public_unicast_ipv4(obs.ip()).is_some()
                {
                    local_nat = probe_single_node_nat(&mux, relay_addr, probe_port, obs).await;
                }
            }
            set_node_status(
                &shared,
                &server_key,
                "online",
                Some(rtt_ms),
                udp_online_status_msg(relay_addr, last_observed),
            );

            let mut hb_tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
            hb_tick.tick().await; // consume immediate tick
            let mut missed_hb = 0u32;
            let mut last_hb_sent: Option<Instant> = None;

            loop {
                tokio::select! {
                    _ = hb_tick.tick() => {
                        if last_hb_sent.is_some() {
                            missed_hb += 1;
                            if missed_hb >= 3 {
                                set_node_status(&shared, &server_key, "connecting", None, "心跳超时，正在重连…");
                                break;
                            }
                        }
                        if let Some(inferred) = shared.lock().unwrap().inferred_multi_relay_nat() {
                            local_nat = inferred;
                        }
                        let lan_addrs = local_p2p_addrs(mux.local_socket_addr(), cfg.listen_port);
                        let discovery = build_discovery_payload(disc.as_ref(), &host_fp, &cfg, &lan_addrs);
                        let hb = encode_signal_msg(
                            &token,
                            &SignalMsg::Heartbeat {
                                fingerprint: host_fp,
                                host_session_id: session_id,
                                lan_addrs,
                                nat_hint: local_nat,
                                discovery,
                            },
                        );
                        last_hb_sent = Some(Instant::now());
                        let _ = mux.send_signal(&hb, relay_addr).await;
                    }
                    res = sig_rx.recv() => {
                        let Ok((peer, raw)) = res else { break };
                        if peer != relay_addr {
                            continue;
                        }
                        let Ok(WireFrame::AuthRaw { unix_sec, nonce: n, mac, body }) = parse_wire_frame(&raw) else {
                            continue;
                        };
                        let Ok((_, msg)) = verify_and_decode_auth([token.as_str()], unix_now_secs(), unix_sec, &n, &mac, body) else {
                            continue;
                        };
                        match msg {
                            SignalMsg::HeartbeatAck { ok, observed_addr, relay_cap_kbps } => {
                                if !ok {
                                    // Relay restarted and lost in-memory state: re-register immediately!
                                    break;
                                }
                                missed_hb = 0;
                                let rtt = last_hb_sent.take().map(|t| t.elapsed().as_millis().max(1) as u32);
                                if let Some(obs) = observed_addr {
                                    last_observed = Some(obs);
                                    shared.lock().unwrap().record_observed_addr(relay_addr, obs);
                                }
                                mux.allow_relay_peer(
                                    relay_addr,
                                    server_key.clone(),
                                    (relay_cap_kbps > 0).then_some(relay_cap_kbps),
                                );
                                if let Some(r) = rtt {
                                    set_node_status(
                                        &shared,
                                        &server_key,
                                        "online",
                                        Some(r),
                                        udp_online_status_msg(relay_addr, last_observed),
                                    );
                                }
                            }
                            SignalMsg::PunchNotify {
                                req_id,
                                client_fp,
                                client_pub_addr,
                                client_lan_addrs,
                                client_nat_hint,
                            } => {
                                if shared.lock().unwrap().mark_punch_req(relay_addr, req_id) {
                                    spawn_host_punch_burst(
                                        mux.clone(),
                                        shared.clone(),
                                        host_fp,
                                        req_id,
                                        client_fp,
                                        relay_addr,
                                        client_pub_addr,
                                        client_lan_addrs,
                                        client_nat_hint,
                                    );
                                }
                            }
                            SignalMsg::RelayIncoming {
                                session_id: sid,
                                relay_cap_kbps,
                                prefer_tcp,
                                ..
                            } => {
                                if prefer_tcp {
                                    if shared.lock().unwrap().mark_relay_session(sid) {
                                        spawn_dedicated_tcp_relay_session(
                                            mux.clone(),
                                            relay_addr,
                                            server_key.clone(),
                                            token.clone(),
                                            sid,
                                            relay_cap_kbps,
                                            true,
                                            None,
                                        );
                                    }
                                } else {
                                    mux.register_udp_relay_session(
                                        sid,
                                        relay_addr,
                                        server_key.clone(),
                                        (relay_cap_kbps > 0).then_some(relay_cap_kbps),
                                    );
                                    let bind_pkt = encode_signal_msg(
                                        &token,
                                        &SignalMsg::RelayBind { session_id: sid, is_host: true },
                                    );
                                    let _ = mux.send_signal(&bind_pkt, relay_addr).await;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            continue;
        }

        if cfg.transport == RelayTransport::Udp {
            set_node_status(&shared, &server_key, "offline", None, "UDP 无法连接中继节点（当前设为仅 UDP）");
            tokio::time::sleep(Duration::from_secs(8)).await;
            continue;
        }

        // Branch B: Forced TCP (`RelayTransport::Tcp`) or UDP blocked -> persistent TCP connection (`NYARLY1`).
        let tcp_online_label = if cfg.transport == RelayTransport::Tcp {
            "TCP 在线"
        } else {
            "TCP 在线（UDP 受限）"
        };
        match RelayTcpConn::connect(relay_addr, mux.clone()).await {
            Ok(mut tcp_conn) => {
                let lan_addrs = local_p2p_addrs(mux.local_socket_addr(), cfg.listen_port);
                let ts = unix_now_secs();
                let nonce = random_nonce();
                let Ok(sig) = sign_registration(&identity.cert_der, &identity.key_der, ts, &nonce)
                else {
                    return;
                };
                let discovery = build_discovery_payload(disc.as_ref(), &host_fp, &cfg, &lan_addrs);
                let pkt = encode_signal_msg_with(
                    &token,
                    ts,
                    nonce,
                    &SignalMsg::Register {
                        cert_der: identity.cert_der.clone(),
                        sig,
                        lan_addrs,
                        nat_hint: NatHint::TcpOnly,
                        discovery,
                    },
                );
                let t0 = Instant::now();
                if !tcp_conn.send_control(pkt) {
                    set_node_status(&shared, &server_key, "offline", None, "连接中断");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
                let reg_reply = tokio::time::timeout(Duration::from_secs(4), tcp_conn.sig_rx.recv()).await;
                let mut tcp_session_id = 0u64;
                if let Ok(Some(raw)) = reg_reply {
                    if let Ok(WireFrame::AuthRaw { unix_sec, nonce: n, mac, body }) = parse_wire_frame(&raw) {
                        if let Ok((_, SignalMsg::RegisterAck { ok, host_session_id, message, .. })) =
                            verify_and_decode_auth([token.as_str()], unix_now_secs(), unix_sec, &n, &mac, body)
                        {
                            if ok {
                                tcp_session_id = host_session_id;
                            } else {
                                set_node_status(&shared, &server_key, "auth_error", None, message);
                                tokio::time::sleep(Duration::from_secs(15)).await;
                                continue;
                            }
                        }
                    }
                }
                if tcp_session_id == 0 {
                    set_node_status(&shared, &server_key, "auth_error", None, "鉴权失败或密钥错误");
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    continue;
                }
                let rtt = t0.elapsed().as_millis().max(1) as u32;
                set_node_status(&shared, &server_key, "online", Some(rtt), tcp_online_label);

                let mut hb_tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
                hb_tick.tick().await;
                let mut last_hb = None;

                loop {
                    tokio::select! {
                        _ = hb_tick.tick() => {
                            let lan_addrs = local_p2p_addrs(mux.local_socket_addr(), cfg.listen_port);
                            let discovery = build_discovery_payload(disc.as_ref(), &host_fp, &cfg, &lan_addrs);
                            let hb = encode_signal_msg(
                                &token,
                                &SignalMsg::Heartbeat {
                                    fingerprint: host_fp,
                                    host_session_id: tcp_session_id,
                                    lan_addrs,
                                    nat_hint: NatHint::TcpOnly,
                                    discovery,
                                },
                            );
                            last_hb = Some(Instant::now());
                            if !tcp_conn.send_control(hb) {
                                break;
                            }
                        }
                        res = tcp_conn.sig_rx.recv() => {
                            let Some(raw) = res else { break };
                            let Ok(WireFrame::AuthRaw { unix_sec, nonce: n, mac, body }) = parse_wire_frame(&raw) else {
                                continue;
                            };
                            let Ok((_, msg)) = verify_and_decode_auth([token.as_str()], unix_now_secs(), unix_sec, &n, &mac, body) else {
                                continue;
                            };
                            match msg {
                                SignalMsg::HeartbeatAck { ok, .. } => {
                                    if !ok {
                                        break;
                                    }
                                    if let Some(t) = last_hb.take() {
                                        set_node_status(
                                            &shared,
                                            &server_key,
                                            "online",
                                            Some(t.elapsed().as_millis().max(1) as u32),
                                            tcp_online_label,
                                        );
                                    }
                                }
                                SignalMsg::RelayIncoming { session_id: sid, relay_cap_kbps, .. } => {
                                    if shared.lock().unwrap().mark_relay_session(sid) {
                                        spawn_dedicated_tcp_relay_session(
                                            mux.clone(),
                                            relay_addr,
                                            server_key.clone(),
                                            token.clone(),
                                            sid,
                                            relay_cap_kbps,
                                            false,
                                            Some((tcp_conn.tx.clone(), tcp_conn.queued.clone())),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Err(_) => {
                set_node_status(&shared, &server_key, "offline", None, "无法连接中继节点（请检查地址或密钥）");
                tokio::time::sleep(Duration::from_secs(8)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_filters_exclude_overlays_cgnat_fake_ip_and_cross_subnet_vpn() {
        // Real RFC 1918 LAN IPs
        assert!(is_physical_lan_ipv4("192.168.31.10".parse().unwrap()));
        assert!(is_physical_lan_ipv4("10.0.1.5".parse().unwrap()));
        assert!(is_physical_lan_ipv4("172.16.4.9".parse().unwrap()));

        // Tailscale / EasyTier CGNAT (100.64/10), Clash Fake-IP (198.18/15), Radmin (26/8) must NOT be treated as LAN!
        assert!(!is_physical_lan_ipv4("100.88.12.34".parse().unwrap()));
        assert!(!is_physical_lan_ipv4("198.18.0.1".parse().unwrap()));
        assert!(!is_physical_lan_ipv4("26.10.20.30".parse().unwrap()));
        assert!(!is_physical_lan_ipv4("127.0.0.1".parse().unwrap()));

        // Same Wi-Fi / LAN neighborhood
        assert!(same_lan_neighborhood(
            "192.168.31.15".parse().unwrap(),
            "192.168.31.88".parse().unwrap()
        ));
        // Home Wi-Fi (192.168.31.x) must NOT probe Company LAN/VPN (10.20.30.x or 172.20.1.x)!
        assert!(!same_lan_neighborhood(
            "192.168.31.15".parse().unwrap(),
            "10.20.30.40".parse().unwrap()
        ));
        assert!(!same_lan_neighborhood(
            "192.168.31.15".parse().unwrap(),
            "100.88.12.34".parse().unwrap()
        ));
    }

    #[test]
    fn global_ipv6_and_public_ipv4_filters_are_strict() {
        // Real carrier / public IPv6 (China Telecom 240e::, Unicom 2408::, Mobile 2409::, Cloudflare 2606::)
        assert!(is_global_unicast_ipv6("240e:3b0:1234:5678::1".parse().unwrap()));
        assert!(is_global_unicast_ipv6("2408:8207:abcd::99".parse().unwrap()));
        assert!(is_global_unicast_ipv6("2409:8a1e:6666::2".parse().unwrap()));
        assert!(is_global_unicast_ipv6("2606:4700:4700::1111".parse().unwrap()));

        // Non-public or tunnel IPv6 must NOT be advertised for cross-network P2P
        assert!(!is_global_unicast_ipv6("::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("fe80::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("fd00:1234::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("2001:db8::1".parse().unwrap())); // documentation
        assert!(!is_global_unicast_ipv6("2001:0000:4136::1".parse().unwrap())); // Teredo
        assert!(!is_global_unicast_ipv6("2002:c0a8:0101::1".parse().unwrap())); // 6to4
        assert!(!is_global_unicast_ipv6("::ffff:223.5.5.5".parse().unwrap())); // v4-mapped

        // Docker bridge SNAT (172.17.0.1), Tailscale (100.88.x.y), and Fake-IP (198.18.x.y)
        // must NOT be counted as public IPv4 for NAT symmetry inference
        assert!(public_unicast_ipv4("223.5.5.5".parse().unwrap()).is_some());
        assert!(public_unicast_ipv4("172.17.0.1".parse().unwrap()).is_none());
        assert!(public_unicast_ipv4("100.88.1.2".parse().unwrap()).is_none());
        assert!(public_unicast_ipv4("198.18.0.1".parse().unwrap()).is_none());
    }
}
