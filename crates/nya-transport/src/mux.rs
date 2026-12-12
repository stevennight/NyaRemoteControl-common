//! Single-port UDP multiplexer (`MuxUdpSocket`) implementing [`quinn::AsyncUdpSocket`].
//!
//! Splits one UDP port cleanly into three zero-interference channels:
//! 1. Standard QUIC packets (`0x40..=0xFF`, Fixed Bit = 1) -> zero-overhead pass-through to `quinn`
//! 2. `0x19 'NYA'` signaling & P2P hole-punching probes -> broadcast to background signaling tasks
//! 3. `0x1A <session_id: 8B> <quic_pkt>` blind UDP relay packets -> mapped to virtual RFC 2544
//!    `198.18.x.y:port` peer addresses for `quinn` (plus TCP-relayed packets fed into the same endpoint).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use anyhow::{anyhow, Context as _, Result};
use nya_relay_proto::{
    decode_relay_data, encode_relay_data, is_lan_ip, is_relay_data_packet, is_signal_packet,
    RELAY_DATA_HEADER_LEN,
};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Endpoint, EndpointConfig, UdpPoller};
use serde::{Deserialize, Serialize};
use tokio::io::ReadBuf;
use tokio::sync::{broadcast, mpsc};

use crate::identity::Identity;
use crate::tcptunnel::QUEUE_LIMIT;

/// How an established QUIC session actually travels across the network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PathKind {
    DirectUdp,
    DirectTcp,
    HolePunchedUdp,
    RelayedUdp {
        relay: String,
        max_kbps: Option<u32>,
    },
    RelayedTcp {
        relay: String,
        max_kbps: Option<u32>,
    },
}

impl PathKind {
    /// True for direct LAN / IPv6 / port-forwarded sessions where `conn.remote_address()`
    /// is the peer's real listening IP:port (safe to open `FEATURE_TCP_FILES`).
    pub fn is_direct(&self) -> bool {
        matches!(self, Self::DirectUdp | Self::DirectTcp)
    }

    pub fn via_tcp(&self) -> bool {
        matches!(self, Self::DirectTcp | Self::RelayedTcp { .. })
    }

    pub fn is_relayed(&self) -> bool {
        matches!(self, Self::RelayedUdp { .. } | Self::RelayedTcp { .. })
    }

    pub fn relay_server(&self) -> Option<&str> {
        match self {
            Self::RelayedUdp { relay, .. } | Self::RelayedTcp { relay, .. } => Some(relay.as_str()),
            _ => None,
        }
    }

    /// Short human-readable Chinese label for window titles and status bars.
    pub fn short_label(&self) -> String {
        match self {
            Self::DirectUdp => "UDP 直连".into(),
            Self::DirectTcp => "TCP 直连".into(),
            Self::HolePunchedUdp => "P2P 打洞".into(),
            Self::RelayedUdp { relay, .. } => format!("中继 UDP · {relay}"),
            Self::RelayedTcp { relay, .. } => format!("中继 TCP · {relay}"),
        }
    }

    /// Bandwidth cap advertised by `nya-relay` (in kbit/s), if relayed and rate-limited.
    pub fn relay_cap_kbps(&self) -> Option<u32> {
        match self {
            Self::RelayedUdp { max_kbps, .. } | Self::RelayedTcp { max_kbps, .. } => {
                max_kbps.filter(|&k| k > 0)
            }
            _ => None,
        }
    }

    /// Clamp a target video bitrate (in kbit/s) to 85% of the relay's session cap
    /// (reserving 15% headroom for Opus audio, control streams, and QUIC/relay headers).
    pub fn clamp_video_kbps(&self, requested_kbps: u32) -> u32 {
        self.clamp_video_kbps_with_fec(requested_kbps, false)
    }

