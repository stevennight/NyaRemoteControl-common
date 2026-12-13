use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, Endpoint, EndpointConfig, TransportConfig, VarInt};

use crate::identity::{Fingerprint, Identity};
use crate::tls;

/// Transport settings tuned for interactive streaming.
pub fn transport_config() -> TransportConfig {
    let mut t = TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(1)));
    t.max_idle_timeout(Some(VarInt::from_u32(8_000).into()));
    // Overlay networks (Tailscale etc.) often have an MTU of 1280; cap PMTUD on native
    // DF-capable sockets to 1380 so PPPoE (1492), IPv6 (1480), and tunnels never fragment.
    t.initial_mtu(1200);
    let mut mtud = quinn::MtuDiscoveryConfig::default();
    mtud.upper_bound(1380);
    t.mtu_discovery_config(Some(mtud));
    // Use BBR instead of loss-based Cubic so 0.5%–3% cross-ISP P2P UDP micro-loss does not
    // collapse cwnd to 2–3 Mbps and cause multi-second slow-motion frame queueing.
    let mut bbr = quinn::congestion::BbrConfig::default();
    bbr.initial_window(32 * 1200);
    t.congestion_controller_factory(Arc::new(bbr));
    t.max_concurrent_uni_streams(VarInt::from_u32(64));
    // USB tunnels and folder requests (one stream each, several at once).
    t.max_concurrent_bidi_streams(VarInt::from_u32(128));
    // Large enough for 100+ Mbps BDP & 4K keyframes, tight enough to avoid multi-second
    // local send-buffer bloat during constrained P2P animations.
    t.stream_receive_window(VarInt::from_u32(16 << 20));
    t.receive_window(VarInt::from_u32(32 << 20));
    t.send_window(1536 << 10);
    // Video datagrams (FEATURE_VIDEO_DATAGRAM): fits a 4K keyframe + FEC shards without
    // buffering multiple seconds of stale frames.
    t.datagram_receive_buffer_size(Some(4 << 20));
    t.datagram_send_buffer_size(384 << 10);
    t
}

pub(crate) fn udp_socket(bind: SocketAddr) -> Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    if bind.is_ipv6() {
        // Dual stack so one socket serves IPv4 and IPv6 peers.
        let _ = sock.set_only_v6(false);
    }
    // Keyframes arrive in bursts; give the kernel room to absorb them.
    let _ = sock.set_recv_buffer_size(4 << 20);
    let _ = sock.set_send_buffer_size(4 << 20);
    sock.set_nonblocking(true)?;
    sock.bind(&bind.into()).with_context(|| format!("bind UDP {bind}"))?;
    let std_sock: std::net::UdpSocket = sock.into();
    disable_windows_udp_connreset(&std_sock);
    Ok(std_sock)
}

#[cfg(windows)]
fn disable_windows_udp_connreset(sock: &std::net::UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    let enable: u32 = 0;
    let mut returned: u32 = 0;
    unsafe {
        extern "system" {
            fn WSAIoctl(
                s: usize,
                dwIoControlCode: u32,
                lpvInBuffer: *const core::ffi::c_void,
                cbInBuffer: u32,
                lpvOutBuffer: *mut core::ffi::c_void,
                cbOutBuffer: u32,
                lpcbBytesReturned: *mut u32,
                lpOverlapped: *mut core::ffi::c_void,
                lpCompletionRoutine: *const core::ffi::c_void,
            ) -> i32;
        }
        let _ = WSAIoctl(
            sock.as_raw_socket() as usize,
            SIO_UDP_CONNRESET,
            (&enable as *const u32).cast(),
            core::mem::size_of::<u32>() as u32,
            core::ptr::null_mut(),
            0,
            &mut returned,
            core::ptr::null_mut(),
            core::ptr::null(),
        );
    }
}

#[cfg(not(windows))]
fn disable_windows_udp_connreset(_sock: &std::net::UdpSocket) {}

fn make_endpoint(bind: SocketAddr, server: Option<quinn::ServerConfig>) -> Result<Endpoint> {
    let runtime = quinn::default_runtime().ok_or_else(|| anyhow!("no async runtime"))?;
    Ok(Endpoint::new(EndpointConfig::default(), server, udp_socket(bind)?, runtime)?)
}

/// Listening endpoint for the host.
pub fn server_endpoint(bind: SocketAddr, id: &Identity) -> Result<Endpoint> {
    let crypto = QuicServerConfig::try_from(tls::server_crypto(id)?).context("QUIC server crypto")?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.transport_config(Arc::new(transport_config()));
    make_endpoint(bind, Some(cfg))
}

