//! Unified multi-path client connector (`connect_smart`) and zero-knowledge
//! online device discovery query (`query_relays_and_discovery`).
//!
//! Shared across Windows, macOS, and Android clients.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use nya_relay_proto::{
    encode_direct_frame, encode_signal_msg, is_lan_ip, parse_wire_frame, unix_now_secs,
    verify_and_decode_auth, with_default_port, DirectFrame, DiscoveryCrypto, NatHint,
    RelayNodeConfig, RelayNodeStatus, RouteMode, SignalMsg, WireFrame, DEFAULT_RELAY_PORT,
    TCP_SIGNAL_PREAMBLE,
};
use quinn::{Connection, Endpoint};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::endpoint::{connect as quic_connect, resolve_all, resolve_prefer_ipv4};
use crate::identity::{Fingerprint, Identity};
use crate::mux::{canonical_addr, MuxUdpSocket, PathKind};
use crate::relay_host::{
    is_global_unicast_ipv6, local_lan_addrs, local_p2p_addrs, public_unicast_ipv4,
    same_lan_neighborhood, sequential_neighbor_addrs, RelayTcpConn,
};
use crate::tcptunnel;

/// Prefix used on `HostEntry.address` for devices saved purely by `Fingerprint` (no manual IP).
pub const FP_ADDR_PREFIX: &str = "fp:";

/// Tier 1 head-start given to configured/cached direct IPs in `RouteMode::Auto`
/// (LAN connections complete in ~5–15ms, deterministically winning before any relay packet is sent).
const DIRECT_HEAD_START: Duration = Duration::from_millis(120);
/// Fast relay fallback delay when both peers are behind Symmetric NAT (or one is TCP-only).
const SYMMETRIC_FAST_RELAY_DELAY: Duration = Duration::from_millis(300);
/// Normal hole-punching window before falling back to blind relay allocation.
const RELAY_FALLBACK_DELAY: Duration = Duration::from_millis(2200);
/// Direct UDP vs Direct TCP head-start when `TransportPref::Auto` is used without relays.
const DIRECT_TCP_HEAD_START: Duration = Duration::from_millis(2200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportPref {
    Auto { prefer_tcp: bool },
    Udp,
    Tcp,
}

impl TransportPref {
    pub fn from_setting(s: &str, prefer_tcp: bool) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "udp" => Self::Udp,
            "tcp" => Self::Tcp,
            _ => Self::Auto { prefer_tcp },
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnectPlan {
    /// Manual address string (may be empty, `"fp:..."`, or comma-separated `"192.168.1.20, ddns:47100"`),
    /// plus any pairing-link candidate addresses or cached `last_direct_addr`.
    pub direct_targets: Vec<String>,
    /// Target host's certificate fingerprint (required for P2P hole-punching & relay).
    pub pinned: Option<Fingerprint>,
    /// Configured `nya-relay` nodes.
    pub relays: Vec<RelayNodeConfig>,
    /// Routing strategy (`Auto` / `Direct` / `P2p` / `Relay`).
    pub route_mode: RouteMode,
    /// Optional preferred relay server (`host` or `host:port`); empty/None = auto (lowest RTT).
    pub preferred_relay: Option<String>,
    /// Underlying UDP/TCP transport preference.
    pub transport: TransportPref,
}

pub struct OpenedSession {
    pub endpoint: Endpoint,
    pub conn: Connection,
    pub path: PathKind,
    /// Real direct/LAN `SocketAddr` when connected directly (so callers can cache `last_direct_addr`).
    pub direct_addr: Option<SocketAddr>,
    /// Keeps an active TCP relay transport alive for the lifetime of the QUIC connection.
    pub keepalive: Option<Arc<dyn Send + Sync>>,
    /// Non-empty when P2P hole-punching failed and the session fell back to a relay node.
    pub p2p_fallback_notice: Option<String>,
}

/// Format a placeholder address key for a host that only has a `Fingerprint` and no static IP.
pub fn format_fp_address(fp: &Fingerprint) -> String {
    format!("{FP_ADDR_PREFIX}{}", fp.short())
}

/// True if `addr` is a `fp:...` placeholder rather than a network hostname/IP.
pub fn is_fp_address(addr: &str) -> bool {
    addr.trim().to_ascii_lowercase().starts_with(FP_ADDR_PREFIX)
}

/// Split a user's single address input field (supporting comma/semicolon separation) into clean
/// network target strings, ignoring `fp:...` placeholders. Also extracts a full 64-hex fingerprint
/// if the user pasted `fp:<64-hex>` directly into Quick Connect.
pub fn split_direct_targets(raw: &str) -> (Vec<String>, Option<Fingerprint>) {
    let trimmed = raw.trim();
    if is_fp_address(trimmed) {
        let rest = trimmed[FP_ADDR_PREFIX.len()..].trim();
        let fp = Fingerprint::from_hex(rest);
        return (Vec::new(), fp);
    }
    if let Some(fp) = Fingerprint::from_hex(trimmed) {
        return (Vec::new(), Some(fp));
    }
    let list: Vec<String> = trimmed
        .split([',', '，', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_fp_address(s))
        .map(ToOwned::to_owned)
        .collect();
    (list, None)
}

async fn resolve_and_rank_targets(targets: &[String], default_port: u16) -> Vec<SocketAddr> {
    let mut set = tokio::task::JoinSet::new();
    for t in targets {
        let t = t.clone();
        set.spawn(async move {
            tokio::task::spawn_blocking(move || resolve_all(&t, default_port))
                .await
                .ok()
                .and_then(|r| r.ok())
        });
    }
    let mut lan = Vec::new();
    let mut wan = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some(list)) = res {
            for sa in list {
                let sa = canonical_addr(sa);
                if is_lan_ip(sa.ip()) {
                    if !lan.contains(&sa) {
                        lan.push(sa);
                    }
                } else if !wan.contains(&sa) {
                    wan.push(sa);
                }
            }
        }
    }
    lan.extend(wan);
    lan
}

/// True for RFC 2544 `198.18.0.0/15` (used by `MuxUdpSocket` virtual relay peers and
/// proxy tools' TUN Fake-IPs like Clash/Mihomo); never cache these as `last_direct_addr`.
fn is_virtual_or_fake_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 198 && (o[1] & 0xfe) == 18
        }
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .is_some_and(|v4| is_virtual_or_fake_ip(std::net::IpAddr::V4(v4))),
    }
}

async fn try_direct_udp(
    mux: Arc<MuxUdpSocket>,
    ep: Endpoint,
    addr: SocketAddr,
    id: Identity,
    pinned: Option<Fingerprint>,
    path: PathKind,
) -> Result<OpenedSession> {
    let wire_dst = mux.connect_addr(addr);
    let conn = tokio::time::timeout(
        Duration::from_secs(6),
        quic_connect(&ep, wire_dst, &id, pinned),
    )
    .await
    .map_err(|_| anyhow!("UDP 连接 {addr} 超时"))??;
    let canon = canonical_addr(addr);
    let direct_addr = (matches!(path, PathKind::DirectUdp) && !is_virtual_or_fake_ip(canon.ip()))
        .then_some(canon);
    Ok(OpenedSession {
        endpoint: ep,
        conn,
        path,
        direct_addr,
        keepalive: None,
        p2p_fallback_notice: None,
    })
}