    /// Clamp a target video bitrate accounting for Reed-Solomon FEC parity overhead when
    /// `fec_datagram` is active (up to +50% parity -> 56% * 1.50 = 84% of relay cap),
    /// preventing FEC expansion from exceeding the relay's token bucket.
    pub fn clamp_video_kbps_with_fec(&self, requested_kbps: u32, fec_datagram: bool) -> u32 {
        match self.relay_cap_kbps() {
            Some(cap) => {
                let pct = if fec_datagram { 56u64 } else { 85u64 };
                let ceiling = ((cap as u64 * pct) / 100).max(500) as u32;
                requested_kbps.min(ceiling)
            }
            None => requested_kbps,
        }
    }

    /// Short human-readable Chinese label for statistics overlays.
    pub fn label(&self) -> String {
        match self {
            Self::DirectUdp => "UDP 直连".into(),
            Self::DirectTcp => "TCP 直连".into(),
            Self::HolePunchedUdp => "P2P 打洞".into(),
            Self::RelayedUdp { relay, max_kbps } => match max_kbps.filter(|&k| k > 0) {
                Some(k) => format!("中继 UDP（{relay} · 限速 {:.0} Mbps）", k as f64 / 1000.0),
                None => format!("中继 UDP（{relay}）"),
            },
            Self::RelayedTcp { relay, max_kbps } => match max_kbps.filter(|&k| k > 0) {
                Some(k) => format!("中继 TCP（{relay} · 限速 {:.0} Mbps）", k as f64 / 1000.0),
                None => format!("中继 TCP（{relay}）"),
            },
        }
    }
}

/// Normalize IPv4-mapped IPv6 addresses (`[::ffff:a.b.c.d]:p` -> `a.b.c.d:p`) and strip
/// non-link-local IPv6 scope IDs for consistent map keys across dual-stack sockets.
pub fn canonical_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(_) => addr,
        SocketAddr::V6(mut v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => {
                if (v6.ip().segments()[0] & 0xffc0) != 0xfe80 {
                    v6.set_scope_id(0);
                }
                SocketAddr::V6(v6)
            }
        },
    }
}

/// Format a target address for sending on a socket bound to `local`:
/// * Dual-stack IPv6 socket (`[::]:port`): maps `a.b.c.d:p` -> `[::ffff:a.b.c.d]:p` and passes IPv6 as-is.
/// * IPv4 socket (`0.0.0.0:port`): unwraps `[::ffff:a.b.c.d]:p` -> `a.b.c.d:p` and rejects pure IPv6 cleanly.
fn try_wire_addr_for_socket(local: SocketAddr, target: SocketAddr) -> io::Result<SocketAddr> {
    let canon = canonical_addr(target);
    if local.is_ipv6() {
        Ok(match canon {
            SocketAddr::V4(v4) => SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port()),
            SocketAddr::V6(v6) => SocketAddr::V6(v6),
        })
    } else {
        match canon {
            SocketAddr::V4(v4) => Ok(SocketAddr::V4(v4)),
            SocketAddr::V6(_) => Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "IPv4-bound UDP socket cannot reach pure IPv6 target",
            )),
        }
    }
}

fn wire_addr_for_socket(local: SocketAddr, target: SocketAddr) -> SocketAddr {
    try_wire_addr_for_socket(local, target).unwrap_or_else(|_| canonical_addr(target))
}

/// Is `addr` within the RFC 2544 `198.18.0.0/15` virtual relay peer block?
fn is_virtual_relay_addr(addr: SocketAddr) -> bool {
    match canonical_addr(addr).ip() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 198 && (o[1] == 18 || o[1] == 19)
        }
        IpAddr::V6(_) => false,
    }
}

#[derive(Clone)]
enum RelayOut {
    Udp {
        relay_wire_addr: SocketAddr,
        session_id: u64,
    },
    Tcp {
        session_id: u64,
        tx: mpsc::UnboundedSender<Vec<u8>>,
        queued: Arc<AtomicUsize>,
    },
}

