//! The gRPC front agents talk to (design §08): one bidirectional session per
//! agent plus content fetches.

pub mod auth;
pub mod guard;
mod outside;
pub mod proxy;
mod service;
mod stacks;
pub mod tls;

pub use auth::{LocalApiWhois, Whois, WhoisIdentity};
pub use guard::{IdlePlugins, LiveSessions, SessionGuard};
pub(crate) use outside::encoded;
pub use proxy::{Peer, ProxyHop};
pub(crate) use service::chunks;
pub use service::{FleetService, serve};

#[cfg(test)]
mod tests;