async fn try_direct_tcp(
    addr: SocketAddr,
    id: Identity,
    pinned: Option<Fingerprint>,
) -> Result<OpenedSession> {
    let ep = tcptunnel::client_endpoint(addr).await?;
    let conn = tokio::time::timeout(Duration::from_secs(7), quic_connect(&ep, addr, &id, pinned))
        .await
        .map_err(|_| anyhow!("TCP 连接 {addr} 超时"))??;
    let canon = canonical_addr(addr);
    Ok(OpenedSession {
        endpoint: ep,
        conn,
        path: PathKind::DirectTcp,
        direct_addr: (!is_virtual_or_fake_ip(canon.ip())).then_some(canon),
        keepalive: None,
        p2p_fallback_notice: None,
    })
}

#[derive(Clone)]
struct ResolvedRelay {
    cfg: RelayNodeConfig,
    server_label: String,
    addr: SocketAddr,
}

async fn resolve_usable_relays(relays: &[RelayNodeConfig]) -> Vec<ResolvedRelay> {
    let mut set = tokio::task::JoinSet::new();
    for r in relays.iter().filter(|r| r.is_usable()).cloned() {
        set.spawn(async move {
            let label = r.normalized_server();
            let l2 = label.clone();
            let addr =
                tokio::task::spawn_blocking(move || resolve_prefer_ipv4(&l2, DEFAULT_RELAY_PORT))
                    .await
                    .ok()
                    .and_then(|res| res.ok())?;
            Some(ResolvedRelay {
                cfg: r,
                server_label: label,
                addr: canonical_addr(addr),
            })
        });
    }
    let mut out = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some(item)) = res {
            out.push(item);
        }
    }
    out
}

async fn try_udp_relay_once(
    mux: &Arc<MuxUdpSocket>,
    ep: &Endpoint,
    relay: &ResolvedRelay,
    target_fp: Fingerprint,
    id: &Identity,
    token: &str,
    req_id: u64,
    client_fp: [u8; 32],
) -> std::result::Result<OpenedSession, (bool, anyhow::Error)> {
    mux.allow_relay_peer(relay.addr, relay.server_label.clone(), None);
    let mut rx = mux.subscribe_signals();
    let alloc_pkt = encode_signal_msg(
        token,
        &SignalMsg::RelayAllocate {
            req_id,
            target_fp: target_fp.0,
            client_fp,
            prefer_tcp: false,
        },
    );
    mux.send_signal(&alloc_pkt, relay.addr)
        .await
        .map_err(|e| (false, anyhow!("中继 {} UDP 发送失败：{e}", relay.server_label)))?;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
    let mut ready_session = None;
    while let Ok(Ok((peer, raw))) = tokio::time::timeout_at(deadline, rx.recv()).await {
        if peer != relay.addr {
            continue;
        }
        if let Ok(WireFrame::AuthRaw {
            unix_sec,
            nonce,
            mac,
            body,
        }) = parse_wire_frame(&raw)
        {
            if let Ok((
                _,
                SignalMsg::RelayReady {
                    req_id: r,
                    ok,
                    session_id,
                    relay_cap_kbps,
                    message,
                },
            )) = verify_and_decode_auth([token], unix_now_secs(), unix_sec, &nonce, &mac, body)
            {
                if r == req_id {
                    if !ok {
                        return Err((true, anyhow!("中继 {}：{}", relay.server_label, message)));
                    }
                    ready_session = Some((session_id, relay_cap_kbps));
                    break;
                }
            }
        }
    }

    let Some((sid, cap_kbps)) = ready_session else {
        return Err((false, anyhow!("中继 {} UDP 无响应", relay.server_label)));
    };
    let cap_opt = (cap_kbps > 0).then_some(cap_kbps);
    let vaddr = mux.register_udp_relay_session(
        sid,
        relay.addr,
        relay.server_label.clone(),
        cap_opt,
    );
    let conn = tokio::time::timeout(
        Duration::from_secs(7),
        quic_connect(ep, vaddr, id, Some(target_fp)),
    )
    .await
    .map_err(|_| (false, anyhow!("通过中继 {} (UDP) 握手超时", relay.server_label)))?
    .map_err(|e| (false, e))?;

    Ok(OpenedSession {
        endpoint: ep.clone(),
        conn,
        path: PathKind::RelayedUdp {
            relay: relay.server_label.clone(),
            max_kbps: cap_opt,
        },
        direct_addr: None,
        keepalive: None,
        p2p_fallback_notice: None,
    })
}

async fn try_tcp_relay_once(
    mux: &Arc<MuxUdpSocket>,
    ep: &Endpoint,
    relay: &ResolvedRelay,
    target_fp: Fingerprint,
    id: &Identity,
    token: &str,
    req_id: u64,
    client_fp: [u8; 32],
) -> std::result::Result<OpenedSession, (bool, anyhow::Error)> {
    let mut tcp_conn = RelayTcpConn::connect(relay.addr, mux.clone())
        .await
        .map_err(|e| (false, e))?;
    let alloc_pkt = encode_signal_msg(
        token,
        &SignalMsg::RelayAllocate {
            req_id,
            target_fp: target_fp.0,
            client_fp,
            prefer_tcp: true,
        },
    );
    if !tcp_conn.send_control(alloc_pkt) {
        return Err((false, anyhow!("中继 {} TCP 发送失败", relay.server_label)));
    }
    let raw = tokio::time::timeout(Duration::from_secs(3), tcp_conn.sig_rx.recv())
        .await
        .map_err(|_| (false, anyhow!("中继 {} TCP 响应超时", relay.server_label)))?
        .ok_or_else(|| (false, anyhow!("中继 {} TCP 连接已关闭", relay.server_label)))?;

    let WireFrame::AuthRaw {
        unix_sec,
        nonce,
        mac,
        body,
    } = parse_wire_frame(&raw).map_err(|e| (false, e.into()))?
    else {
        return Err((false, anyhow!("中继响应格式错误")));
    };
    let (
        _,
        SignalMsg::RelayReady {
            ok,
            session_id,
            relay_cap_kbps,
            message,
            ..
        },
    ) = verify_and_decode_auth([token], unix_now_secs(), unix_sec, &nonce, &mac, body)
        .map_err(|e| (true, e.into()))?
    else {
        return Err((false, anyhow!("中继未返回 RelayReady")));
    };
    if !ok {
        return Err((true, anyhow!("中继 {}：{}", relay.server_label, message)));
    }
    let cap_opt = (relay_cap_kbps > 0).then_some(relay_cap_kbps);
    let vaddr = mux.register_tcp_relay_session(
        session_id,
        tcp_conn.tx.clone(),
        tcp_conn.queued.clone(),
        relay.server_label.clone(),
        cap_opt,
    );
    let keepalive: Arc<dyn Send + Sync> = Arc::new(tcp_conn);
    let conn = tokio::time::timeout(
        Duration::from_secs(7),
        quic_connect(ep, vaddr, id, Some(target_fp)),
    )
    .await
    .map_err(|_| (false, anyhow!("通过中继 {} (TCP) 握手超时", relay.server_label)))?
    .map_err(|e| (false, e))?;

    Ok(OpenedSession {
        endpoint: ep.clone(),
        conn,
        path: PathKind::RelayedTcp {
            relay: relay.server_label.clone(),
            max_kbps: cap_opt,
        },
        direct_addr: None,
        keepalive: Some(keepalive),
        p2p_fallback_notice: None,
    })
}

