//! Carries the messages that the server's controller and the agent's session
//! are written in ([`crate::v1`]) over the plugin protocol ([`crate::v3`]).
//!
//! The two name things differently. In v1 a message is about a host (no
//! target), a cluster with one of its workloads, or a stack. In v3 all of
//! them are units on a target, each named by its path. [`Names`] translates,
//! for one session.

mod client;
mod convert;
mod server;
#[cfg(test)]
mod tests;

pub use client::{Client, Said};
pub use server::{AgentStream, Backend, Bridge, ServerStream};

use crate::{v1, v3};
use std::collections::HashMap;
use std::sync::Mutex;

const HOST: &str = "host";
const TERRAFORM: &str = "terraform";
/// What a stack's target is called in v1, before its name.
const STACK: &str = "stack:";
/// What a plugin asks for to hold a unit by itself, and to let it go.
const LOCK: &str = "lock";
const UNLOCK: &str = "unlock";

/// What both ends of a session call things.
pub(crate) struct Names {
    /// The plugin's own name: for an agent, its host.
    me: String,
    /// The driver of each target that work was sent for, and the name that
    /// the repository gives the target, by its name in v1.
    targets: Mutex<HashMap<String, (String, String)>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The path of `unit`.
fn path(driver: &str, unit: &str) -> String {
    match driver.is_empty() || unit.is_empty() {
        true => unit.to_owned(),
        false => format!("{driver}/{unit}"),
    }
}

/// The unit that `path` names.
fn unit(driver: &str, path: &str) -> String {
    path.strip_prefix(driver)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(path)
        .to_owned()
}

fn units(driver: &str, paths: &[String]) -> Vec<String> {
    paths.iter().map(|p| unit(driver, p)).collect()
}

fn paths(driver: &str, units: &[String]) -> Vec<String> {
    units.iter().map(|u| path(driver, u)).collect()
}

impl Names {
    pub fn new(me: &str) -> Self {
        Self {
            me: me.to_owned(),
            targets: Default::default(),
        }
    }

    /// Remembers what v1's `target` is.
    fn learn(&self, target: &str, driver: &str, name: &str) {
        if !target.is_empty() && !driver.is_empty() {
            locked(&self.targets).insert(target.to_owned(), (driver.to_owned(), name.to_owned()));
        }
    }

    fn learn_cluster(&self, target: &str, cluster: Option<&v1::ClusterTarget>) {
        if let Some(c) = cluster {
            let name = if c.name.is_empty() { target } else { &c.name };
            self.learn(target, &c.kind, name);
        }
    }

    /// v1's `units` of `target` as a scope. A stack is its own target there,
    /// and one unit here.
    fn scope<S: AsRef<str>>(&self, target: &str, units: &[S]) -> v3::Scope {
        if target.is_empty() {
            return v3::Scope {
                driver: HOST.into(),
                target: self.me.clone(),
                units: units.iter().map(|u| path(HOST, u.as_ref())).collect(),
            };
        }
        let known = locked(&self.targets).get(target).cloned();
        if let Some(stack) = target.strip_prefix(STACK) {
            return v3::Scope {
                driver: TERRAFORM.into(),
                target: known.map(|(_, name)| name).unwrap_or_default(),
                units: vec![path(TERRAFORM, stack)],
            };
        }
        // Its name in the repository is the one it has in v1.
        let driver = known.map(|(driver, _)| driver).unwrap_or_default();
        v3::Scope {
            units: units
                .iter()
                .map(|u| u.as_ref())
                .filter(|u| !u.is_empty())
                .map(|u| path(&driver, u))
                .collect(),
            driver,
            target: target.to_owned(),
        }
    }

    /// What v1 calls `scope`: a target, and units of it.
    fn place(&self, scope: Option<v3::Scope>) -> Place {
        let scope = scope.unwrap_or_default();
        let units = units(&scope.driver, &scope.units);
        let unit = units.first().cloned().unwrap_or_default();
        let (target, units) = match scope.driver.as_str() {
            HOST => (String::new(), units),
            TERRAFORM => (format!("{STACK}{unit}"), Vec::new()),
            _ => (scope.target.clone(), units),
        };
        self.learn(&target, &scope.driver, &scope.target);
        Place {
            driver: scope.driver,
            name: scope.target,
            target,
            units,
            unit,
        }
    }
}

/// What a message is about, in v1's words.
struct Place {
    driver: String,
    /// The target's name in the repository.
    name: String,
    target: String,
    units: Vec<String>,
    /// The first unit, also where v1's target says it all.
    unit: String,
}

impl Place {
    /// The one workload that a message about a cluster names.
    fn workload(&self) -> String {
        match self.target.is_empty() {
            true => String::new(),
            false => self.units.first().cloned().unwrap_or_default(),
        }
    }
}
