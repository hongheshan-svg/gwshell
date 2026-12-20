//! Remote desktop: both the controller and the controlled host.
//!
//! Peers talk over iroh (QUIC), which authenticates each side by its Ed25519
//! endpoint id. `auth` then proves knowledge of the access password without
//! ever sending it, and `protocol` defines what crosses the connection.

pub mod account;
pub mod apps;
pub mod auth;
pub mod awake;
pub mod bulk;
pub mod clipboard;
pub mod devices;
pub mod devices_net;
pub mod dim_setting;
pub mod host;
pub mod link;
pub mod log;
pub mod manager;
pub mod member_sessions;
pub mod mic;
pub mod nearby;
pub mod notes;
mod pace;
pub mod presence;
pub mod protocol;
pub mod rendezvous;
pub mod saving;
pub mod servers;
pub mod socks;
pub mod sound;
pub mod terminal;
pub mod timer;
pub mod tunnel;
pub mod unattended;
pub mod visitors;
pub mod wake;
pub mod wake_helper;
