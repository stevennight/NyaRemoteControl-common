//! Wire protocol, HMAC/ECDSA authentication, and zero-knowledge discovery
//! cryptography shared by `nya-transport` (clients & hosts) and `nya-relay`.
//!
//! Single-port UDP multiplexing (orthogonal to RFC 9000 QUIC packets `0x40..=0xFF`):
//! * `[0x19, b'N', b'Y', b'A', ...]` – signaling & P2P hole-punching probes
//! * `[0x1A, session_id: u64 BE, quic_packet...]` – blind UDP relay datagram (9B header)
//! * `b"NYARLY1\0"` – TCP fallback stream preamble (`[u16 BE len][frame...]`)

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use rand::RngCore;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::hkdf;
use ring::rand::SystemRandom;
use ring::signature::{self, EcdsaKeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Default UDP/TCP port for `nya-relay`.
pub const DEFAULT_RELAY_PORT: u16 = 47110;
/// Default secondary UDP port on `nya-relay` for single-node Symmetric NAT detection.
pub const DEFAULT_PROBE_PORT_OFFSET: u16 = 1;

/// Prefix for all signaling and P2P probe datagrams (`0x19` has QUIC fixed bit 6 = 0).
pub const SIGNAL_MAGIC: [u8; 4] = [0x19, b'N', b'Y', b'A'];
/// Prefix for blind-relayed QUIC packets (`[0x1A][session_id: 8B][quic_pkt...]`).
pub const RELAY_DATA_PREFIX: u8 = 0x1A;
/// Header size of a `RELAY_DATA_PREFIX` packet (`1 + 8`).
pub const RELAY_DATA_HEADER_LEN: usize = 9;
/// Preamble sent at the start of a TCP connection to `nya-relay`.
pub const TCP_SIGNAL_PREAMBLE: [u8; 8] = *b"NYARLY1\0";

/// Allowed clock skew on HMAC-authenticated signaling packets (±120 seconds).
pub const AUTH_SKEW_SECS: u64 = 120;
/// Host registration TTL on `nya-relay` without heartbeats.
pub const HOST_TTL_SECS: u64 = 90;
/// Host heartbeat interval.
pub const HEARTBEAT_INTERVAL_SECS: u64 = 20;
/// Maximum LAN candidate addresses carried per peer.
pub const MAX_LAN_ADDRS: usize = 6;

const WIRE_UNAUTH_NAT_PROBE: u8 = 0x01;
const WIRE_UNAUTH_NAT_PROBE_REPLY: u8 = 0x02;
const WIRE_UNAUTH_PUNCH_PROBE: u8 = 0x03;
const WIRE_UNAUTH_PUNCH_ACK: u8 = 0x04;
const WIRE_AUTH_ENVELOPE: u8 = 0x10;

const REG_SIG_DOMAIN: &[u8] = b"nya-relay-reg-v1";

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("invalid packet header or truncated payload")]
    Malformed,
    #[error("authentication failed (invalid relay_token or MAC)")]
    BadMac,
    #[error("timestamp outside allowed ±120s window")]
    ClockSkew,
    #[error("replayed packet nonce")]
    Replay,
    #[error("invalid host certificate or ECDSA ownership signature")]
    BadCertificate,
    #[error("discovery encryption/decryption failed")]
    Crypto,
}

fn default_true() -> bool {
    true
}

/// User-configured `nya-relay` node entry (shared across Windows, macOS, Android).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayNodeConfig {
    /// `host:port` or `host` (defaults to [`DEFAULT_RELAY_PORT`]).
    #[serde(default)]
    pub server: String,
    /// Pre-shared `relay_token` authorizing signaling and relay allocation.
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for RelayNodeConfig {
    fn default() -> Self {
        Self {
            server: String::new(),
            token: String::new(),
            enabled: true,
        }
    }
}

impl RelayNodeConfig {
    pub fn is_usable(&self) -> bool {
        self.enabled && !self.server.trim().is_empty() && !self.token.trim().is_empty()
    }

    /// Server string guaranteed to carry `:port`.
    pub fn normalized_server(&self) -> String {
        with_default_port(self.server.trim(), DEFAULT_RELAY_PORT)
    }
}

/// Live status of one configured relay node (for UI display).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayNodeStatus {
    pub server: String,
    /// `"disabled"` | `"connecting"` | `"online"` | `"auth_error"` | `"offline"`
    pub state: String,
    pub rtt_ms: Option<u32>,
    pub message: String,
}

/// User-selectable connection routing strategy (global default or per-host override).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RouteMode {
    /// Tiered deterministic priority: Direct/LAN IP (120ms head start) -> P2P Hole Punch -> Relay fallback.
    #[default]
    Auto,
    /// Only connect to configured/cached direct IPs; never contact relays or punch holes.
    Direct,
    /// Ignore configured direct IPs; connect by device `Fingerprint` via P2P hole punch (falling back to relay).
    P2p,
    /// Skip direct IPs and hole punching; immediately allocate optimal relay channel.
    Relay,
}