/// Client endpoint bound to an ephemeral port of the right address family.
pub fn client_endpoint(target: SocketAddr) -> Result<Endpoint> {
    let bind: SocketAddr = if target.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    make_endpoint(bind, None)
}

/// Connect to a host. `pinned` is the saved server fingerprint (None for first pairing).
pub async fn connect(
    endpoint: &Endpoint,
    addr: SocketAddr,
    id: &Identity,
    pinned: Option<Fingerprint>,
) -> Result<Connection> {
    let crypto = QuicClientConfig::try_from(tls::client_crypto(id, pinned)?).context("QUIC client crypto")?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(Arc::new(transport_config()));
    let conn = endpoint
        .connect_with(cfg, addr, "nya-remote")?
        .await
        .with_context(|| format!("连接 {addr} 失败"))?;
    Ok(conn)
}

/// Resolve `host`, `host:port`, `ip`, `[v6]`, `[v6]:port` to all matching socket addresses.
pub fn resolve_all(target: &str, default_port: u16) -> Result<Vec<SocketAddr>> {
    use std::net::ToSocketAddrs;
    let s = target.trim();
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(vec![a]);
    }
    if let Ok(ip) = s.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, default_port)]);
    }
    let with_port = nya_relay_proto::with_default_port(s, default_port);
    let addrs: Vec<SocketAddr> = with_port
        .to_socket_addrs()
        .with_context(|| format!("解析地址 {target}"))?
        .collect();
    if addrs.is_empty() {
        return Err(anyhow!("地址 {target} 没有解析结果"));
    }
    Ok(addrs)
}

/// Resolve `host`, `host:port`, `ip`, `[v6]:port` to a socket address.
pub fn resolve(target: &str, default_port: u16) -> Result<SocketAddr> {
    resolve_all(target, default_port)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("地址 {target} 没有解析结果"))
}

/// Resolve a `nya-relay` server address preferring IPv4 (`A`) over IPv6 (`AAAA`) when dual-stack
/// DNS records exist, avoiding cross-family STUN `observed_addr` mismatches and reaching default
/// `0.0.0.0:47110` relay listeners behind dual-stack domains (falls back to IPv6 for IPv6-only nodes).
pub fn resolve_prefer_ipv4(target: &str, default_port: u16) -> Result<SocketAddr> {
    let addrs = resolve_all(target, default_port)?;
    if let Some(&v4) = addrs.iter().find(|a| a.is_ipv4()) {
        return Ok(v4);
    }
    Ok(addrs[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::peer_fingerprint;

    #[tokio::test]
    async fn loopback_with_pinning() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let server = server_endpoint("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = server.local_addr().unwrap();

        let accept = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let fp = peer_fingerprint(&conn).unwrap();
            let (mut s, _r) = conn.accept_bi().await.unwrap();
            s.write_all(b"ok").await.unwrap();
            s.finish().unwrap();
            conn.closed().await;
            fp
        });

        let ep = client_endpoint(addr).unwrap();
        let conn = connect(&ep, addr, &client_id, Some(server_id.fingerprint())).await.unwrap();
        assert_eq!(peer_fingerprint(&conn), Some(server_id.fingerprint()));
        let (mut s, mut r) = conn.open_bi().await.unwrap();
        s.write_all(b"hi").await.unwrap();
        let got = r.read_to_end(16).await.unwrap();
        assert_eq!(got, b"ok");
        conn.close(0u32.into(), b"bye");
        assert_eq!(accept.await.unwrap(), client_id.fingerprint());

        // Wrong pin must fail.
        let server2 = server_endpoint("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr2 = server2.local_addr().unwrap();
        tokio::spawn(async move {
            if let Some(i) = server2.accept().await {
                let _ = i.await;
            }
        });
        let wrong = Identity::generate().unwrap().fingerprint();
        assert!(connect(&ep, addr2, &client_id, Some(wrong)).await.is_err());
    }

    #[test]
    fn resolve_forms() {
        assert_eq!(resolve("10.0.0.2", 47100).unwrap(), "10.0.0.2:47100".parse().unwrap());
        assert_eq!(resolve("10.0.0.2:5000", 47100).unwrap(), "10.0.0.2:5000".parse().unwrap());
        assert_eq!(resolve("[::1]:5000", 47100).unwrap(), "[::1]:5000".parse().unwrap());
        assert_eq!(resolve("[::1]", 47100).unwrap(), "[::1]:47100".parse().unwrap());
        assert_eq!(resolve("::1", 47100).unwrap(), "[::1]:47100".parse().unwrap());
    }
}