struct SessionEntry {
    virtual_wire_addr: SocketAddr,
    out: RelayOut,
    path: PathKind,
}

#[derive(Default)]
struct MuxTable {
    /// Authorized relay UDP endpoints (canonical): allows auto-accepting the very first
    /// `0x1A` QUIC ClientHello packet even if it arrives slightly ahead of `RelayIncoming`.
    allowed_relays: HashMap<SocketAddr, (String, Option<u32>)>,
    by_session: HashMap<u64, SessionEntry>,
    /// Keyed by canonical virtual `SocketAddr` (`198.18.x.y:port`).
    by_virtual: HashMap<SocketAddr, u64>,
    /// Peers (canonical `SocketAddr`) where UDP hole punching succeeded.
    hole_punched: HashSet<SocketAddr>,
}

/// Single-socket multiplexer sitting directly beneath `quinn::Endpoint`.
pub struct MuxUdpSocket {
    sock: Arc<tokio::net::UdpSocket>,
    local: SocketAddr,
    next_virtual: AtomicU32,
    table: Mutex<MuxTable>,
    signal_tx: broadcast::Sender<(SocketAddr, Vec<u8>)>,
    tcp_inbound_tx: mpsc::UnboundedSender<(SocketAddr, Vec<u8>)>,
    tcp_inbound_rx: Mutex<mpsc::UnboundedReceiver<(SocketAddr, Vec<u8>)>>,
    recv_waker: Mutex<Option<Waker>>,
}

impl fmt::Debug for MuxUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MuxUdpSocket")
            .field("local", &self.local)
            .finish()
    }
}

impl MuxUdpSocket {
    pub fn bind(bind: SocketAddr) -> Result<Arc<Self>> {
        let std_sock = crate::endpoint::udp_socket(bind)?;
        let local = std_sock.local_addr()?;
        let sock = Arc::new(tokio::net::UdpSocket::from_std(std_sock)?);
        let (signal_tx, _) = broadcast::channel(512);
        let (tcp_inbound_tx, tcp_inbound_rx) = mpsc::unbounded_channel();
        Ok(Arc::new(Self {
            sock,
            local,
            next_virtual: AtomicU32::new(1),
            table: Mutex::new(MuxTable::default()),
            signal_tx,
            tcp_inbound_tx,
            tcp_inbound_rx: Mutex::new(tcp_inbound_rx),
            recv_waker: Mutex::new(None),
        }))
    }

    pub fn local_socket_addr(&self) -> SocketAddr {
        self.local
    }

    /// True if this socket is bound to an IPv6 address (dual-stack `[::]` or specific IPv6).
    pub fn supports_ipv6(&self) -> bool {
        self.local.is_ipv6()
    }

    /// True if `target` is reachable by address family from this socket.
    pub fn can_reach(&self, target: SocketAddr) -> bool {
        try_wire_addr_for_socket(self.local, target).is_ok()
    }

