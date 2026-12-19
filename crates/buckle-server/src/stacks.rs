//! What the server keeps for Terraform stacks: their state, in a bucket or a
//! directory of its own, and who may write it.
//!
//! The runner that applies a stack encrypts its state before it leaves the
//! host, so what is kept here is ciphertext. Neither B2 nor Garage can refuse
//! a second writer, so the lock is the server's and the store only holds
//! objects: one per saved state, never overwritten.

mod history;
mod identity;
mod locks;
mod objects;
mod outputs;
mod states;

pub use history::{History, Recorded, Saved, recorded};
pub use identity::{StackGrant, StackIssuer};
pub use locks::{Holder, Lock};
pub use objects::{Disk, Object, Objects, S3};
pub use outputs::Published;
pub use states::{Fault, StateError, States, Version};