impl RouteMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "direct" | "direct_only" => Self::Direct,
            "p2p" | "id" | "p2p_or_relay" => Self::P2p,
            "relay" | "relay_only" => Self::Relay,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Direct => "direct",
            Self::P2p => "p2p",
            Self::Relay => "relay",
        }
    }
}

/// Host-side transport preference when registering and relaying through `nya-relay`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RelayTransport {
    /// Register via UDP (preserving P2P hole-punching), fall back to TCP if UDP is blocked,
    /// and dynamically open a TCP relay channel per session whenever a client requests TCP.
    #[default]
    Auto,
    /// Only connect to relay nodes over UDP.
    Udp,
    /// Force persistent TCP connection (`NYARLY1`) to relay nodes (bypasses UDP QoS/throttling).
    Tcp,
}

impl RelayTransport {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "udp" => Self::Udp,
            "tcp" => Self::Tcp,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Udp => "udp",
            Self::Tcp => "tcp",
        }
    }
}

/// Observed NAT mapping behavior hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum NatHint {
    #[default]
    Unknown = 0,
    /// Endpoint-Independent Mapping (Full/Restricted/Port-Restricted Cone) – punchable.
    Cone = 1,
    /// Endpoint-Dependent Mapping (Symmetric NAT) – random port per destination.
    Symmetric = 2,
    /// Outbound UDP blocked; connected to relay via TCP only.
    TcpOnly = 3,
}

impl NatHint {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Cone,
            2 => Self::Symmetric,
            3 => Self::TcpOnly,
            _ => Self::Unknown,
        }
    }
}

/// Peer-to-peer / STUN probe frames (no `relay_token` required; authenticated by random nonces / `req_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectFrame {
    /// Client/Host -> Relay (primary or secondary probe UDP port) to discover public mapped `SocketAddr`.
    NatProbe { nonce: [u8; 12] },
    /// Relay -> Client/Host observed address response.
    NatProbeReply { nonce: [u8; 12], observed: SocketAddr },
    /// Client <-> Host UDP hole-punching probe sent directly on `MuxUdpSocket`.
    PunchProbe {
        req_id: u64,
        sender_fp: [u8; 32],
        seq: u16,
    },
    /// Client <-> Host UDP hole-punching acknowledgement; receiving this confirms bidirectional UDP reachability.
    PunchAck {
        req_id: u64,
        responder_fp: [u8; 32],
        seq: u16,
    },
}

/// Encrypted discovery blob attached to host registration/heartbeat when `discovery_key` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryPayload {
    pub group_id: [u8; 32],
    pub ciphertext: Vec<u8>,
}

/// One online host record returned by `ListGroupReply` (server cannot decrypt `ciphertext`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineGroupRecord {
    pub fingerprint: [u8; 32],
    pub age_secs: u16,
    pub nat_hint: NatHint,
    pub ciphertext: Vec<u8>,
}

/// Plaintext device metadata encrypted end-to-end under `discovery_key` before leaving the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryCard {
    pub server_name: String,
    /// `"windows"` | `"macos"`
    pub platform: String,
    pub lan_addrs: Vec<SocketAddr>,
    pub proto_major: u32,
}

/// `relay_token`-authenticated signaling messages exchanged with `nya-relay`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalMsg {
    /// Host -> Relay initial registration with X.509 DER cert + ECDSA P-256 signature over `(unix_sec, nonce)`.
    Register {
        cert_der: Vec<u8>,
        sig: Vec<u8>,
        lan_addrs: Vec<SocketAddr>,
        nat_hint: NatHint,
        discovery: Option<DiscoveryPayload>,
    },
    /// Relay -> Host registration result + short session handle for lightweight heartbeats.
    RegisterAck {
        ok: bool,
        host_session_id: u64,
        observed_addr: Option<SocketAddr>,
        relay_cap_kbps: u32,
        probe_port: u16,
        message: String,
    },
    /// Host -> Relay periodic 20s heartbeat.
    Heartbeat {
        fingerprint: [u8; 32],
        host_session_id: u64,
        lan_addrs: Vec<SocketAddr>,
        nat_hint: NatHint,
        discovery: Option<DiscoveryPayload>,
    },
    /// Relay -> Host heartbeat acknowledgement (`ok == false` prompts immediate `Register`).
    HeartbeatAck {
        ok: bool,
        observed_addr: Option<SocketAddr>,
        relay_cap_kbps: u32,
    },
    /// Client -> Relay request to initiate UDP hole punching with `target_fp`.
    PunchRequest {
        req_id: u64,
        target_fp: [u8; 32],
        client_fp: [u8; 32],
        client_lan_addrs: Vec<SocketAddr>,
        client_nat_hint: NatHint,
    },
    /// Relay -> Client target address info for hole punching.
    PunchReply {
        req_id: u64,
        found: bool,
        host_pub_addr: Option<SocketAddr>,
        host_lan_addrs: Vec<SocketAddr>,
        host_nat_hint: NatHint,
        client_observed_addr: Option<SocketAddr>,
        relay_cap_kbps: u32,
    },
    /// Relay -> Host notification to punch towards `client_pub_addr` / `client_lan_addrs`.
    PunchNotify {
        req_id: u64,
        client_fp: [u8; 32],
        client_pub_addr: Option<SocketAddr>,
        client_lan_addrs: Vec<SocketAddr>,
        client_nat_hint: NatHint,
    },
    /// Client -> Relay request to allocate a blind QUIC relay session to `target_fp`.
    RelayAllocate {
        req_id: u64,
        target_fp: [u8; 32],
        client_fp: [u8; 32],
        #[serde(default)]
        prefer_tcp: bool,
    },
    /// Relay -> Client relay allocation response.
    RelayReady {
        req_id: u64,
        ok: bool,
        session_id: u64,
        relay_cap_kbps: u32,
        message: String,
    },
    /// Relay -> Host notification of an allocated relay session.
    RelayIncoming {
        session_id: u64,
        client_fp: [u8; 32],
        relay_cap_kbps: u32,
        #[serde(default)]
        prefer_tcp: bool,
    },
    /// Client or Host -> Relay: bind this UDP `SocketAddr` (or TCP stream) as leg of `session_id`.
    RelayBind {
        session_id: u64,
        is_host: bool,
    },
    /// Relay -> Client or Host: confirms `session_id` leg is bound and ready for `0x1A` packets.
    RelayBindAck {
        session_id: u64,
        ok: bool,
    },
    /// Client -> Relay: list currently online encrypted records under `group_id`.
    ListGroup {
        group_id: [u8; 32],
    },
    /// Relay -> Client: matching encrypted records.
    ListGroupReply {
        entries: Vec<OnlineGroupRecord>,
    },
    /// Client -> Relay: connectivity & RTT probe.
    Ping {
        nonce: u64,
    },
    /// Relay -> Client: connectivity response.
    Pong {
        nonce: u64,
        observed_addr: Option<SocketAddr>,
        probe_port: u16,
        relay_cap_kbps: u32,
    },
}