    /// Build a host `quinn::Endpoint` backed by this `MuxUdpSocket`.
    pub fn server_endpoint(self: &Arc<Self>, id: &Identity) -> Result<Endpoint> {
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(crate::tls::server_crypto(id)?)
            .context("QUIC server crypto")?;
        let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        cfg.transport_config(Arc::new(crate::endpoint::transport_config()));
        let runtime = quinn::default_runtime().ok_or_else(|| anyhow!("no async runtime"))?;
        Ok(Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            Some(cfg),
            self.clone(),
            runtime,
        )?)
    }

    /// Build a client `quinn::Endpoint` backed by this `MuxUdpSocket`.
    pub fn client_endpoint(self: &Arc<Self>) -> Result<Endpoint> {
        let runtime = quinn::default_runtime().ok_or_else(|| anyhow!("no async runtime"))?;
        Ok(Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            None,
            self.clone(),
            runtime,
        )?)
    }

    /// Subscribe to incoming `0x19 'NYA'` signaling and P2P probe frames `(canonical_peer, raw_bytes)`.
    pub fn subscribe_signals(&self) -> broadcast::Receiver<(SocketAddr, Vec<u8>)> {
        self.signal_tx.subscribe()
    }

    /// Send a raw `0x19 'NYA'` signaling or P2P probe packet from the same UDP port as QUIC.
    pub async fn send_signal(&self, bytes: &[u8], target: SocketAddr) -> io::Result<()> {
        let dst = try_wire_addr_for_socket(self.local, target)?;
        self.sock.send_to(bytes, dst).await.map(|_| ())
    }

    /// Authorize a configured `nya-relay` UDP endpoint so early `0x1A` packets arriving ahead of
    /// `RelayIncoming` are never dropped.
    pub fn allow_relay_peer(
        &self,
        relay_addr: SocketAddr,
        relay_label: String,
        default_cap_kbps: Option<u32>,
    ) {
        self.table
            .lock()
            .unwrap()
            .allowed_relays
            .insert(canonical_addr(relay_addr), (relay_label, default_cap_kbps));
    }

    fn alloc_virtual_addrs(&self) -> (SocketAddr, SocketAddr) {
        let n = self.next_virtual.fetch_add(1, Ordering::Relaxed);
        // Spread across 198.18.0.1 .. 198.19.255.254 and ports 10000..60000
        let host_idx = (n / 50_000) % (2 * 256 * 254);
        let port = 10_000 + ((n % 50_000) as u16);
        let b1 = 18 + ((host_idx / (256 * 254)) as u8);
        let rem = host_idx % (256 * 254);
        let b2 = (rem / 254) as u8;
        let b3 = 1 + ((rem % 254) as u8);
        let canon = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, b1, b2, b3)), port);
        let wire = wire_addr_for_socket(self.local, canon);
        (canon, wire)
    }

    /// Register (or update metadata for) a UDP-relayed `0x1A` session, returning the virtual
    /// `SocketAddr` seen by `quinn`.
    pub fn register_udp_relay_session(
        &self,
        session_id: u64,
        relay_addr: SocketAddr,
        relay_label: String,
        max_kbps: Option<u32>,
    ) -> SocketAddr {
        let relay_wire_addr = wire_addr_for_socket(self.local, relay_addr);
        let path = PathKind::RelayedUdp {
            relay: relay_label,
            max_kbps: max_kbps.filter(|&k| k > 0),
        };
        let mut guard = self.table.lock().unwrap();
        if let Some(existing) = guard.by_session.get_mut(&session_id) {
            existing.out = RelayOut::Udp {
                relay_wire_addr,
                session_id,
            };
            existing.path = path;
            return existing.virtual_wire_addr;
        }
        let (canon, wire) = self.alloc_virtual_addrs();
        guard.by_virtual.insert(canon, session_id);
        guard.by_session.insert(
            session_id,
            SessionEntry {
                virtual_wire_addr: wire,
                out: RelayOut::Udp {
                    relay_wire_addr,
                    session_id,
                },
                path,
            },
        );
        wire
    }

    /// Register a TCP-relayed `0x1A` session (`NYARLY1` framing), returning the virtual `SocketAddr`
    /// seen by `quinn`.
    pub fn register_tcp_relay_session(
        &self,
        session_id: u64,
        tx: mpsc::UnboundedSender<Vec<u8>>,
        queued: Arc<AtomicUsize>,
        relay_label: String,
        max_kbps: Option<u32>,
    ) -> SocketAddr {
        let path = PathKind::RelayedTcp {
            relay: relay_label,
            max_kbps: max_kbps.filter(|&k| k > 0),
        };
        let mut guard = self.table.lock().unwrap();
        if let Some(existing) = guard.by_session.get_mut(&session_id) {
            existing.out = RelayOut::Tcp {
                session_id,
                tx,
                queued,
            };
            existing.path = path;
            return existing.virtual_wire_addr;
        }
        let (canon, wire) = self.alloc_virtual_addrs();
        guard.by_virtual.insert(canon, session_id);
        guard.by_session.insert(
            session_id,
            SessionEntry {
                virtual_wire_addr: wire,
                out: RelayOut::Tcp {
                    session_id,
                    tx,
                    queued,
                },
                path,
            },
        );
        wire
    }

    /// Remove a closed relay session's virtual peer mapping so long-running hosts never accumulate stale entries.
    pub fn remove_relay_session(&self, session_id: u64) {
        let mut guard = self.table.lock().unwrap();
        if guard.by_session.remove(&session_id).is_some() {
            guard.by_virtual.retain(|_, &mut sid| sid != session_id);
        }
    }

    /// Feed an inbound QUIC payload stripped from a TCP `0x1A` relay frame into `quinn`.
    pub fn feed_tcp_relay_packet(&self, session_id: u64, quic_payload: Vec<u8>) {
        let vaddr = {
            let guard = self.table.lock().unwrap();
            guard.by_session.get(&session_id).map(|e| e.virtual_wire_addr)
        };
        if let Some(vaddr) = vaddr {
            let _ = self.tcp_inbound_tx.send((vaddr, quic_payload));
            if let Some(w) = self.recv_waker.lock().unwrap().take() {
                w.wake();
            }
        }
    }

    /// Record that `peer_addr` was reached via UDP hole punching (non-LAN addresses report `HolePunchedUdp`).
    pub fn mark_hole_punched(&self, peer_addr: SocketAddr) {
        let canon = canonical_addr(peer_addr);
        if !is_lan_ip(canon.ip()) {
            self.table.lock().unwrap().hole_punched.insert(canon);
        }
    }

    /// Determine the [`PathKind`] of an accepted or connected `quinn::Connection`.
    pub fn path_of(&self, remote_addr: SocketAddr) -> PathKind {
        let canon = canonical_addr(remote_addr);
        let guard = self.table.lock().unwrap();
        if let Some(&sid) = guard.by_virtual.get(&canon) {
            if let Some(entry) = guard.by_session.get(&sid) {
                return entry.path.clone();
            }
        }
        if guard.hole_punched.contains(&canon) {
            return PathKind::HolePunchedUdp;
        }
        PathKind::DirectUdp
    }

    /// Format an address oriented for connecting via `quinn` on this socket.
    pub fn connect_addr(&self, target: SocketAddr) -> SocketAddr {
        wire_addr_for_socket(self.local, target)
    }

    fn resolve_inbound_relay_virtual(&self, peer_canon: SocketAddr, session_id: u64) -> Option<SocketAddr> {
        let mut guard = self.table.lock().unwrap();
        if let Some(existing) = guard.by_session.get(&session_id) {
            return Some(existing.virtual_wire_addr);
        }
        // Auto-register if coming from an authorized `nya-relay` peer (prevents race with `RelayIncoming`).
        let (label, cap) = guard.allowed_relays.get(&peer_canon)?.clone();
        let (canon, wire) = self.alloc_virtual_addrs();
        let relay_wire_addr = wire_addr_for_socket(self.local, peer_canon);
        guard.by_virtual.insert(canon, session_id);
        guard.by_session.insert(
            session_id,
            SessionEntry {
                virtual_wire_addr: wire,
                out: RelayOut::Udp {
                    relay_wire_addr,
                    session_id,
                },
                path: PathKind::RelayedUdp {
                    relay: label,
                    max_kbps: cap.filter(|&k| k > 0),
                },
            },
        );
        Some(wire)
    }
}