/// Allocate a blind relay channel (`0x1A` UDP or `NYARLY1` TCP depending on `transport`) on `relay`
/// and complete the QUIC handshake.
async fn try_relay_via_node(
    mux: Arc<MuxUdpSocket>,
    ep: Endpoint,
    relay: ResolvedRelay,
    target_fp: Fingerprint,
    id: Identity,
    transport: TransportPref,
) -> Result<OpenedSession> {
    let token = relay.cfg.token.trim().to_owned();
    let req_id = rand::thread_rng().next_u64().max(1);
    let client_fp = id.fingerprint().0;

    match transport {
        TransportPref::Udp => try_udp_relay_once(
            &mux, &ep, &relay, target_fp, &id, &token, req_id, client_fp,
        )
        .await
        .map_err(|(_, e)| e),

        TransportPref::Tcp => try_tcp_relay_once(
            &mux, &ep, &relay, target_fp, &id, &token, req_id, client_fp,
        )
        .await
        .map_err(|(_, e)| e),

        TransportPref::Auto { prefer_tcp: false } => {
            match try_udp_relay_once(
                &mux, &ep, &relay, target_fp, &id, &token, req_id, client_fp,
            )
            .await
            {
                Ok(s) => Ok(s),
                Err((true, fatal)) => Err(fatal),
                Err((false, _)) => {
                    let req2 = rand::thread_rng().next_u64().max(1);
                    try_tcp_relay_once(
                        &mux, &ep, &relay, target_fp, &id, &token, req2, client_fp,
                    )
                    .await
                    .map_err(|(_, e)| e)
                }
            }
        }

        TransportPref::Auto { prefer_tcp: true } => {
            match try_tcp_relay_once(
                &mux, &ep, &relay, target_fp, &id, &token, req_id, client_fp,
            )
            .await
            {
                Ok(s) => Ok(s),
                Err((true, fatal)) => Err(fatal),
                Err((false, _)) => {
                    let req2 = rand::thread_rng().next_u64().max(1);
                    try_udp_relay_once(
                        &mux, &ep, &relay, target_fp, &id, &token, req2, client_fp,
                    )
                    .await
                    .map_err(|(_, e)| e)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum PunchEvent {
    /// Received `PunchAck` to our outbound `PunchProbe`: bidirectional reachability is proven.
    Ack(SocketAddr),
    /// Received inbound `PunchProbe` from host (and replied with `PunchAck`).
    Probe { peer: SocketAddr, req_id: u64 },
}

fn spawn_client_probe_burst(
    mux: Arc<MuxUdpSocket>,
    target: SocketAddr,
    req_id: u64,
    client_fp: [u8; 32],
    spray_neighbors: Vec<SocketAddr>,
    host_is_sym: bool,
    rounds: u16,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        for seq in 0..rounds {
            let pkt = encode_direct_frame(&DirectFrame::PunchProbe {
                req_id,
                sender_fp: client_fp,
                seq,
            });
            let _ = mux.send_signal(&pkt, target).await;
            if !spray_neighbors.is_empty()
                && (host_is_sym || seq >= 2)
                && (1..=4).contains(&seq)
            {
                for &nb in &spray_neighbors {
                    mux.mark_hole_punched(nb);
                    let _ = mux.send_signal(&pkt, nb).await;
                }
            }
            let gap = if seq < 4 {
                Duration::from_millis(25)
            } else {
                Duration::from_millis(90)
            };
            tokio::time::sleep(gap).await;
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn format_p2p_fallback_notice(
    relay_short_label: &str,
    saw_relay_snat: bool,
    online_relays: &[(u128, ResolvedRelay, NatHint)],
    has_viable_punch_path: bool,
    has_global_v6_candidate: bool,
    client_is_sym: bool,
    received_any_peer_udp: bool,
) -> String {
    let reason = if online_relays.is_empty() {
        "（本机当前网络 UDP 访问受限）"
    } else if saw_relay_snat && !has_viable_punch_path {
        "（中继节点观测到容器内网地址，请为中继开启 host 网络）"
    } else if online_relays
        .iter()
        .all(|(_, _, h)| *h == NatHint::TcpOnly)
        && !has_global_v6_candidate
    {
        "（被控端至中继 UDP 受限，当前仅 TCP 在线）"
    } else if !has_global_v6_candidate
        && client_is_sym
        && online_relays
            .iter()
            .all(|(_, _, h)| matches!(h, NatHint::Symmetric | NatHint::TcpOnly))
    {
        "（两端均为对称型 NAT 且无公网 IPv6）"
    } else if received_any_peer_udp {
        "（直连 UDP 握手丢包或被防火墙拦截）"
    } else if saw_relay_snat {
        "（部分中继未开 host 网络，且跨网 UDP 被拦截）"
    } else {
        "（跨网 UDP 被运营商 NAT 或企业防火墙拦截）"
    };
    format!("P2P 打洞未通{reason}，已自动退回{relay_short_label}")
}

/// Multi-path smart connector with deterministic tiered priority and user-selectable `RouteMode`.
pub async fn connect_smart(plan: ConnectPlan, id: &Identity) -> Result<OpenedSession> {
    // Bind a dual-stack `[::]:0` MuxUdpSocket (falls back to `0.0.0.0:0` on IPv4-only kernels).
    let mux = match MuxUdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0).into()) {
        Ok(m) => m,
        Err(_) => MuxUdpSocket::bind("0.0.0.0:0".parse().unwrap())?,
    };
    let ep = mux.client_endpoint()?;

    let mut clean_direct = Vec::new();
    let mut inferred_fp = plan.pinned;
    for raw in &plan.direct_targets {
        let (parts, fp_opt) = split_direct_targets(raw);
        if inferred_fp.is_none() {
            inferred_fp = fp_opt;
        }
        for p in parts {
            if !clean_direct.contains(&p) {
                clean_direct.push(p);
            }
        }
    }

    let direct_addrs = if matches!(plan.route_mode, RouteMode::P2p | RouteMode::Relay)
        || clean_direct.is_empty()
    {
        Vec::new()
    } else {
        resolve_and_rank_targets(&clean_direct, nya_proto::DEFAULT_PORT).await
    };

    let relays = if matches!(plan.route_mode, RouteMode::Direct) || inferred_fp.is_none() {
        Vec::new()
    } else {
        resolve_usable_relays(&plan.relays).await
    };

    if direct_addrs.is_empty() && relays.is_empty() {
        if plan.route_mode == RouteMode::Direct {
            bail!("未填写有效的直连地址（当前连接模式设为“仅直连 IP”）");
        }
        if inferred_fp.is_none() {
            bail!("该设备尚未配对（缺少设备证书指纹 ID）且无可用直连 IP");
        }
        bail!("没有可用的直连地址，且未配置可用的中继节点");
    }

    let mut tasks = tokio::task::JoinSet::<Result<OpenedSession>>::new();
    let mut errors: Vec<String> = Vec::new();

    let preferred_relay_norm = plan
        .preferred_relay
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| with_default_port(s, DEFAULT_RELAY_PORT));
    let matches_preferred = |r: &ResolvedRelay, pref: &str| {
        r.server_label.eq_ignore_ascii_case(pref) || r.cfg.server.trim().eq_ignore_ascii_case(pref)
    };

    // ---- Mode: Force Relay Only ---------------------------------------------
    if plan.route_mode == RouteMode::Relay {
        let Some(target_fp) = inferred_fp else {
            bail!("强制中继模式需要已配对的设备指纹 ID");
        };
        if relays.is_empty() {
            bail!("未配置可用的中继服务器");
        }
        let target_relays: Vec<ResolvedRelay> = if let Some(ref pref) = preferred_relay_norm {
            let matched: Vec<_> = relays
                .into_iter()
                .filter(|r| matches_preferred(r, pref))
                .collect();
            if matched.is_empty() {
                bail!("指定的中继服务器 {pref} 未启用或无法解析");
            }
            matched
        } else {
            relays
        };
        for r in target_relays {
            let (m, e, id_c, tr) = (mux.clone(), ep.clone(), id.clone(), plan.transport);
            tasks.spawn(async move { try_relay_via_node(m, e, r, target_fp, id_c, tr).await });
        }
        while let Some(joined) = tasks.join_next().await {
            if let Ok(res) = joined {
                match res {
                    Ok(win) => {
                        tasks.abort_all();
                        return Ok(win);
                    }
                    Err(e) => errors.push(format!("{e:#}")),
                }
            }
        }
        bail!("中继连接失败：{}", errors.join("；"));
    }

    // ---- Tier 1: Direct / LAN IP (with 120ms deterministic priority window) --
    let prefer_direct_tcp = matches!(
        plan.transport,
        TransportPref::Tcp | TransportPref::Auto { prefer_tcp: true }
    );
    let mut pending_direct_tcp = Vec::new();
    let mut udp_race_tasks = tokio::task::JoinSet::<Result<OpenedSession>>::new();

    if !direct_addrs.is_empty() {
        for &addr in &direct_addrs {
            if prefer_direct_tcp || !mux.can_reach(addr) {
                let id_c = id.clone();
                tasks.spawn(async move { try_direct_tcp(addr, id_c, inferred_fp).await });
                if prefer_direct_tcp
                    && mux.can_reach(addr)
                    && matches!(plan.transport, TransportPref::Auto { .. })
                {
                    pending_direct_tcp.push((addr, false)); // false = delayed UDP backup
                }
            } else {
                let (m, e, id_c) = (mux.clone(), ep.clone(), id.clone());
                udp_race_tasks.spawn(async move {
                    try_direct_udp(m, e, addr, id_c, inferred_fp, PathKind::DirectUdp).await
                });
                if matches!(plan.transport, TransportPref::Auto { .. }) {
                    pending_direct_tcp.push((addr, true)); // true = delayed TCP backup
                }
            }
        }

        // Wait up to 120ms (or full completion if `Direct` only and no relays) so LAN always wins cleanly!
        if !relays.is_empty() {
            let tier1_deadline = tokio::time::Instant::now() + DIRECT_HEAD_START;
            loop {
                if tasks.is_empty() && udp_race_tasks.is_empty() {
                    break;
                }
                let next_res = tokio::select! {
                    Some(r) = tasks.join_next(), if !tasks.is_empty() => Some(r),
                    Some(r) = udp_race_tasks.join_next(), if !udp_race_tasks.is_empty() => Some(r),
                    _ = tokio::time::sleep_until(tier1_deadline) => None,
                };
                match next_res {
                    Some(Ok(Ok(win))) => {
                        tasks.abort_all();
                        udp_race_tasks.abort_all();
                        return Ok(win);
                    }
                    Some(Ok(Err(e))) => errors.push(format!("{e:#}")),
                    Some(Err(_)) => {}
                    None => break,
                }
            }
        }
    }

    // ---- Pure Direct Mode (or unpinned first-time IP connection) ------------
    if relays.is_empty() {
        if !pending_direct_tcp.is_empty() {
            let head_deadline = tokio::time::Instant::now() + DIRECT_TCP_HEAD_START;
            loop {
                if tasks.is_empty() && udp_race_tasks.is_empty() {
                    break;
                }
                let next_res = tokio::select! {
                    Some(r) = tasks.join_next(), if !tasks.is_empty() => Some(r),
                    Some(r) = udp_race_tasks.join_next(), if !udp_race_tasks.is_empty() => Some(r),
                    _ = tokio::time::sleep_until(head_deadline) => None,
                };
                match next_res {
                    Some(Ok(Ok(win))) => {
                        tasks.abort_all();
                        udp_race_tasks.abort_all();
                        return Ok(win);
                    }
                    Some(Ok(Err(e))) => errors.push(format!("{e:#}")),
                    Some(Err(_)) => {}
                    None => break,
                }
            }
            for (addr, is_tcp) in pending_direct_tcp.drain(..) {
                let id_c = id.clone();
                if is_tcp {
                    tasks.spawn(async move { try_direct_tcp(addr, id_c, inferred_fp).await });
                } else {
                    let (m, e) = (mux.clone(), ep.clone());
                    udp_race_tasks.spawn(async move {
                        try_direct_udp(m, e, addr, id_c, inferred_fp, PathKind::DirectUdp).await
                    });
                }
            }
        }
        while !tasks.is_empty() || !udp_race_tasks.is_empty() {
            let joined = tokio::select! {
                Some(r) = tasks.join_next(), if !tasks.is_empty() => r,
                Some(r) = udp_race_tasks.join_next(), if !udp_race_tasks.is_empty() => r,
            };
            if let Ok(res) = joined {
                match res {
                    Ok(win) => {
                        tasks.abort_all();
                        udp_race_tasks.abort_all();
                        return Ok(win);
                    }
                    Err(e) => errors.push(format!("{e:#}")),
                }
            }
        }
        bail!("连接失败：{}", errors.join("；"));
    }

    // ---- Tier 2: Multi-Relay P2P UDP Hole Punching --------------------------
    let target_fp = inferred_fp.expect("checked relays require inferred_fp");
    let client_fp = id.fingerprint().0;
    let mux_local = mux.local_socket_addr();
    let client_p2p_addrs = local_p2p_addrs(mux_local, mux_local.port());
    let client_lan_only = local_lan_addrs(mux_local.port());

    // When `preferred_relay` matches one or more configured relays, punch via those preferred
    // relay(s) first so an unrelated broken/SNAT relay node never interferes; remaining relays
    // are still kept for Tier 3 relay failover.
    let punch_relays: Vec<ResolvedRelay> = if let Some(ref pref) = preferred_relay_norm {
        let matched: Vec<_> = relays
            .iter()
            .filter(|r| matches_preferred(r, pref))
            .cloned()
            .collect();
        if matched.is_empty() {
            relays.clone()
        } else {
            matched
        }
    } else {
        relays.clone()
    };

    // Assign a distinct `req_id` per relay so Host `mark_punch_req` never drops a second relay's
    // `PunchNotify` (which may carry a non-SNAT'd public IP or distinct path).
    let mut relay_req_ids: HashMap<SocketAddr, u64> = HashMap::with_capacity(punch_relays.len());
    let mut valid_req_ids: HashSet<u64> = HashSet::with_capacity(punch_relays.len().max(1));
    for r in &punch_relays {
        let rid = loop {
            let v = rand::thread_rng().next_u64();
            if v != 0 && !valid_req_ids.contains(&v) {
                break v;
            }
        };
        relay_req_ids.insert(r.addr, rid);
        valid_req_ids.insert(rid);
    }
    let fallback_req_id = valid_req_ids
        .iter()
        .copied()
        .next()
        .unwrap_or_else(|| rand::thread_rng().next_u64().max(1));

    let mut online_relays: Vec<(u128, ResolvedRelay, NatHint)> = Vec::new();
    let mut client_observed_ports: HashMap<Ipv4Addr, u16> = HashMap::new();
    let mut spawned_addrs: Vec<SocketAddr> = direct_addrs.clone();
    let mut probed_peers: HashSet<SocketAddr> = HashSet::new();
    let mut probe_hits: HashMap<SocketAddr, u32> = HashMap::new();
    let mut received_any_peer_udp = false;
    let mut saw_relay_snat = false;
    let mut has_viable_punch_path = false;
    let mut has_global_v6_candidate = false;

    // Answer incoming `PunchProbe` from host with `PunchAck` + forward `PunchEvent`s to `'race` loop.
    let (punch_hit_tx, mut punch_hit_rx) = tokio::sync::mpsc::unbounded_channel::<PunchEvent>();
    let punch_responder = {
        let mux_r = mux.clone();
        let hit_tx = punch_hit_tx.clone();
        let req_set = valid_req_ids;
        let mut rx = mux.subscribe_signals();
        tokio::spawn(async move {
            while let Ok((peer, raw)) = rx.recv().await {
                match parse_wire_frame(&raw) {
                    Ok(WireFrame::Direct(DirectFrame::PunchProbe {
                        req_id: r,
                        sender_fp,
                        seq,
                    })) if req_set.contains(&r) || sender_fp == target_fp.0 => {
                        mux_r.mark_hole_punched(peer);
                        let ack = encode_direct_frame(&DirectFrame::PunchAck {
                            req_id: r,
                            responder_fp: client_fp,
                            seq,
                        });
                        let _ = mux_r.send_signal(&ack, peer).await;
                        let _ = hit_tx.send(PunchEvent::Probe { peer, req_id: r });
                    }
                    Ok(WireFrame::Direct(DirectFrame::PunchAck {
                        req_id: r,
                        responder_fp,
                        ..
                    })) if req_set.contains(&r) || responder_fp == target_fp.0 => {
                        mux_r.mark_hole_punched(peer);
                        let _ = hit_tx.send(PunchEvent::Ack(peer));
                    }
                    _ => {}
                }
            }
        })
    };

    let mut sig_rx = mux.subscribe_signals();
    let punch_t0 = Instant::now();
    let punch_start_tokio = tokio::time::Instant::now();
    if !prefer_direct_tcp {
        for r in &punch_relays {
            let rid = relay_req_ids.get(&r.addr).copied().unwrap_or(fallback_req_id);
            mux.allow_relay_peer(r.addr, r.server_label.clone(), None);
            let pkt = encode_signal_msg(
                r.cfg.token.trim(),
                &SignalMsg::PunchRequest {
                    req_id: rid,
                    target_fp: target_fp.0,
                    client_fp,
                    client_lan_addrs: client_p2p_addrs.clone(),
                    client_nat_hint: NatHint::Unknown,
                },
            );
            let _ = mux.send_signal(&pkt, r.addr).await;
        }
    }

    let mut relay_started = false;
    let mut tier3_at = if prefer_direct_tcp {
        punch_start_tokio
    } else {
        punch_start_tokio + RELAY_FALLBACK_DELAY
    };

    let mut probe_tasks = Vec::new();

    let result: Result<OpenedSession> = 'race: loop {
        if relay_started && tasks.is_empty() && udp_race_tasks.is_empty() {
            break 'race Err(anyhow!(
                "所有路径均无法连接（{}）",
                if errors.is_empty() {
                    "目标设备未在中继节点在线".into()
                } else {
                    errors.join("；")
                }
            ));
        }

        tokio::select! {
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Ok(res) = joined {
                    match res {
                        Ok(win) => break 'race Ok(win),
                        Err(e) => errors.push(format!("{e:#}")),
                    }
                }
            }

            Some(joined) = udp_race_tasks.join_next(), if !udp_race_tasks.is_empty() => {
                if let Ok(res) = joined {
                    match res {
                        Ok(win) => break 'race Ok(win),
                        Err(e) => errors.push(format!("{e:#}")),
                    }
                }
            }

            Some(ev) = punch_hit_rx.recv(), if !relay_started => {
                received_any_peer_udp = true;
                let (canon, ready_for_quic) = match ev {
                    PunchEvent::Ack(peer) => {
                        // `PunchAck` proves full round-trip (`Client -> Host -> Client`) reachability:
                        // launch QUIC immediately without waiting for a second packet!
                        (canonical_addr(peer), true)
                    }
                    PunchEvent::Probe { peer, req_id: r } => {
                        let canon = canonical_addr(peer);
                        // Dynamic port discovery: if Host's NAT translated its source port (`canon != host_pub_addr`),
                        // immediately probe back towards `canon` so Client's NAT pinhole opens for `canon` and
                        // elicits a `PunchAck` back from Host without deadlocking!
                        if mux.can_reach(canon) && probed_peers.insert(canon) {
                            probe_tasks.push(spawn_client_probe_burst(
                                mux.clone(),
                                canon,
                                r,
                                client_fp,
                                Vec::new(),
                                false,
                                6,
                            ));
                        }
                        let hits = {
                            let c = probe_hits.entry(canon).or_insert(0);
                            *c += 1;
                            *c
                        };
                        let needed = if is_lan_ip(canon.ip()) { 1 } else { 2 };
                        (canon, hits >= needed)
                    }
                };

                if ready_for_quic && mux.can_reach(canon) && !spawned_addrs.contains(&canon) {
                    spawned_addrs.push(canon);
                    let path = if is_lan_ip(canon.ip()) {
                        PathKind::DirectUdp
                    } else {
                        mux.mark_hole_punched(canon);
                        PathKind::HolePunchedUdp
                    };
                    let (m, e, id_c) = (mux.clone(), ep.clone(), id.clone());
                    udp_race_tasks.spawn(async move {
                        try_direct_udp(m, e, canon, id_c, Some(target_fp), path).await
                    });
                }
            }

            Ok((peer, raw)) = sig_rx.recv(), if !prefer_direct_tcp && !relay_started => {
                let Some(r_node) = punch_relays.iter().find(|r| r.addr == peer).cloned() else {
                    continue;
                };
                let Some(&expected_req_id) = relay_req_ids.get(&peer) else {
                    continue;
                };
                let Ok(WireFrame::AuthRaw { unix_sec, nonce, mac, body }) = parse_wire_frame(&raw) else {
                    continue;
                };
                let Ok((_, SignalMsg::PunchReply {
                    req_id: r,
                    found,
                    host_pub_addr,
                    host_lan_addrs,
                    host_nat_hint,
                    client_observed_addr,
                    ..
                })) = verify_and_decode_auth([r_node.cfg.token.trim()], unix_now_secs(), unix_sec, &nonce, &mac, body) else {
                    continue;
                };
                if r != expected_req_id || !found {
                    continue;
                }
                let rtt = punch_t0.elapsed().as_millis();
                if let Some(obs) = client_observed_addr {
                    let obs_c = canonical_addr(obs);
                    if !is_lan_ip(r_node.addr.ip()) && is_lan_ip(obs_c.ip()) {
                        saw_relay_snat = true;
                    }
                    if let (Some(relay_v4), Some(_obs_v4)) = (
                        public_unicast_ipv4(peer.ip()),
                        public_unicast_ipv4(obs_c.ip()),
                    ) {
                        client_observed_ports.insert(relay_v4, obs_c.port());
                    }
                }
                if !online_relays.iter().any(|(_, existing, _)| existing.addr == r_node.addr) {
                    online_relays.push((rtt, r_node.clone(), host_nat_hint));
                }

                // 1. Inspect `host_lan_addrs`:
                //    * Physical RFC 1918 LAN IPv4: probe directly in `RouteMode::Auto` ONLY when on the
                //      same local LAN neighborhood (never dial across unrelated subnets into a slow VPN).
                //    * Global Public Unicast IPv6 (`2000::/3`): punch stateful IPv6 firewall in BOTH
                //      `RouteMode::Auto` and `RouteMode::P2p` — bypasses carrier IPv4 Symmetric CGNAT!
                for lan_a in host_lan_addrs {
                    let canon = canonical_addr(lan_a);
                    if !mux.can_reach(canon) {
                        continue;
                    }
                    let same_lan = plan.route_mode == RouteMode::Auto
                        && client_lan_only
                            .iter()
                            .any(|c| same_lan_neighborhood(c.ip(), canon.ip()));
                    let is_global_v6 =
                        matches!(canon.ip(), IpAddr::V6(v6) if is_global_unicast_ipv6(v6));

                    if same_lan {
                        has_viable_punch_path = true;
                        if !spawned_addrs.contains(&canon) {
                            spawned_addrs.push(canon);
                            let (m, e, id_c) = (mux.clone(), ep.clone(), id.clone());
                            udp_race_tasks.spawn(async move {
                                try_direct_udp(m, e, canon, id_c, Some(target_fp), PathKind::DirectUdp).await
                            });
                        }
                    } else if is_global_v6 {
                        has_viable_punch_path = true;
                        has_global_v6_candidate = true;
                        mux.mark_hole_punched(canon);
                        if probed_peers.insert(canon) {
                            probe_tasks.push(spawn_client_probe_burst(
                                mux.clone(),
                                canon,
                                expected_req_id,
                                client_fp,
                                Vec::new(),
                                false,
                                15,
                            ));
                        }
                    }
                }

                // 2. Send `PunchProbe` bursts towards `host_pub_addr` (plus sequential neighbor ports
                //    `+1..+4, -1` for sequential-port-allocating Symmetric NATs).
                //    Skip bogus container internal addresses (`172.17.x.1`) when `nya-relay` is behind Docker bridge SNAT.
                if let Some(hpub) = host_pub_addr.map(canonical_addr) {
                    let is_snat = !is_lan_ip(r_node.addr.ip()) && is_lan_ip(hpub.ip());
                    if is_snat {
                        saw_relay_snat = true;
                    } else if host_nat_hint != NatHint::TcpOnly && mux.can_reach(hpub) {
                        has_viable_punch_path = true;
                        mux.mark_hole_punched(hpub);
                        if probed_peers.insert(hpub) {
                            let neighbors = sequential_neighbor_addrs(hpub);
                            probe_tasks.push(spawn_client_probe_burst(
                                mux.clone(),
                                hpub,
                                expected_req_id,
                                client_fp,
                                neighbors,
                                host_nat_hint == NatHint::Symmetric,
                                15,
                            ));
                        }
                    }
                }

                // 3. Multi-relay safe fallback timer adjustment:
                //    NEVER allow a single `TcpOnly` or SNAT'd relay to prematurely abort another
                //    healthy relay's ongoing P2P hole-punch!
                let client_is_sym = client_observed_ports.len() >= 2 && {
                    let mut it = client_observed_ports.values();
                    let first = *it.next().unwrap();
                    it.any(|&p| p != first)
                };
                if has_viable_punch_path {
                    let all_queried_replied = online_relays.len() >= punch_relays.len();
                    let all_hosts_sym_or_tcp = online_relays
                        .iter()
                        .all(|(_, _, h)| matches!(h, NatHint::Symmetric | NatHint::TcpOnly));
                    if all_queried_replied
                        && !has_global_v6_candidate
                        && all_hosts_sym_or_tcp
                        && client_is_sym
                    {
                        // Both sides are verified IPv4 Symmetric NATs with no IPv6: give 550ms for
                        // sequential neighbor-port spray (+1..+4, -1), then switch quickly to relay.
                        let fast = (punch_start_tokio + Duration::from_millis(550))
                            .max(tokio::time::Instant::now() + SYMMETRIC_FAST_RELAY_DELAY);
                        if fast < tier3_at {
                            tier3_at = fast;
                        }
                    } else {
                        tier3_at = punch_start_tokio + RELAY_FALLBACK_DELAY;
                    }
                } else if online_relays.len() >= punch_relays.len() {
                    // Every queried relay replied and ZERO viable UDP/IPv6/LAN candidates exist
                    // (e.g. host is strictly TCP-only on all relays, or all relays have Docker SNAT and no IPv6).
                    let fast = tokio::time::Instant::now() + SYMMETRIC_FAST_RELAY_DELAY;
                    if fast < tier3_at {
                        tier3_at = fast;
                    }
                }
            }

            _ = tokio::time::sleep_until(tier3_at), if !relay_started => {
                relay_started = true;
                // Hard cutoff: any direct-UDP or P2P hole-punch attempt that failed to even complete
                // handshake within `RELAY_FALLBACK_DELAY` (2.2s) is dead or severely lossy — abort it
                // immediately so a 2.5s 85%-loss zombie never beats the healthy relay fallback.
                udp_race_tasks.abort_all();
                for t in probe_tasks.drain(..) {
                    t.abort();
                }

                // Spawn delayed direct TCP/UDP backups if any.
                for (addr, is_tcp) in pending_direct_tcp.drain(..) {
                    let id_c = id.clone();
                    if is_tcp {
                        tasks.spawn(async move { try_direct_tcp(addr, id_c, Some(target_fp)).await });
                    } else if mux.can_reach(addr) {
                        // When `prefer_tcp` is active (`is_tcp == false`), give TCP relay a full head-start
                        // before trying UDP direct backup.
                        let (m, e) = (mux.clone(), ep.clone());
                        tasks.spawn(async move {
                            tokio::time::sleep(DIRECT_TCP_HEAD_START).await;
                            try_direct_udp(m, e, addr, id_c, Some(target_fp), PathKind::DirectUdp).await
                        });
                    }
                }

                // Sort candidate relays: online relays by lowest RTT first, then remaining relays (in case UDP to relay was blocked so PunchReply never came back!).
                online_relays.sort_by_key(|(rtt, _, _)| *rtt);
                let mut ordered_relays: Vec<ResolvedRelay> =
                    online_relays.iter().map(|(_, r, _)| r.clone()).collect();
                for r in &relays {
                    if !ordered_relays.iter().any(|x| x.addr == r.addr) {
                        ordered_relays.push(r.clone());
                    }
                }
                if let Some(ref pref) = preferred_relay_norm {
                    if let Some(pos) = ordered_relays.iter().position(|r| matches_preferred(r, pref))
                    {
                        let chosen = ordered_relays.remove(pos);
                        ordered_relays.insert(0, chosen);
                    }
                }

                for (idx, r) in ordered_relays.into_iter().enumerate() {
                    let (m, e, id_c, tr) = (mux.clone(), ep.clone(), id.clone(), plan.transport);
                    tasks.spawn(async move {
                        if idx > 0 {
                            // Stagger secondary relay nodes by 250ms so the lowest-RTT primary wins cleanly when healthy.
                            tokio::time::sleep(Duration::from_millis(250 * idx as u64)).await;
                        }
                        try_relay_via_node(m, e, r, target_fp, id_c, tr).await
                    });
                }
            }
        }
    };

    punch_responder.abort();
    for t in probe_tasks {
        t.abort();
    }
    tasks.abort_all();
    udp_race_tasks.abort_all();

    let client_is_sym = client_observed_ports.len() >= 2 && {
        let mut it = client_observed_ports.values();
        let first = *it.next().unwrap();
        it.any(|&p| p != first)
    };
    result.map(|mut win| {
        if win.path.is_relayed() && !prefer_direct_tcp && plan.route_mode != RouteMode::Relay {
            win.p2p_fallback_notice = Some(format_p2p_fallback_notice(
                &win.path.short_label(),
                saw_relay_snat,
                &online_relays,
                has_viable_punch_path,
                has_global_v6_candidate,
                client_is_sym,
                received_any_peer_udp,
            ));
        }
        win
    })
}

