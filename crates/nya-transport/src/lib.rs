//! QUIC transport for NyaRemoteControl.
//!
//! * [`identity`] – per-installation self-signed certificate and its fingerprint
//! * [`tls`] – rustls configs: server/client certificates are checked by
//!   fingerprint at the application level instead of by a CA
//! * [`pairing`] – pairing code and HMAC transcript proofs
//! * [`invite`] – pairing links (QR codes): addresses, fingerprint and code
//! * [`endpoint`] – quinn endpoints with tuned transport settings
//! * [`videodgram`] – video frames as datagrams with Reed-Solomon FEC
//! * [`folders`] – client folders served to the host's mounted drive

pub mod clipfiles;
pub mod connect;
pub mod endpoint;
pub mod filechan;
pub mod files;
pub mod folders;
pub mod identity;
pub mod invite;
pub mod mux;
pub mod pairing;
pub mod relay_host;
pub mod tcptunnel;
pub mod tls;
pub mod videodgram;

pub use identity::{Fingerprint, Identity};
pub use mux::{MuxUdpSocket, PathKind};
pub use nya_relay_proto::{RelayNodeConfig, RelayNodeStatus, RelayTransport, RouteMode};
pub use quinn;