/// Decoded `0x19 'NYA'` signaling packet before or after token verification.
#[derive(Debug)]
pub enum WireFrame<'a> {
    Direct(DirectFrame),
    AuthRaw {
        unix_sec: u64,
        nonce: [u8; 12],
        mac: [u8; 32],
        body: &'a [u8],
    },
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn random_nonce() -> [u8; 12] {
    let mut n = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut n);
    n
}

pub fn with_default_port(addr: &str, default_port: u16) -> String {
    let s = addr.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.parse::<SocketAddr>().is_ok() {
        return s.to_owned();
    }
    if let Ok(ip) = s.trim_matches(['[', ']']).parse::<IpAddr>() {
        return SocketAddr::new(ip, default_port).to_string();
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !h.contains(':') && p.parse::<u16>().is_ok() => s.to_owned(),
        _ => format!("{s}:{default_port}"),
    }
}

/// Classify whether an IP belongs to a private/LAN subnet (prioritized in Tier 1 direct connect).
pub fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 Unique Local
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // fe80::/10 Link-Local
        }
    }
}

// ---- Wire framing -----------------------------------------------------------

/// True if `pkt` starts with `SIGNAL_MAGIC` (`[0x19, b'N', b'Y', b'A']`).
#[inline]
pub fn is_signal_packet(pkt: &[u8]) -> bool {
    pkt.len() >= 4 && pkt[..4] == SIGNAL_MAGIC
}

/// True if `pkt` starts with `RELAY_DATA_PREFIX` (`0x1A`) and has at least the 9-byte relay header.
#[inline]
pub fn is_relay_data_packet(pkt: &[u8]) -> bool {
    pkt.len() >= RELAY_DATA_HEADER_LEN && pkt[0] == RELAY_DATA_PREFIX
}

/// Encode a `0x1A` blind relay packet: `[0x1A][session_id: u64 BE][quic_payload...]`.
pub fn encode_relay_data(session_id: u64, quic_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RELAY_DATA_HEADER_LEN + quic_payload.len());
    out.push(RELAY_DATA_PREFIX);
    out.extend_from_slice(&session_id.to_be_bytes());
    out.extend_from_slice(quic_payload);
    out
}

/// Decode a `0x1A` blind relay packet into `(session_id, quic_payload)`.
#[inline]
pub fn decode_relay_data(pkt: &[u8]) -> Option<(u64, &[u8])> {
    if !is_relay_data_packet(pkt) {
        return None;
    }
    let sid = u64::from_be_bytes(pkt[1..9].try_into().ok()?);
    Some((sid, &pkt[RELAY_DATA_HEADER_LEN..]))
}

pub fn encode_direct_frame(f: &DirectFrame) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&SIGNAL_MAGIC);
    match f {
        DirectFrame::NatProbe { nonce } => {
            out.push(WIRE_UNAUTH_NAT_PROBE);
            out.extend_from_slice(nonce);
        }
        DirectFrame::NatProbeReply { nonce, observed } => {
            out.push(WIRE_UNAUTH_NAT_PROBE_REPLY);
            out.extend_from_slice(nonce);
            put_addr(&mut out, *observed);
        }
        DirectFrame::PunchProbe { req_id, sender_fp, seq } => {
            out.push(WIRE_UNAUTH_PUNCH_PROBE);
            out.extend_from_slice(&req_id.to_be_bytes());
            out.extend_from_slice(sender_fp);
            out.extend_from_slice(&seq.to_be_bytes());
        }
        DirectFrame::PunchAck { req_id, responder_fp, seq } => {
            out.push(WIRE_UNAUTH_PUNCH_ACK);
            out.extend_from_slice(&req_id.to_be_bytes());
            out.extend_from_slice(responder_fp);
            out.extend_from_slice(&seq.to_be_bytes());
        }
    }
    out
}