// ---- Zero-knowledge online device discovery & relay health check ------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredHost {
    pub fingerprint: String,
    pub fingerprint_short: String,
    pub name: String,
    pub platform: String,
    pub lan_addrs: Vec<String>,
    pub relay: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoveryReport {
    pub relays: Vec<RelayNodeStatus>,
    /// All fingerprints (64-char hex) currently online under the user's `discovery_key`.
    pub online_fingerprints: Vec<String>,
    /// Decrypted online devices (callers filter out already-saved fingerprints to show "Discovered Online Devices").
    pub discovered: Vec<DiscoveredHost>,
}

/// Probe configured `nya-relay` nodes for RTT/health and (when `discovery_key` is non-empty)
/// fetch + end-to-end decrypt online computers belonging to the user's passphrase.
pub async fn query_relays_and_discovery(
    relays: &[RelayNodeConfig],
    discovery_key: &str,
) -> DiscoveryReport {
    let disc = DiscoveryCrypto::from_passphrase(discovery_key).map(Arc::new);
    let mut set = tokio::task::JoinSet::new();

    for (idx, node) in relays.iter().cloned().enumerate() {
        let disc_c = disc.clone();
        set.spawn(async move {
            let srv = node.normalized_server();
            if srv.is_empty() {
                return (idx, None, Vec::new());
            }
            if !node.enabled {
                return (
                    idx,
                    Some(RelayNodeStatus {
                        server: srv,
                        state: "disabled".into(),
                        rtt_ms: None,
                        message: "已停用".into(),
                    }),
                    Vec::new(),
                );
            }
            if node.token.trim().is_empty() {
                return (
                    idx,
                    Some(RelayNodeStatus {
                        server: srv,
                        state: "auth_error".into(),
                        rtt_ms: None,
                        message: "缺少访问密钥".into(),
                    }),
                    Vec::new(),
                );
            }
            let (st, hosts) = probe_one_relay(node, srv, disc_c).await;
            (idx, Some(st), hosts)
        });
    }

    let mut ordered_status: Vec<(usize, RelayNodeStatus)> = Vec::new();
    let mut by_fp: HashMap<String, DiscoveredHost> = HashMap::new();

    while let Some(res) = set.join_next().await {
        let Ok((idx, st_opt, hosts)) = res else {
            continue;
        };
        if let Some(st) = st_opt {
            ordered_status.push((idx, st));
        }
        for h in hosts {
            by_fp.entry(h.fingerprint.clone()).or_insert(h);
        }
    }

    ordered_status.sort_by_key(|(i, _)| *i);
    let mut discovered: Vec<DiscoveredHost> = by_fp.into_values().collect();
    discovered.sort_by(|a, b| a.name.cmp(&b.name));
    let online_fingerprints = discovered.iter().map(|d| d.fingerprint.clone()).collect();

    DiscoveryReport {
        relays: ordered_status.into_iter().map(|(_, s)| s).collect(),
        online_fingerprints,
        discovered,
    }
}

