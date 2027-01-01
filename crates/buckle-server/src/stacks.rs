//! What the server keeps for units whose driver needs it to, and who may write
//! that: their state, in a bucket or a directory of its own, and their lock.
//! Terraform stacks are the first such units; what they publish and the
//! identity that their runs get is here, too.
//!
//! What is stored is encrypted with the secret that `fleet.state.key` names: by
//! the driver, as OpenTofu does on the host that runs it, or else by the server
//! ([`Seal`]). Neither B2 nor Garage can refuse a second writer, so the lock is
//! the server's and the store only holds objects: one per version, never
//! overwritten.

mod history;
mod identity;
mod locks;
mod objects;
mod outputs;
mod seal;
mod states;

pub use history::{History, Recorded, Saved, recorded};
pub use identity::{StackGrant, StackIssuer};
pub(crate) use locks::on_target;
pub(crate) use locks::record;
pub use locks::{Holder, Lock, of_unit};
pub use objects::{Disk, Object, Objects, S3};
pub use outputs::Published;
pub use seal::Seal;
pub use states::{Fault, Sealed, StateError, States, Version, key};
