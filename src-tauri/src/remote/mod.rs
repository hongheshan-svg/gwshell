//! Remote desktop: both the controller and the controlled host.
//!
//! Peers talk over iroh (QUIC), which authenticates each side by its Ed25519
//! endpoint id. `auth` then proves knowledge of the access password without
//! ever sending it, and `protocol` defines what crosses the connection.

pub mod auth;
pub mod bulk;
pub mod clipboard;
pub mod host;
pub mod link;
pub mod manager;
pub mod protocol;
pub mod rendezvous;
