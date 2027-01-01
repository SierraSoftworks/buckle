//! Drivers that other programs bring.

use std::collections::BTreeSet;
use std::sync::Mutex;

/// The name of a driver that is not built into Buckle. Each name is kept for
/// as long as the process runs, so that it copies like a built-in one does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Outside(&'static str);

/// As many as are ever kept: a name can come from a repository or a plugin.
const MOST: usize = 1000;

static KNOWN: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

impl Outside {
    /// The driver called `name`: lower-case letters, digits and hyphens.
    pub fn named(name: &str) -> Result<Self, String> {
        let valid = name.len() <= 40
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !valid {
            return Err(format!(
                "'{name}' cannot name a driver; use lower-case letters, digits and '-', starting with a letter"
            ));
        }
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(name) = known.get(name) {
            return Ok(Self(name));
        }
        if known.len() == MOST {
            return Err(format!("'{name}' is one driver too many"));
        }
        let name: &'static str = Box::leak(name.to_owned().into_boxed_str());
        known.insert(name);
        Ok(Self(name))
    }

    /// The driver called `name`, if the repository or a plugin has named it: what
    /// a request asks for is not kept.
    pub fn known(name: &str) -> Option<Self> {
        let known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        known.get(name).copied().map(Self)
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }
}