/// Encode and HMAC-sign a [`SignalMsg`] using `relay_token` and caller-supplied `(unix_sec, nonce)`.
pub fn encode_signal_msg_with(
    token: &str,
    unix_sec: u64,
    nonce: [u8; 12],
    msg: &SignalMsg,
) -> Vec<u8> {
    let body = serde_json::to_vec(msg).expect("serialize SignalMsg");
    let mac = compute_envelope_mac(token, unix_sec, &nonce, &body);
    let mut out = Vec::with_capacity(4 + 1 + 8 + 12 + 32 + body.len());
    out.extend_from_slice(&SIGNAL_MAGIC);
    out.push(WIRE_AUTH_ENVELOPE);
    out.extend_from_slice(&unix_sec.to_be_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&mac);
    out.extend_from_slice(&body);
    out
}

/// Encode and HMAC-sign a [`SignalMsg`] using current wall clock and random nonce.
pub fn encode_signal_msg(token: &str, msg: &SignalMsg) -> Vec<u8> {
    encode_signal_msg_with(token, unix_now_secs(), random_nonce(), msg)
}

/// Parse the outer frame of a `0x19 'NYA'` packet.
pub fn parse_wire_frame(pkt: &[u8]) -> Result<WireFrame<'_>, ProtoError> {
    if !is_signal_packet(pkt) || pkt.len() < 5 {
        return Err(ProtoError::Malformed);
    }
    let kind = pkt[4];
    let rest = &pkt[5..];
    match kind {
        WIRE_UNAUTH_NAT_PROBE => {
            if rest.len() < 12 {
                return Err(ProtoError::Malformed);
            }
            let nonce = rest[..12].try_into().unwrap();
            Ok(WireFrame::Direct(DirectFrame::NatProbe { nonce }))
        }
        WIRE_UNAUTH_NAT_PROBE_REPLY => {
            if rest.len() < 12 {
                return Err(ProtoError::Malformed);
            }
            let nonce = rest[..12].try_into().unwrap();
            let (observed, _) = get_addr(&rest[12..])?;
            Ok(WireFrame::Direct(DirectFrame::NatProbeReply { nonce, observed }))
        }
        WIRE_UNAUTH_PUNCH_PROBE => {
            if rest.len() < 8 + 32 + 2 {
                return Err(ProtoError::Malformed);
            }
            let req_id = u64::from_be_bytes(rest[..8].try_into().unwrap());
            let sender_fp = rest[8..40].try_into().unwrap();
            let seq = u16::from_be_bytes(rest[40..42].try_into().unwrap());
            Ok(WireFrame::Direct(DirectFrame::PunchProbe { req_id, sender_fp, seq }))
        }
        WIRE_UNAUTH_PUNCH_ACK => {
            if rest.len() < 8 + 32 + 2 {
                return Err(ProtoError::Malformed);
            }
            let req_id = u64::from_be_bytes(rest[..8].try_into().unwrap());
            let responder_fp = rest[8..40].try_into().unwrap();
            let seq = u16::from_be_bytes(rest[40..42].try_into().unwrap());
            Ok(WireFrame::Direct(DirectFrame::PunchAck { req_id, responder_fp, seq }))
        }
        WIRE_AUTH_ENVELOPE => {
            if rest.len() < 8 + 12 + 32 {
                return Err(ProtoError::Malformed);
            }
            let unix_sec = u64::from_be_bytes(rest[..8].try_into().unwrap());
            let nonce = rest[8..20].try_into().unwrap();
            let mac = rest[20..52].try_into().unwrap();
            let body = &rest[52..];
            Ok(WireFrame::AuthRaw { unix_sec, nonce, mac, body })
        }
        _ => Err(ProtoError::Malformed),
    }
}

/// Verify an `AuthRaw` envelope against one or more allowed `tokens`, check clock skew (`now_sec`),
/// and decode [`SignalMsg`]. Returns `(matched_token_index, SignalMsg)`.
pub fn verify_and_decode_auth<'a, I>(
    tokens: I,
    now_sec: u64,
    unix_sec: u64,
    nonce: &[u8; 12],
    mac: &[u8; 32],
    body: &[u8],
) -> Result<(usize, SignalMsg), ProtoError>
where
    I: IntoIterator<Item = &'a str>,
{
    if now_sec.abs_diff(unix_sec) > AUTH_SKEW_SECS {
        return Err(ProtoError::ClockSkew);
    }
    let mut matched = None;
    for (idx, tok) in tokens.into_iter().enumerate() {
        if verify_envelope_mac(tok, unix_sec, nonce, body, mac) {
            matched = Some(idx);
            break;
        }
    }
    let Some(idx) = matched else {
        return Err(ProtoError::BadMac);
    };
    let msg: SignalMsg = serde_json::from_slice(body).map_err(|_| ProtoError::Malformed)?;
    Ok((idx, msg))
}

