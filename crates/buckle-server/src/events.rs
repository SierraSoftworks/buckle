//! The live event bus the UI's SSE stream reads from.

use buckle_api::{HostSummary, LiveEvent, TargetKind};
use tokio::sync::broadcast;

/// Fan-out of [`LiveEvent`]s. Slow subscribers lose old events rather than
/// stalling publishers.
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<LiveEvent>,
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EventBus(..)")
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

impl EventBus {
    /// A bus buffering up to `capacity` events per subscriber.
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self { tx }
    }

    /// Publishes an event; dropped when nobody listens.
    pub fn publish(&self, event: LiveEvent) {
        let _ = self.tx.send(event);
    }

    /// Tells the UI about a target that changed.
    pub fn target_changed(&self, target: HostSummary) {
        match (target.kind, buckle_core::stacks::of_target(&target.id)) {
            (TargetKind::Stack, Some(name)) => self.stack_changed(name),
            _ => self.publish(LiveEvent::HostChanged { host: target }),
        }
    }

    /// Tells the UI to read stack `name` again.
    pub fn stack_changed(&self, name: &str) {
        // The record of another driver's unit.
        if name.starts_with("_units/") {
            return;
        }
        self.publish(LiveEvent::StackChanged {
            stack: name.to_owned(),
        });
    }

    /// A new subscription.
    pub fn subscribe(&self) -> broadcast::Receiver<LiveEvent> {
        self.tx.subscribe()
    }
}
