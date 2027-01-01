//! Plugins: the processes that offer drivers, and who they are.

use crate::Status;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A plugin that is connected, or that served something before.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plugin {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub status: Status,
    /// Whether it manages the machine that it runs on, which is a target of
    /// its own by the plugin's name.
    pub machine: bool,
    /// Who issued the token that it proved itself with, and whom that names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// What it offers; empty until it said so.
    #[serde(default)]
    pub drivers: Vec<OfferedDriver>,
    /// The targets that it works on now, apart from its own machine.
    #[serde(default)]
    pub serves: Vec<String>,
    /// What selects exactly this plugin in a target's `served_by`.
    pub selector: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<DateTime<Utc>>,
}

/// A driver that a plugin offers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferedDriver {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// What the server does differently for it, by the names that the
    /// protocol gives them.
    #[serde(default)]
    pub traits: Vec<String>,
}