fn compute_envelope_mac(token: &str, unix_sec: u64, nonce: &[u8; 12], body: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"nya-relay-auth-v1");
    mac.update(&unix_sec.to_be_bytes());
    mac.update(nonce);
    mac.update(body);
    mac.finalize().into_bytes().into()
}

fn verify_envelope_mac(
    token: &str,
    unix_sec: u64,
    nonce: &[u8; 12],
    body: &[u8],
    expected: &[u8; 32],
) -> bool {
    let mut mac = HmacSha256::new_from_slice(token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"nya-relay-auth-v1");
    mac.update(&unix_sec.to_be_bytes());
    mac.update(nonce);
    mac.update(body);
    mac.verify_slice(expected).is_ok()
}

fn put_addr(out: &mut Vec<u8>, addr: SocketAddr) {
    match addr {
        SocketAddr::V4(v4) => {
            out.push(4);
            out.extend_from_slice(&v4.ip().octets());
            out.extend_from_slice(&v4.port().to_be_bytes());
        }
        SocketAddr::V6(v6) => {
            out.push(6);
            out.extend_from_slice(&v6.ip().octets());
            out.extend_from_slice(&v6.port().to_be_bytes());
        }
    }
}

fn get_addr(buf: &[u8]) -> Result<(SocketAddr, usize), ProtoError> {
    let Some(&ver) = buf.first() else {
        return Err(ProtoError::Malformed);
    };
    match ver {
        4 if buf.len() >= 1 + 4 + 2 => {
            let ip = Ipv4Addr::new(buf[1], buf[2], buf[3], buf[4]);
            let port = u16::from_be_bytes([buf[5], buf[6]]);
            Ok((SocketAddr::new(IpAddr::V4(ip), port), 7))
        }
        6 if buf.len() >= 1 + 16 + 2 => {
            let octets: [u8; 16] = buf[1..17].try_into().unwrap();
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([buf[17], buf[18]]);
            Ok((SocketAddr::new(IpAddr::V6(ip), port), 19))
        }
        _ => Err(ProtoError::Malformed),
    }
}

// ---- Bounded replay window --------------------------------------------------

/// Sliding-window nonce deduplicator preventing packet replay within ±`AUTH_SKEW_SECS`.
pub struct ReplayWindow {
    capacity: usize,
    order: VecDeque<([u8; 12], u64)>,
    set: std::collections::HashSet<([u8; 12], u64)>,
}

impl ReplayWindow {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(64);
        Self {
            capacity: cap,
            order: VecDeque::with_capacity(cap),
            set: std::collections::HashSet::with_capacity(cap),
        }
    }

    /// Returns `true` if `(nonce, unix_sec)` is fresh; `false` if already seen.
    pub fn check_and_insert(&mut self, nonce: [u8; 12], unix_sec: u64, now_sec: u64) -> bool {
        let cutoff = now_sec.saturating_sub(AUTH_SKEW_SECS + 30);
        while let Some(&(old_n, old_ts)) = self.order.front() {
            if old_ts < cutoff || self.order.len() >= self.capacity {
                self.order.pop_front();
                self.set.remove(&(old_n, old_ts));
            } else {
                break;
            }
        }
        let key = (nonce, unix_sec);
        if !self.set.insert(key) {
            return false;
        }
        self.order.push_back(key);
        true
    }
}

// ---- Host ECDSA P-256 certificate ownership proof ---------------------------

fn registration_transcript(fingerprint: &[u8; 32], unix_sec: u64, nonce: &[u8; 12]) -> [u8; 68] {
    let mut out = [0u8; 16 + 32 + 8 + 12];
    out[..16].copy_from_slice(REG_SIG_DOMAIN);
    out[16..48].copy_from_slice(fingerprint);
    out[48..56].copy_from_slice(&unix_sec.to_be_bytes());
    out[56..68].copy_from_slice(nonce);
    out
}

/// Sign a host `Register` ownership proof with the host's PKCS#8 ECDSA P-256 private key (`Identity.key_der`).
pub fn sign_registration(
    cert_der: &[u8],
    key_der: &[u8],
    unix_sec: u64,
    nonce: &[u8; 12],
) -> Result<Vec<u8>, ProtoError> {
    let fp: [u8; 32] = Sha256::digest(cert_der).into();
    let rng = SystemRandom::new();
    let kp = EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
        key_der,
        &rng,
    )
    .map_err(|_| ProtoError::BadCertificate)?;
    let msg = registration_transcript(&fp, unix_sec, nonce);
    let sig = kp.sign(&rng, &msg).map_err(|_| ProtoError::BadCertificate)?;
    Ok(sig.as_ref().to_vec())
}

