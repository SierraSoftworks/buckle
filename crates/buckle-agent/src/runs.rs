//! The runs this agent has in hand, by the names the server knows them by.
//! Each [Hello](crate::transport::Hello) lists them, so that the server
//! neither sends their Apply again nor gives back their locks.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug, Clone, Default)]
pub struct Runs(Arc<Mutex<BTreeSet<String>>>);

/// A run in progress, until dropped.
#[derive(Debug)]
pub struct Running {
    runs: Runs,
    id: String,
}

impl Runs {
    fn ids(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn begin(&self, id: &str) -> Running {
        self.ids().insert(id.to_owned());
        Running {
            runs: self.clone(),
            id: id.to_owned(),
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids().contains(id)
    }

    pub fn all(&self) -> Vec<String> {
        self.ids().iter().cloned().collect()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.runs.ids().remove(&self.id);
    }
}
