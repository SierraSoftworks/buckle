//! Runs Terraform stacks with the OpenTofu the host has installed.
//!
//! A [`Session`] is one run of one stack: its files in a private directory,
//! OpenTofu as an unprivileged user, and its state behind a loopback
//! [`backend`] that hands every write to a [`StateStore`]. State and saved
//! plans are encrypted before OpenTofu writes them anywhere.
//!
//! OpenTofu's plan becomes a [`buckle_core::plan::Plan`] ([`plan`]) and its
//! apply a stream of [`buckle_core::engine::ApplyEvent`]s ([`apply`]), so a
//! stack is reviewed and followed like a module.

mod apply;
pub mod backend;
mod diagnostics;
mod encryption;
mod exec;
mod outputs;
mod plan;
mod session;
mod tofu;
mod workdir;

pub use backend::StateStore;
pub use outputs::Outputs;
pub use session::{Applied, Planned, Session, Settings};
pub use tofu::{MINIMUM, Tofu};
pub use workdir::sweep;