/// Verify `cert_der`'s X.509 P-256 self-signature AND the `Register` challenge signature `sig`,
/// returning the verified 32-byte `Fingerprint` (`Sha256(cert_der)`).
pub fn verify_registration(
    cert_der: &[u8],
    sig: &[u8],
    unix_sec: u64,
    nonce: &[u8; 12],
) -> Result<[u8; 32], ProtoError> {
    if cert_der.len() > 4096 || sig.len() > 128 {
        return Err(ProtoError::BadCertificate);
    }
    let fp: [u8; 32] = Sha256::digest(cert_der).into();
    let pubkey_point = extract_and_verify_x509_p256(cert_der)?;
    let pk = UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, &pubkey_point);
    let msg = registration_transcript(&fp, unix_sec, nonce);
    pk.verify(&msg, sig).map_err(|_| ProtoError::BadCertificate)?;
    Ok(fp)
}

/// Minimal strict ASN.1 DER walker for self-signed ECDSA P-256 X.509 certificates (`rcgen`).
fn extract_and_verify_x509_p256(cert_der: &[u8]) -> Result<[u8; 65], ProtoError> {
    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
    let (tag, cert_inner, rest) = read_der_tlv(cert_der)?;
    if tag != 0x30 || !rest.is_empty() {
        return Err(ProtoError::BadCertificate);
    }
    let (tbs_raw, after_tbs) = read_der_raw_element(cert_inner)?;
    let (tbs_tag, tbs_inner, _) = read_der_tlv(tbs_raw)?;
    if tbs_tag != 0x30 {
        return Err(ProtoError::BadCertificate);
    }
    let (_sig_alg_tag, _sig_alg, after_alg) = read_der_tlv(after_tbs)?;
    let (sig_tag, sig_bits, trailing) = read_der_tlv(after_alg)?;
    if sig_tag != 0x03 || !trailing.is_empty() || sig_bits.first() != Some(&0x00) {
        return Err(ProtoError::BadCertificate);
    }
    let cert_sig = &sig_bits[1..];

    // Walk TBSCertificate children: [0] version (optional), serial, sig, issuer, validity, subject, spki
    let mut cur = tbs_inner;
    let (first_tag, _, after_first) = read_der_tlv(cur)?;
    if first_tag == 0xA0 {
        cur = after_first; // skip [0] EXPLICIT version
    }
    for _ in 0..5 {
        // serialNumber, signature, issuer, validity, subject
        let (_, _, next) = read_der_tlv(cur)?;
        cur = next;
    }
    let (spki_tag, spki_inner, _) = read_der_tlv(cur)?;
    if spki_tag != 0x30 {
        return Err(ProtoError::BadCertificate);
    }
    // SubjectPublicKeyInfo ::= SEQUENCE { algorithm SEQUENCE, subjectPublicKey BIT STRING }
    // Expected P-256 AlgorithmIdentifier inner bytes:
    // OID 1.2.840.10045.2.1 (id-ecPublicKey) + OID 1.2.840.10045.3.1.7 (secp256r1)
    const P256_ALG: [u8; 19] = [
        0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce,
        0x3d, 0x03, 0x01, 0x07,
    ];
    let (alg_tag, alg_inner, after_spki_alg) = read_der_tlv(spki_inner)?;
    if alg_tag != 0x30 || alg_inner != P256_ALG {
        return Err(ProtoError::BadCertificate);
    }
    let (pk_tag, pk_bits, pk_rest) = read_der_tlv(after_spki_alg)?;
    if pk_tag != 0x03 || !pk_rest.is_empty() || pk_bits.len() != 66 || pk_bits[0] != 0x00 || pk_bits[1] != 0x04 {
        return Err(ProtoError::BadCertificate);
    }
    let mut point = [0u8; 65];
    point.copy_from_slice(&pk_bits[1..66]);

    // Verify X.509 self-signature over raw TBSCertificate
    let pk = UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, &point);
    pk.verify(tbs_raw, cert_sig).map_err(|_| ProtoError::BadCertificate)?;
    Ok(point)
}

fn read_der_header(input: &[u8]) -> Result<(u8, usize, usize), ProtoError> {
    if input.len() < 2 {
        return Err(ProtoError::BadCertificate);
    }
    let tag = input[0];
    let b1 = input[1];
    if (b1 & 0x80) == 0 {
        let len = b1 as usize;
        if input.len() < 2 + len {
            return Err(ProtoError::BadCertificate);
        }
        Ok((tag, 2, len))
    } else {
        let nbytes = (b1 & 0x7f) as usize;
        if nbytes == 0 || nbytes > 3 || input.len() < 2 + nbytes {
            return Err(ProtoError::BadCertificate);
        }
        let mut len = 0usize;
        for &b in &input[2..2 + nbytes] {
            len = (len << 8) | (b as usize);
        }
        let hdr_len = 2 + nbytes;
        if input.len() < hdr_len + len {
            return Err(ProtoError::BadCertificate);
        }
        Ok((tag, hdr_len, len))
    }
}

fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), ProtoError> {
    let (tag, hdr_len, len) = read_der_header(input)?;
    Ok((tag, &input[hdr_len..hdr_len + len], &input[hdr_len + len..]))
}

fn read_der_raw_element(input: &[u8]) -> Result<(&[u8], &[u8]), ProtoError> {
    let (_, hdr_len, len) = read_der_header(input)?;
    Ok((&input[..hdr_len + len], &input[hdr_len + len..]))
}

