//! Session hygiene the gRPC front owns: one cancellation per live agent
//! session (so an operator's forget can close it), a per-address limiter for
//! bootstrap-token enrolment, and how long a new stream may take to say Hello.

use crate::store::HostRecord;
use crate::web::auth::RateLimiter;
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tonic::Status;

/// How long a new session may stay silent before it must have sent Hello.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(30);

/// Bootstrap enrolment attempts allowed per peer address per minute.
pub const ENROLMENT_ATTEMPTS_PER_MINUTE: u32 = 10;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Ends a session from the server's side, and tells the plugin why.
#[derive(Debug, Clone, Default)]
pub struct Ending {
    token: CancellationToken,
    why: Arc<OnceLock<String>>,
}

impl Ending {
    /// Ends the session; the first reason counts.
    pub fn end(&self, why: impl Into<String>) {
        let _ = self.why.set(why.into());
        self.token.cancel();
    }

    /// Resolves once the server has ended the session.
    pub fn ended(&self) -> impl Future<Output = ()> + Send + 'static {
        self.token.clone().cancelled_owned()
    }

    /// Whether the server has ended the session.
    pub fn is_ended(&self) -> bool {
        self.token.is_cancelled()
    }

    /// What the plugin is told, unless it ended the session itself.
    pub fn status(&self) -> Option<Status> {
        self.why.get().map(Status::unavailable)
    }
}

/// How to end every live agent session, by host.
#[derive(Debug, Default)]
pub struct LiveSessions {
    inner: Mutex<HashMap<String, (u64, Ending)>>,
}

impl LiveSessions {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `session` as the live one for `host` and returns what ends
    /// it. A previous session of the same host ends.
    pub fn register(&self, host: &str, session: u64) -> Ending {
        let ending = Ending::default();
        if let Some((_, old)) = lock(&self.inner).insert(host.to_owned(), (session, ending.clone()))
        {
            old.end(format!(
                "Another session has registered as '{host}', and a name has one at a time."
            ));
        }
        ending
    }

    /// Forgets `session` if it is still the live one for `host`.
    pub fn release(&self, host: &str, session: u64) {
        let mut map = lock(&self.inner);
        if map.get(host).is_some_and(|(id, _)| *id == session) {
            map.remove(host);
        }
    }

    /// Ends the live session of `host`, if any. Returns whether there was one.
    pub fn close(&self, host: &str) -> bool {
        match lock(&self.inner).remove(host) {
            Some((_, ending)) => {
                ending.end(format!(
                    "'{host}' was removed. It is a new one when it registers again."
                ));
                true
            }
            None => false,
        }
    }

    /// Whether `host` has a live session.
    pub fn is_live(&self, host: &str) -> bool {
        lock(&self.inner).contains_key(host)
    }
}

/// The plugins that are connected and that no target takes.
#[derive(Debug, Default)]
pub struct IdlePlugins {
    inner: Mutex<(u64, BTreeMap<u64, HostRecord>)>,
}

/// How many of them may be connected at once.
const MOST_IDLE: usize = 200;

/// Lists an idle plugin for as long as it is kept.
#[derive(Debug)]
pub struct Listed {
    plugins: Arc<IdlePlugins>,
    number: u64,
}

impl Listed {
    /// Which of them it is, of all that there were.
    pub fn number(&self) -> u64 {
        self.number
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        lock(&self.plugins.inner).1.remove(&self.number);
    }
}

impl IdlePlugins {
    /// Lists `plugin`, unless there are too many.
    pub fn add(self: &Arc<Self>, plugin: HostRecord) -> Option<Listed> {
        let mut inner = lock(&self.inner);
        if inner.1.len() >= MOST_IDLE {
            return None;
        }
        inner.0 += 1;
        let number = inner.0;
        inner.1.insert(number, plugin);
        Some(Listed {
            plugins: self.clone(),
            number,
        })
    }

    pub fn all(&self) -> Vec<HostRecord> {
        lock(&self.inner).1.values().cloned().collect()
    }
}

/// How many refused plugins are audited an hour for each address.
const REFUSALS_PER_HOUR: u32 = 6;

/// What the gRPC front shares between calls.
pub struct SessionGuard {
    /// Live sessions, closable by host.
    pub sessions: std::sync::Arc<LiveSessions>,
    /// Bootstrap-token attempts per peer address.
    pub enrolment: RateLimiter,
    /// How long a stream may take to send Hello.
    pub hello_timeout: Duration,
    /// What each host last reported that the server knows otherwise (tags,
    /// reserved labels), so a standing disagreement is audited once and not
    /// on every reconnect.
    pub disagreements: Mutex<HashMap<String, String>>,
    /// The plugins that no target takes.
    pub idle: Arc<IdlePlugins>,
    /// Refused plugins that were audited, per peer address.
    pub refusals: RateLimiter,
}

impl std::fmt::Debug for SessionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionGuard")
            .field("hello_timeout", &self.hello_timeout)
            .finish_non_exhaustive()
    }
}

impl Default for SessionGuard {
    fn default() -> Self {
        Self {
            sessions: Default::default(),
            enrolment: RateLimiter::new(ENROLMENT_ATTEMPTS_PER_MINUTE, Duration::from_secs(60)),
            hello_timeout: HELLO_TIMEOUT,
            disagreements: Default::default(),
            idle: Default::default(),
            refusals: RateLimiter::new(REFUSALS_PER_HOUR, Duration::from_secs(3600)),
        }
    }
}

impl SessionGuard {
    /// Counts one bootstrap-token attempt from `peer`; `false` when over the limit.
    pub fn allow_enrolment(&self, peer: Option<IpAddr>) -> bool {
        self.enrolment.allow(peer)
    }

    /// Notes what `key` (a host and what it reports) now disagrees with the
    /// server about; empty when it agrees. Returns whether that is a new
    /// disagreement worth auditing.
    pub fn disagrees(&self, key: &str, what: String) -> bool {
        let mut map = lock(&self.disagreements);
        if what.is_empty() {
            map.remove(key);
            return false;
        }
        map.insert(key.to_owned(), what.clone()).as_ref() != Some(&what)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standing_disagreement_is_reported_once() {
        let guard = SessionGuard::default();
        assert!(guard.disagrees("pi-1/tags", "tag:z2".into()));
        assert!(!guard.disagrees("pi-1/tags", "tag:z2".into()));
        assert!(guard.disagrees("pi-1/tags", "tag:z1".into()), "a new claim");
        assert!(!guard.disagrees("pi-1/tags", String::new()));
        assert!(
            guard.disagrees("pi-1/tags", "tag:z1".into()),
            "it came back"
        );
    }

    #[test]
    fn closing_a_host_cancels_its_live_session_only() {
        let live = LiveSessions::new();
        let a = live.register("a", 1);
        let b = live.register("b", 2);
        assert!(live.close("a"));
        assert!(a.is_ended());
        assert!(!b.is_ended());
        assert!(!live.close("a"), "already closed");
    }

    #[test]
    fn a_reconnect_supersedes_the_previous_session() {
        let live = LiveSessions::new();
        let first = live.register("a", 1);
        let second = live.register("a", 2);
        assert!(first.is_ended());
        live.release("a", 1);
        assert!(
            live.is_live("a"),
            "releasing a stale session keeps the new one"
        );
        live.release("a", 2);
        assert!(!live.is_live("a"));
        assert!(!second.is_ended());
    }
}