#[derive(Debug)]
struct MuxPoller {
    sock: Arc<tokio::net::UdpSocket>,
}

impl UdpPoller for MuxPoller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        self.sock.poll_send_ready(cx)
    }
}

impl AsyncUdpSocket for MuxUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(MuxPoller {
            sock: self.sock.clone(),
        })
    }

    fn try_send(&self, t: &Transmit) -> io::Result<()> {
        let seg = t.segment_size.unwrap_or(t.contents.len()).max(1);

        if is_virtual_relay_addr(t.destination) {
            let canon = canonical_addr(t.destination);
            let out = {
                let guard = self.table.lock().unwrap();
                guard
                    .by_virtual
                    .get(&canon)
                    .and_then(|sid| guard.by_session.get(sid))
                    .map(|e| e.out.clone())
            };
            let Some(out) = out else {
                return Ok(());
            };
            match out {
                RelayOut::Udp {
                    relay_wire_addr,
                    session_id,
                } => {
                    let mut first = true;
                    for chunk in t.contents.chunks(seg) {
                        let pkt = encode_relay_data(session_id, chunk);
                        match self.sock.try_send_to(&pkt, relay_wire_addr) {
                            Ok(_) => first = false,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                if first {
                                    return Err(e);
                                }
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    return Ok(());
                }
                RelayOut::Tcp {
                    session_id,
                    tx,
                    queued,
                } => {
                    for chunk in t.contents.chunks(seg) {
                        let total_len = RELAY_DATA_HEADER_LEN + chunk.len();
                        if queued.load(Ordering::Relaxed) + total_len > QUEUE_LIMIT {
                            continue;
                        }
                        let pkt = encode_relay_data(session_id, chunk);
                        queued.fetch_add(pkt.len(), Ordering::Relaxed);
                        let _ = tx.send(pkt);
                    }
                    return Ok(());
                }
            }
        }

        // Fast path: direct / hole-punched QUIC packet (0-byte header overhead).
        let dst = try_wire_addr_for_socket(self.local, t.destination)?;
        let mut first = true;
        for chunk in t.contents.chunks(seg) {
            match self.sock.try_send_to(chunk, dst) {
                Ok(_) => first = false,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if first {
                        return Err(e);
                    }
                    break;
                }
                Err(e) => {
                    if first {
                        return Err(e);
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let cap = bufs.len().min(meta.len());
        if cap == 0 {
            return Poll::Ready(Ok(0));
        }

        // Save waker before draining TCP relay channel so `feed_tcp_relay_packet` never misses a wake.
        *self.recv_waker.lock().unwrap() = Some(cx.waker().clone());

        let mut n = 0;
        {
            let mut rx = self.tcp_inbound_rx.lock().unwrap();
            while n < cap {
                match rx.poll_recv(cx) {
                    Poll::Ready(Some((vaddr, pkt))) => {
                        let len = pkt.len().min(bufs[n].len());
                        bufs[n][..len].copy_from_slice(&pkt[..len]);
                        meta[n] = RecvMeta {
                            addr: vaddr,
                            len,
                            stride: len,
                            ecn: None,
                            dst_ip: None,
                        };
                        n += 1;
                    }
                    Poll::Ready(None) | Poll::Pending => break,
                }
            }
        }

        // Scratch buffer only used if a `0x1A` relay header needs stripping or `bufs[n]` holds raw UDP read.
        let mut scratch = [0u8; 2048];
        while n < cap {
            let mut rbuf = ReadBuf::new(&mut scratch);
            match self.sock.poll_recv_from(cx, &mut rbuf) {
                Poll::Ready(Ok(peer)) => {
                    let pkt = rbuf.filled();
                    if pkt.is_empty() {
                        continue;
                    }
                    // Branch 1: `0x19 'NYA'` signaling / P2P probe -> divert to background subscribers.
                    if is_signal_packet(pkt) {
                        let _ = self.signal_tx.send((canonical_addr(peer), pkt.to_vec()));
                        continue;
                    }
                    // Branch 2: `0x1A` blind UDP relay packet -> strip 9B header & map virtual peer addr.
                    if is_relay_data_packet(pkt) {
                        if let Some((sid, quic_payload)) = decode_relay_data(pkt) {
                            if let Some(vaddr) =
                                self.resolve_inbound_relay_virtual(canonical_addr(peer), sid)
                            {
                                let len = quic_payload.len().min(bufs[n].len());
                                bufs[n][..len].copy_from_slice(&quic_payload[..len]);
                                meta[n] = RecvMeta {
                                    addr: vaddr,
                                    len,
                                    stride: len,
                                    ecn: None,
                                    dst_ip: None,
                                };
                                n += 1;
                            }
                        }
                        continue;
                    }
                    // Branch 3: Standard QUIC packet (`0x40..=0xFF`) -> pass straight to `quinn`.
                    let wire_peer = match peer {
                        SocketAddr::V6(mut v6)
                            if v6.ip().to_ipv4_mapped().is_none()
                                && (v6.ip().segments()[0] & 0xffc0) != 0xfe80 =>
                        {
                            v6.set_scope_id(0);
                            SocketAddr::V6(v6)
                        }
                        other => other,
                    };
                    let len = pkt.len().min(bufs[n].len());
                    bufs[n][..len].copy_from_slice(&pkt[..len]);
                    meta[n] = RecvMeta {
                        addr: wire_peer,
                        len,
                        stride: len,
                        ecn: None,
                        dst_ip: None,
                    };
                    n += 1;
                }
                Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::ConnectionReset => {
                    // Windows Winsock ICMP Port Unreachable (10054) from UDP hole-punch probes: ignore.
                    continue;
                }
                Poll::Ready(Err(e)) => {
                    if n > 0 {
                        return Poll::Ready(Ok(n));
                    }
                    return Poll::Ready(Err(e));
                }
                Poll::Pending => break,
            }
        }

        if n > 0 {
            Poll::Ready(Ok(n))
        } else {
            Poll::Pending
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn may_fragment(&self) -> bool {
        // `MuxUdpSocket` uses a standard cross-platform UDP socket without `IP_DONTFRAGMENT`
        // and prepends a 9-byte `0x1A` header on relayed packets. Returning `true` disables
        // `quinn` PMTUD probes up to 1452 bytes that would otherwise silently IP-fragment.
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dual_stack_and_ipv4_wire_addr_normalization() {
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:47100".parse().unwrap();
        let plain_v4: SocketAddr = "127.0.0.1:47100".parse().unwrap();
        let global_v6: SocketAddr = "[240e:3b0:1234::1]:47100".parse().unwrap();

        assert_eq!(canonical_addr(mapped), plain_v4);
        assert_eq!(canonical_addr(global_v6), global_v6);

        let mux_v4 = MuxUdpSocket::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        assert!(!mux_v4.supports_ipv6());
        assert!(mux_v4.can_reach(plain_v4));
        assert!(mux_v4.can_reach(mapped));
        assert!(!mux_v4.can_reach(global_v6));

        // Sending to an IPv4-mapped V6 address from an IPv4 socket must unwrap cleanly without EINVAL!
        let peer_v4 = MuxUdpSocket::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let _ep = peer_v4.client_endpoint().unwrap();
        let peer_mapped = SocketAddr::new(
            IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
            peer_v4.local_socket_addr().port(),
        );
        let mut rx = peer_v4.subscribe_signals();
        let pkt = nya_relay_proto::encode_direct_frame(&nya_relay_proto::DirectFrame::NatProbe {
            nonce: [7u8; 12],
        });
        mux_v4.send_signal(&pkt, peer_mapped).await.unwrap();
        let (src, got) = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(src, mux_v4.local_socket_addr());
        assert_eq!(got, pkt);

        // Sending pure IPv6 on an IPv4-bound socket returns AddrNotAvailable cleanly.
        assert_eq!(
            mux_v4.send_signal(&pkt, global_v6).await.unwrap_err().kind(),
            io::ErrorKind::AddrNotAvailable
        );
    }
}
