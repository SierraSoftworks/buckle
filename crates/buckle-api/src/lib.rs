//! Data transfer types for Buckle's HTTP API (`/api/v1`), shared by the server
//! and the WebAssembly UI. Deliberately free of web-framework, database and
//! engine dependencies so that it compiles for both targets.

pub mod attention;
pub mod audit;
pub mod auth;
pub mod catalog;
pub mod fleet;
pub mod fleet_plan;
pub mod join;
pub mod name;
pub mod overview;
pub mod placement;
pub mod plan;
pub mod plugin;
pub mod revision;
pub mod rollout;
pub mod run;
pub mod stack;
pub mod status;
pub mod target;
mod words;

pub use audit::*;
pub use auth::*;
pub use catalog::*;
pub use fleet::*;
pub use fleet_plan::*;
pub use join::*;
pub use name::*;
pub use overview::*;
pub use placement::*;
pub use plan::*;
pub use plugin::*;
pub use revision::*;
pub use rollout::*;
pub use run::*;
pub use stack::*;
pub use status::*;
pub use target::*;

use serde::{Deserialize, Serialize};

/// Every error response has this body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

/// A page of results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    pub total: u64,
}
