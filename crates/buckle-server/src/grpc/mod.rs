//! The gRPC front agents talk to (design §08): one bidirectional session per
//! agent plus content fetches.

pub mod auth;
pub mod guard;
pub mod proxy;
mod service;
mod stacks;
pub mod tls;

pub use auth::{LocalApiWhois, Whois, WhoisIdentity};
pub use guard::{IdlePlugins, LiveSessions, SessionGuard};
pub use proxy::{Peer, ProxyHop};
pub use service::{FleetService, serve};

#[cfg(test)]
mod tests;