async fn probe_one_relay(
    node: RelayNodeConfig,
    srv: String,
    disc: Option<Arc<DiscoveryCrypto>>,
) -> (RelayNodeStatus, Vec<DiscoveredHost>) {
    let srv_lookup = srv.clone();
    let Ok(Ok(raw_addr)) =
        tokio::task::spawn_blocking(move || resolve_prefer_ipv4(&srv_lookup, DEFAULT_RELAY_PORT))
            .await
    else {
        return (
            RelayNodeStatus {
                server: srv,
                state: "offline".into(),
                rtt_ms: None,
                message: "域名解析失败".into(),
            },
            Vec::new(),
        );
    };
    let addr = canonical_addr(raw_addr);

    let token = node.token.trim().to_owned();
    let bind_any: SocketAddr = if addr.is_ipv6() {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    } else {
        "0.0.0.0:0".parse().unwrap()
    };

    let mut rtt_ms = None;
    let mut via_tcp = false;
    let mut udp_observed: Option<SocketAddr> = None;
    let mut got_list = disc.is_none();
    let mut hosts = Vec::new();

    // 1. Fast UDP probe (700ms window): measures real UDP RTT and handles single-packet ListGroupReply.
    if let Ok(sock) = tokio::net::UdpSocket::bind(bind_any).await {
        let ping_nonce = rand::thread_rng().next_u64();
        let ping_pkt = encode_signal_msg(&token, &SignalMsg::Ping { nonce: ping_nonce });
        let t0 = Instant::now();
        let _ = sock.send_to(&ping_pkt, addr).await;
        if let Some(d) = &disc {
            let list_pkt = encode_signal_msg(&token, &SignalMsg::ListGroup { group_id: d.group_id });
            let _ = sock.send_to(&list_pkt, addr).await;
        }

        let deadline = tokio::time::Instant::now() + Duration::from_millis(700);
        let mut buf = [0u8; 32768];

        while !(rtt_ms.is_some() && got_list) {
            let Ok(Ok((n, _))) = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await
            else {
                break;
            };
            let Ok(WireFrame::AuthRaw {
                unix_sec,
                nonce,
                mac,
                body,
            }) = parse_wire_frame(&buf[..n])
            else {
                continue;
            };
            let Ok((_, msg)) =
                verify_and_decode_auth([token.as_str()], unix_now_secs(), unix_sec, &nonce, &mac, body)
            else {
                continue;
            };
            match msg {
                SignalMsg::Pong {
                    nonce,
                    observed_addr,
                    ..
                } if nonce == ping_nonce => {
                    rtt_ms = Some(t0.elapsed().as_millis().max(1) as u32);
                    udp_observed = observed_addr;
                }
                SignalMsg::ListGroupReply { entries } => {
                    got_list = true;
                    if rtt_ms.is_none() {
                        rtt_ms = Some(t0.elapsed().as_millis().max(1) as u32);
                    }
                    decrypt_discovered_entries(disc.as_deref(), entries, &srv, &mut hosts);
                }
                _ => {}
            }
        }
    }

    // 2. TCP `NYARLY1` fallback: runs whenever UDP `Ping` failed (e.g. carrier/firewall blocks UDP)
    // OR UDP `ListGroupReply` didn't arrive (e.g. >1472B fragmented UDP dropped by NAT/mobile/TUN).
    if rtt_ms.is_none() || !got_list {
        let tcp_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
        if let Ok(Ok(mut tcp)) =
            tokio::time::timeout_at(tcp_deadline, tokio::net::TcpStream::connect(addr)).await
        {
            let _ = tcp.set_nodelay(true);
            let t0 = Instant::now();
            let ping_nonce = rand::thread_rng().next_u64();
            let mut ok = tcp.write_all(&TCP_SIGNAL_PREAMBLE).await.is_ok();
            if ok && rtt_ms.is_none() {
                let pkt = encode_signal_msg(&token, &SignalMsg::Ping { nonce: ping_nonce });
                ok = write_tcp_frame(&mut tcp, &pkt).await;
            }
            if ok && !got_list {
                if let Some(d) = &disc {
                    let pkt =
                        encode_signal_msg(&token, &SignalMsg::ListGroup { group_id: d.group_id });
                    ok = write_tcp_frame(&mut tcp, &pkt).await;
                }
            }
            if ok {
                while !(rtt_ms.is_some() && got_list) {
                    let Ok(Some(frame)) =
                        tokio::time::timeout_at(tcp_deadline, read_tcp_frame(&mut tcp)).await
                    else {
                        break;
                    };
                    let Ok(WireFrame::AuthRaw {
                        unix_sec,
                        nonce,
                        mac,
                        body,
                    }) = parse_wire_frame(&frame)
                    else {
                        continue;
                    };
                    let Ok((_, msg)) = verify_and_decode_auth(
                        [token.as_str()],
                        unix_now_secs(),
                        unix_sec,
                        &nonce,
                        &mac,
                        body,
                    ) else {
                        continue;
                    };
                    match msg {
                        SignalMsg::Pong { nonce, .. } if nonce == ping_nonce => {
                            if rtt_ms.is_none() {
                                rtt_ms = Some(t0.elapsed().as_millis().max(1) as u32);
                                via_tcp = true;
                            }
                        }
                        SignalMsg::ListGroupReply { entries } => {
                            got_list = true;
                            if rtt_ms.is_none() {
                                rtt_ms = Some(t0.elapsed().as_millis().max(1) as u32);
                                via_tcp = true;
                            }
                            decrypt_discovered_entries(disc.as_deref(), entries, &srv, &mut hosts);
                        }
                        _ => {}
                    }
                }
            }
            let _ = tcp.shutdown().await;
        }
    }

    if let Some(rtt) = rtt_ms {
        let snat_warn = !via_tcp
            && !is_lan_ip(addr.ip())
            && udp_observed.is_some_and(|obs| is_lan_ip(canonical_addr(obs).ip()));
        let message = if via_tcp {
            format!("在线 (TCP) · {rtt} ms")
        } else if snat_warn {
            format!("在线 · {rtt} ms（中继未开 host 网络，IPv4 打洞受限）")
        } else {
            format!("在线 · {rtt} ms")
        };
        return (
            RelayNodeStatus {
                server: srv,
                state: "online".into(),
                rtt_ms: Some(rtt),
                message,
            },
            hosts,
        );
    }

    (
        RelayNodeStatus {
            server: srv,
            state: "offline".into(),
            rtt_ms: None,
            message: "无响应（离线或访问密钥错误）".into(),
        },
        Vec::new(),
    )
}