// ---- Zero-knowledge online device discovery (DiscoveryCrypto) ---------------

struct Len32;
impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

/// End-to-end encryption context derived from a user's optional `discovery_key`.
/// `nya-relay` sees only `group_id` (a blinded HKDF hash) and opaque `ChaCha20-Poly1305` ciphertexts.
pub struct DiscoveryCrypto {
    pub group_id: [u8; 32],
    key: LessSafeKey,
}

impl DiscoveryCrypto {
    /// Returns `None` if `discovery_key` is empty/whitespace (discovery disabled / stealth mode).
    pub fn from_passphrase(discovery_key: &str) -> Option<Self> {
        let trimmed = discovery_key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"nya-discovery-salt-v1");
        let prk = salt.extract(trimmed.as_bytes());

        let mut group_id = [0u8; 32];
        prk.expand(&[b"nya-discovery-group-v1"], Len32)
            .expect("HKDF expand 32B")
            .fill(&mut group_id)
            .expect("HKDF fill 32B");

        let mut aead_raw = [0u8; 32];
        prk.expand(&[b"nya-discovery-aead-v1"], Len32)
            .expect("HKDF expand 32B")
            .fill(&mut aead_raw)
            .expect("HKDF fill 32B");

        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &aead_raw).expect("ChaCha20 key");
        Some(Self {
            group_id,
            key: LessSafeKey::new(unbound),
        })
    }

    fn aad_for(&self, fingerprint: &[u8; 32]) -> [u8; 64] {
        let mut aad = [0u8; 64];
        aad[..32].copy_from_slice(fingerprint);
        aad[32..64].copy_from_slice(&self.group_id);
        aad
    }

    /// Encrypt `card` bound to `fingerprint` (`[12B nonce][ciphertext + 16B Poly1305 tag]`).
    pub fn encrypt_card(
        &self,
        fingerprint: &[u8; 32],
        card: &DiscoveryCard,
    ) -> Result<DiscoveryPayload, ProtoError> {
        let mut plain = serde_json::to_vec(card).map_err(|_| ProtoError::Crypto)?;
        let nonce_bytes = random_nonce();
        let aad = self.aad_for(fingerprint);
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(&aad),
                &mut plain,
            )
            .map_err(|_| ProtoError::Crypto)?;

        let mut buf = Vec::with_capacity(12 + plain.len());
        buf.extend_from_slice(&nonce_bytes);
        buf.extend_from_slice(&plain);

        Ok(DiscoveryPayload {
            group_id: self.group_id,
            ciphertext: buf,
        })
    }

    /// Decrypt an `OnlineGroupRecord` ciphertext and verify its AAD binding to `fingerprint`.
    pub fn decrypt_card(
        &self,
        fingerprint: &[u8; 32],
        ciphertext: &[u8],
    ) -> Result<DiscoveryCard, ProtoError> {
        if ciphertext.len() < 12 + CHACHA20_POLY1305.tag_len() {
            return Err(ProtoError::Crypto);
        }
        let nonce_bytes: [u8; 12] = ciphertext[..12].try_into().unwrap();
        let mut body = ciphertext[12..].to_vec();
        let aad = self.aad_for(fingerprint);
        let plain = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(&aad),
                &mut body,
            )
            .map_err(|_| ProtoError::Crypto)?;
        serde_json::from_slice(plain).map_err(|_| ProtoError::Crypto)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiplexing_prefixes_are_disjoint_from_quic() {
        // RFC 9000 Long/Short QUIC headers always set Fixed Bit (0x40), so >= 0x40.
        assert_eq!(SIGNAL_MAGIC[0] & 0x40, 0);
        assert_eq!(RELAY_DATA_PREFIX & 0x40, 0);
        let relayed = encode_relay_data(0x1122_3344_5566_7788, b"\x43quic_short_header_pkt");
        assert!(is_relay_data_packet(&relayed));
        assert!(!is_signal_packet(&relayed));
        let (sid, inner) = decode_relay_data(&relayed).unwrap();
        assert_eq!(sid, 0x1122_3344_5566_7788);
        assert_eq!(inner, b"\x43quic_short_header_pkt");
    }

    #[test]
    fn direct_frames_roundtrip() {
        let frames = [
            DirectFrame::NatProbe { nonce: [7u8; 12] },
            DirectFrame::NatProbeReply {
                nonce: [8u8; 12],
                observed: "203.0.113.10:54321".parse().unwrap(),
            },
            DirectFrame::NatProbeReply {
                nonce: [9u8; 12],
                observed: "[2001:db8::1]:47100".parse().unwrap(),
            },
            DirectFrame::PunchProbe {
                req_id: 42,
                sender_fp: [0xaa; 32],
                seq: 3,
            },
            DirectFrame::PunchAck {
                req_id: 42,
                responder_fp: [0xbb; 32],
                seq: 3,
            },
        ];
        for f in frames {
            let bytes = encode_direct_frame(&f);
            assert!(is_signal_packet(&bytes));
            match parse_wire_frame(&bytes).unwrap() {
                WireFrame::Direct(got) => assert_eq!(got, f),
                _ => panic!("expected direct frame"),
            }
        }
    }

    #[test]
    fn auth_envelope_hmac_skew_and_replay() {
        let now = 1_700_000_000u64;
        let nonce = [0x11u8; 12];
        let msg = SignalMsg::Ping { nonce: 999 };
        let pkt = encode_signal_msg_with("secret-token-1", now, nonce, &msg);

        let WireFrame::AuthRaw { unix_sec, nonce: n, mac, body } = parse_wire_frame(&pkt).unwrap() else {
            panic!("expected AuthRaw");
        };
        assert!(verify_and_decode_auth(["wrong-token"], now, unix_sec, &n, &mac, body).is_err());
        assert!(matches!(
            verify_and_decode_auth(["secret-token-1"], now + 300, unix_sec, &n, &mac, body),
            Err(ProtoError::ClockSkew)
        ));
        let (idx, decoded) =
            verify_and_decode_auth(["other", "secret-token-1"], now + 10, unix_sec, &n, &mac, body)
                .unwrap();
        assert_eq!(idx, 1);
        assert_eq!(decoded, msg);

        let mut replay = ReplayWindow::new(128);
        assert!(replay.check_and_insert(n, unix_sec, now));
        assert!(!replay.check_and_insert(n, unix_sec, now), "replay must be rejected");
    }

    #[test]
    fn rcgen_ecdsa_p256_certificate_ownership_prevents_squatting() {
        let ck_honest = rcgen::generate_simple_self_signed(vec!["nya-remote".into()]).unwrap();
        let cert_honest = ck_honest.cert.der().to_vec();
        let key_honest = ck_honest.key_pair.serialize_der();

        let ck_attacker = rcgen::generate_simple_self_signed(vec!["nya-remote".into()]).unwrap();
        let key_attacker = ck_attacker.key_pair.serialize_der();

        let ts = 1_700_000_000u64;
        let nonce = [0x55u8; 12];

        let sig = sign_registration(&cert_honest, &key_honest, ts, &nonce).unwrap();
        let fp = verify_registration(&cert_honest, &sig, ts, &nonce).unwrap();
        assert_eq!(fp, <[u8; 32]>::from(Sha256::digest(&cert_honest)));

        // Attacker tries to claim honest host's cert_der using attacker's private key -> fails!
        let bad_sig = sign_registration(&cert_honest, &key_attacker, ts, &nonce).unwrap();
        assert!(verify_registration(&cert_honest, &bad_sig, ts, &nonce).is_err());

        // Replay at different timestamp/nonce -> fails!
        assert!(verify_registration(&cert_honest, &sig, ts + 1, &nonce).is_err());
    }

    #[test]
    fn discovery_e2ee_isolates_passphrases_and_prevents_fp_substitution() {
        assert!(DiscoveryCrypto::from_passphrase("   ").is_none());
        let alice = DiscoveryCrypto::from_passphrase("my-secret-home-book").unwrap();
        let bob = DiscoveryCrypto::from_passphrase("friends-device-book").unwrap();
        assert_ne!(alice.group_id, bob.group_id);

        let fp1 = [0x22u8; 32];
        let fp2 = [0x33u8; 32];
        let card = DiscoveryCard {
            server_name: "书房台式机".into(),
            platform: "windows".into(),
            lan_addrs: vec!["192.168.1.20:47100".parse().unwrap()],
            proto_major: 2,
        };

        let payload = alice.encrypt_card(&fp1, &card).unwrap();
        // Plaintext computer name never appears in ciphertext.
        assert!(!payload.ciphertext.windows("书房".len()).any(|w| w == "书房".as_bytes()));

        let got = alice.decrypt_card(&fp1, &payload.ciphertext).unwrap();
        assert_eq!(got, card);

        // Wrong passphrase cannot decrypt.
        assert!(bob.decrypt_card(&fp1, &payload.ciphertext).is_err());
        // Swapping ciphertext onto another fingerprint fails AAD authentication.
        assert!(alice.decrypt_card(&fp2, &payload.ciphertext).is_err());
    }

    #[test]
    fn relay_allocate_and_incoming_prefer_tcp_backwards_compatible() {
        // Legacy JSON payloads without `prefer_tcp` must deserialize with `prefer_tcp == false`.
        let legacy_alloc = r#"{"RelayAllocate":{"req_id":1,"target_fp":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"client_fp":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1]}}"#;
        let parsed: SignalMsg = serde_json::from_str(legacy_alloc).unwrap();
        assert_eq!(
            parsed,
            SignalMsg::RelayAllocate {
                req_id: 1,
                target_fp: [0; 32],
                client_fp: [1; 32],
                prefer_tcp: false,
            }
        );

        let legacy_inc = r#"{"RelayIncoming":{"session_id":7,"client_fp":[2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2],"relay_cap_kbps":0}}"#;
        let parsed_inc: SignalMsg = serde_json::from_str(legacy_inc).unwrap();
        assert_eq!(
            parsed_inc,
            SignalMsg::RelayIncoming {
                session_id: 7,
                client_fp: [2; 32],
                relay_cap_kbps: 0,
                prefer_tcp: false,
            }
        );
    }
}