fn decrypt_discovered_entries(
    disc: Option<&DiscoveryCrypto>,
    entries: Vec<nya_relay_proto::OnlineGroupRecord>,
    srv: &str,
    hosts: &mut Vec<DiscoveredHost>,
) {
    let Some(d) = disc else {
        return;
    };
    for rec in entries {
        if let Ok(card) = d.decrypt_card(&rec.fingerprint, &rec.ciphertext) {
            let fp = Fingerprint(rec.fingerprint);
            hosts.push(DiscoveredHost {
                fingerprint: fp.to_hex(),
                fingerprint_short: fp.short(),
                name: card.server_name,
                platform: card.platform,
                lan_addrs: card.lan_addrs.into_iter().map(|a| a.to_string()).collect(),
                relay: srv.to_owned(),
            });
        }
    }
}

async fn write_tcp_frame(tcp: &mut tokio::net::TcpStream, pkt: &[u8]) -> bool {
    if pkt.len() > u16::MAX as usize {
        return false;
    }
    tcp.write_all(&(pkt.len() as u16).to_be_bytes())
        .await
        .is_ok()
        && tcp.write_all(pkt).await.is_ok()
}

async fn read_tcp_frame(tcp: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    let mut hdr = [0u8; 2];
    tcp.read_exact(&mut hdr).await.ok()?;
    let len = u16::from_be_bytes(hdr) as usize;
    let mut buf = vec![0u8; len];
    tcp.read_exact(&mut buf).await.ok()?;
    Some(buf)
}
