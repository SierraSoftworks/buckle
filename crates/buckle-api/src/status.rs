//! How something stands, said one way for everything Buckle shows: one of six
//! [`State`]s and a sentence in words of its own ([`Status`]).
//!
//! A rollout, its phases and targets, a host, a cluster, a stack and a run
//! each carry theirs as `standing`, beside the states they had before. The
//! server works it out where it makes the object ([`Stands::stand`]); whoever
//! changes one afterwards (a live update, a fixture) does so again.

use crate::attention::OFFLINE_ATTENTION;
use crate::{
    Connection, HealthSummary, HostRolloutState, HostStatus, HostSummary, ModuleState, PhaseState,
    RolloutHost, RolloutNodeState, RolloutPhase, RolloutState, RolloutSummary, RolloutWaitKind,
    RunReport, RunState, StackRunner, StackSummary, StepState, TargetKind, UpgradeState,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// What a status asks of its reader: its colour, its icon and its order, the
/// most pressing first.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// It did not work, or was undone.
    Failed,
    /// It goes no further without a person.
    NeedsYou,
    /// Something is being done to it.
    Working,
    /// Its turn comes without anyone doing anything.
    #[default]
    Waiting,
    /// As it should be.
    Ok,
    /// Left alone on purpose.
    Off,
}

impl State {
    pub const ALL: [State; 6] = [
        State::Waiting,
        State::Working,
        State::NeedsYou,
        State::Ok,
        State::Failed,
        State::Off,
    ];

    pub fn label(self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Working => "working",
            State::NeedsYou => "needs you",
            State::Ok => "ok",
            State::Failed => "failed",
            State::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
    /// What the state means here, for people: nothing decides by it.
    pub message: String,
    /// How far along it is, in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    /// When it will have changed at the latest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
}

impl Status {
    pub fn new(state: State, message: impl Into<String>) -> Self {
        Self {
            state,
            message: sentence(message.into()),
            progress: None,
            until: None,
        }
    }

    fn until(self, until: Option<DateTime<Utc>>) -> Self {
        Self { until, ..self }
    }

    fn progress(self, done: u32, total: u32) -> Self {
        let percent = |total| (u64::from(done.min(total)) * 100 / u64::from(total)) as u8;
        Self {
            progress: (total > 0).then(|| percent(total)),
            ..self
        }
    }
}

/// Something that says how it stands, and carries it as `standing`.
pub trait Stands: Sized {
    /// How it stands by all it says of itself.
    fn status(&self) -> Status;

    fn standing_mut(&mut self) -> &mut Status;

    /// Works `standing` out again after a change.
    fn restand(&mut self) {
        *self.standing_mut() = self.status();
    }

    fn stand(mut self) -> Self {
        self.restand();
        self
    }
}

/// `text` without the full stop of a lone sentence.
fn sentence(text: String) -> String {
    match text.trim().strip_suffix('.') {
        Some(one) if !one.contains(". ") && !one.ends_with('.') => one.to_owned(),
        _ => text.trim().to_owned(),
    }
}

/// `1 target`, `3 targets`.
pub fn count(n: u32, one: &str, many: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

/// How it is said that `who`, which serves a target, is away: `since` then, or
/// connected and not active.
pub fn away(who: &str, since: Option<DateTime<Utc>>) -> String {
    match since {
        Some(since) => format!(
            "{who} is offline since {}",
            since.format("%Y-%m-%d %H:%M UTC")
        ),
        None => format!("{who} is paused, or waits for approval"),
    }
}

/// The first of `said` that says something.
fn first_said<'a>(said: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    said.into_iter().flatten().find(|s| !s.trim().is_empty())
}

impl From<HostRolloutState> for State {
    fn from(state: HostRolloutState) -> Self {
        use HostRolloutState as S;
        match state {
            S::Pending | S::PlanPending | S::Planned => State::Waiting,
            S::Applying | S::Rebooting | S::Baking => State::Working,
            S::Held => State::NeedsYou,
            S::Healthy => State::Ok,
            S::Failed | S::RolledBack => State::Failed,
            S::Skipped => State::Off,
        }
    }
}

impl From<RolloutState> for State {
    fn from(state: RolloutState) -> Self {
        use RolloutState as S;
        match state {
            S::Detected => State::Waiting,
            S::Planning | S::Rolling | S::Baking | S::RollingBack => State::Working,
            S::AwaitingApproval | S::Paused => State::NeedsYou,
            S::Completed => State::Ok,
            S::RolledBack => State::Failed,
            S::Aborted | S::Skipped => State::Off,
        }
    }
}

impl From<PhaseState> for State {
    fn from(state: PhaseState) -> Self {
        use PhaseState as S;
        match state {
            S::Pending | S::Open => State::Waiting,
            S::Running | S::Baking => State::Working,
            S::AwaitingApproval | S::Paused => State::NeedsYou,
            S::Done => State::Ok,
            S::Skipped => State::Off,
        }
    }
}

impl From<RunState> for State {
    fn from(state: RunState) -> Self {
        use RunState as S;
        match state {
            S::Pending => State::Waiting,
            S::Running => State::Working,
            S::NeedsAttention | S::StalePlan => State::NeedsYou,
            S::Succeeded => State::Ok,
            S::Failed | S::RolledBack => State::Failed,
        }
    }
}

impl From<ModuleState> for State {
    fn from(state: ModuleState) -> Self {
        use ModuleState as S;
        match state {
            S::Pending | S::Deferred => State::Waiting,
            S::Running => State::Working,
            S::Blocked | S::Indeterminate => State::NeedsYou,
            S::Applied | S::Unchanged => State::Ok,
            S::Failed | S::Unhealthy | S::RolledBack => State::Failed,
            // Its run ended before it: nothing will start it.
            S::NotStarted | S::Skipped => State::Off,
        }
    }
}

impl From<StepState> for State {
    fn from(state: StepState) -> Self {
        use StepState as S;
        match state {
            S::Pending => State::Waiting,
            S::Running => State::Working,
            S::Blocked => State::NeedsYou,
            S::Changed | S::Unchanged => State::Ok,
            S::Failed | S::RolledBack => State::Failed,
            S::NotRun | S::Skipped => State::Off,
        }
    }
}

impl From<HealthSummary> for State {
    fn from(health: HealthSummary) -> Self {
        match health {
            HealthSummary::Healthy => State::Ok,
            HealthSummary::Failing => State::Failed,
            HealthSummary::Held => State::NeedsYou,
            HealthSummary::Unknown => State::Waiting,
        }
    }
}

impl RolloutHost {
    /// How much its plan changes, once one has said so.
    fn changes(&self) -> Option<u32> {
        Some(self.plan_changes? + self.plan_removals.unwrap_or(0))
    }

    /// The gist of `error`: a structured one's first sentence.
    fn headline(&self) -> Option<&str> {
        first_said([
            self.error_detail.as_ref().map(|e| e.message.as_str()),
            self.error.as_deref(),
        ])
    }
}

impl Stands for RolloutHost {
    fn standing_mut(&mut self) -> &mut Status {
        &mut self.standing
    }

    fn status(&self) -> Status {
        use HostRolloutState as S;
        let say = |message: String| Status::new(self.state.into(), message);
        let error = self.headline().map(str::to_owned);
        let changes = count(self.changes().unwrap_or(0), "change", "changes");
        match self.state {
            S::Pending | S::PlanPending | S::Planned => {
                let wait = self.waiting.as_ref();
                if let Some(w) = wait.filter(|w| w.kind == RolloutWaitKind::Blocked) {
                    return Status::new(State::NeedsYou, w.reason.as_str());
                }
                // Before what it waits for by itself: its approval can be
                // given meanwhile.
                if self.needs_approval {
                    let what = match (self.removal, self.changes()) {
                        (true, _) => "Its removal".to_owned(),
                        (false, None) => "Its plan".to_owned(),
                        (false, Some(0)) => "A plan without changes".to_owned(),
                        (false, _) => changes,
                    };
                    return Status::new(State::NeedsYou, format!("{what} to approve"));
                }
                if let Some(w) = wait {
                    return say(w.reason.clone());
                }
                if self.kind != TargetKind::Host && self.executor.is_none() {
                    return say(error.unwrap_or_else(|| "Nobody serves its target now".into()));
                }
                say(match (self.state, self.changes()) {
                    (S::Planned, None) => "Planned".into(),
                    (S::Planned, Some(0)) => "Planned, nothing to change".into(),
                    (S::Planned, _) => format!("{changes} planned"),
                    (S::PlanPending, _) => error.unwrap_or_else(|| "No plan yet".into()),
                    _ => error.unwrap_or_else(|| "Queued".into()),
                })
            }
            S::Held => say(
                error.unwrap_or_else(|| match self.baseline_failing.as_slice() {
                    [] => "Held".into(),
                    checks => format!("Already failing before this: {}", checks.join(", ")),
                }),
            ),
            S::Applying => {
                let draining = self
                    .nodes
                    .iter()
                    .find(|n| n.state == RolloutNodeState::Draining);
                say(match (draining, self.removal) {
                    (Some(node), _) => format!("Draining its {} node", node.cluster),
                    (None, true) => "Removing".into(),
                    (None, false) if self.changes().unwrap_or(0) == 0 => "Applying".into(),
                    (None, false) => format!("Applying {changes}"),
                })
            }
            S::Rebooting => {
                say("Rebooting".into()).until(self.reboot.as_ref().map(|reboot| reboot.until))
            }
            S::Baking => {
                let handing_back = self
                    .nodes
                    .iter()
                    .find(|n| n.state == RolloutNodeState::Undraining);
                say(match handing_back {
                    Some(node) => format!("Handing its {} node back", node.cluster),
                    None => "Applied, watching its checks".into(),
                })
                .until(self.bake_until)
            }
            S::Healthy => say(match (self.removal, self.changes(), &self.earlier[..]) {
                (true, ..) => "Removed".into(),
                (false, Some(0), []) => "Nothing to change".into(),
                _ => "Applied and healthy".into(),
            }),
            S::Failed => say(error.unwrap_or_else(|| match &self.failed_module {
                Some(module) => format!("{module} failed"),
                None => "Failed".into(),
            })),
            S::RolledBack => say(match error {
                Some(why) => format!("Rolled back: {why}"),
                None => "Rolled back".into(),
            }),
            S::Skipped => say(error.unwrap_or_else(|| "Skipped".into())),
        }
    }
}

impl Stands for RolloutPhase {
    fn standing_mut(&mut self) -> &mut Status {
        &mut self.standing
    }

    fn status(&self) -> Status {
        let message = match self.state {
            PhaseState::Pending => "Waits for its turn",
            PhaseState::AwaitingApproval => "Waits for approval",
            PhaseState::Running => "Rolling out",
            PhaseState::Baking => "Applied, watching its checks",
            PhaseState::Done => "Done",
            PhaseState::Paused => "Paused",
            PhaseState::Skipped => "Skipped",
            PhaseState::Open => "Takes targets as they appear",
        };
        let baking = self.state == PhaseState::Baking;
        Status::new(self.state.into(), message).until(self.bake_until.filter(|_| baking))
    }
}

impl Stands for RolloutSummary {
    fn standing_mut(&mut self) -> &mut Status {
        &mut self.standing
    }

    fn status(&self) -> Status {
        use RolloutState as S;
        let phase = self.current_phase.as_deref();
        // `verb canary`, or `verb` alone.
        let at = |verb: &str, of: &str| phase.map_or(verb.into(), |p| format!("{verb}{of} {p}"));
        let newer = self.superseded_by.as_deref().map(|id| {
            let name = crate::rollout_name(id);
            format!("Superseded by {}", name.as_deref().unwrap_or(id))
        });
        let ended = |without: &str| {
            let why = newer.clone().or_else(|| self.end_reason.clone());
            why.unwrap_or_else(|| without.into())
        };
        let message = match self.state {
            S::Detected => "Queued behind another rollout".into(),
            S::Planning => self.waits_for.clone().unwrap_or("Planning".into()),
            S::AwaitingApproval => at("Waits for approval", " of"),
            S::Rolling => {
                let waits = self.waits_for.clone();
                waits.unwrap_or_else(|| at("Rolling out", ""))
            }
            S::Baking => format!("{}, watching its checks", at("Applied", "")),
            S::Paused => match &self.pause_reason {
                // `paused by alice`.
                Some(why) => match why.strip_prefix("paused ") {
                    Some(by) => format!("Paused {by}"),
                    None => format!("Paused: {why}"),
                },
                None => "Paused".into(),
            },
            S::RollingBack => "Rolling back".into(),
            S::RolledBack => ended("Rolled back"),
            S::Completed if self.hosts_failed > 0 => {
                format!("Completed, {} failed", self.hosts_failed)
            }
            S::Completed => "Completed".into(),
            S::Aborted => ended("Aborted"),
            S::Skipped => ended("Skipped"),
        };
        let status = Status::new(self.state.into(), message);
        match self.state {
            S::Rolling | S::Baking | S::Paused | S::AwaitingApproval => {
                status.progress(self.hosts_done, self.hosts_total)
            }
            _ => status,
        }
    }
}

impl Stands for RunReport {
    fn standing_mut(&mut self) -> &mut Status {
        &mut self.standing
    }

    fn status(&self) -> Status {
        let message = match self.state {
            RunState::Pending => "Not started",
            RunState::Running => "Running",
            RunState::Succeeded => "Succeeded",
            RunState::Failed => "Failed",
            RunState::NeedsAttention => "Some steps are blocked",
            RunState::RolledBack => "Rolled back",
            RunState::StalePlan => "Its plan changed after it was approved",
        };
        let status = Status::new(self.state.into(), message);
        match self.state {
            RunState::Running => {
                let (done, total) = self.counts.steps.done();
                status.progress(done, total)
            }
            _ => status,
        }
    }
}

impl Stands for HostSummary {
    fn standing_mut(&mut self) -> &mut Status {
        &mut self.standing
    }

    /// The most pressing of what is known of a host or a cluster, and what
    /// that would hide.
    fn status(&self) -> Status {
        let cluster = self.cluster_status.as_ref();
        let names = |all: &[String]| all.join(", ");
        let failing = |unnamed: &str| match (cluster, self.health) {
            (Some(c), _) if !c.failing.is_empty() => Some(format!("{} failing", names(&c.failing))),
            (_, HealthSummary::Failing) => Some(match self.failing.as_slice() {
                [] => unnamed.to_owned(),
                checks => format!("{} failing", names(checks)),
            }),
            _ => None,
        };
        match self.status {
            HostStatus::Pending => return Status::new(State::NeedsYou, "Asks to join the fleet"),
            HostStatus::Paused => {
                let but =
                    failing("health checks failing").map_or(String::new(), |f| format!(", {f}"));
                return Status::new(State::Off, format!("Paused{but}"));
            }
            HostStatus::Active => {}
        }
        // Its last reading says nothing about now.
        if self.connection == Connection::Offline && self.kind == TargetKind::Host {
            let gone = |at| Utc::now() - at > Duration::seconds(OFFLINE_ATTENTION);
            let state = match self.last_seen.is_none_or(gone) {
                true => State::NeedsYou,
                false => State::Waiting,
            };
            return Status::new(
                state,
                match self.drifted {
                    true => "Offline, and differed from the configuration before that",
                    false => "Offline",
                },
            );
        }
        let upgrade = self.upgrade.as_ref().map(|u| match u.state {
            UpgradeState::Failed => {
                Status::new(State::Failed, format!("Upgrade to {} failed", u.version))
            }
            UpgradeState::Requested => {
                Status::new(State::Working, format!("Upgrading to {}", u.version))
            }
        });
        if self.connection == Connection::Outdated {
            return upgrade.unwrap_or_else(|| {
                let version = self.agent_version.as_deref().unwrap_or("an older version");
                Status::new(
                    State::NeedsYou,
                    format!("Upgrade this agent: it runs {version} and gets no work until then"),
                )
            });
        }
        if let Some(agent) = cluster.and_then(|c| c.outdated_agent.as_deref()) {
            return Status::new(
                State::NeedsYou,
                format!("Upgrade {agent}, the agent that serves it"),
            );
        }
        // Nobody looks at it: what it said last says nothing about now.
        if let Some(c) = cluster
            && let Some(gone_one) = &c.away
        {
            let long = |since| Utc::now() - since > Duration::seconds(OFFLINE_ATTENTION);
            let gone = gone_one.since.is_none_or(long);
            let state = match gone {
                true => State::NeedsYou,
                false => State::Waiting,
            };
            return Status::new(state, away(&gone_one.name, gone_one.since));
        }
        if let Some(c) = cluster.filter(|c| c.reachable == Some(false)) {
            let why = first_said([c.reachable_error.as_deref()]);
            return Status::new(State::Failed, why.unwrap_or("Cannot be reached"));
        }
        if let Some(c) = cluster
            && let Some(why) = c.waiting.as_deref()
        {
            let state = match c.needs_someone {
                true => State::NeedsYou,
                false => State::Waiting,
            };
            return Status::new(state, why);
        }
        if cluster.is_some_and(|c| c.workloads > 0 && c.executor.is_none()) {
            let why = match self.cluster.as_ref().map(|c| &c.spec.kind) {
                Some(crate::ClusterKind::Outside(driver)) => format!(
                    "No connected plugin has the driver `{driver}` and is selected by its `served_by`"
                ),
                _ => "No agent serves it".to_owned(),
            };
            return Status::new(State::NeedsYou, why);
        }
        if let Some(failing) = failing("Health checks failing") {
            let also = match self.drifted {
                true => "; differs from the configuration too",
                false => "",
            };
            return Status::new(State::Failed, format!("{failing}{also}"));
        }
        if !self.failed.is_empty() {
            let units = match self.failed.as_slice() {
                few @ ([_] | [_, _]) => names(few),
                many => format!("{} units", many.len()),
            };
            return Status::new(State::Failed, format!("{units} failed to apply"));
        }
        if self.health == HealthSummary::Held {
            return Status::new(State::NeedsYou, "Health held");
        }
        if let Some(upgrade) = upgrade {
            return upgrade;
        }
        if self.drifted {
            return Status::new(State::NeedsYou, "Differs from the configuration");
        }
        if let Some(c) = cluster.filter(|c| !c.deploying.is_empty()) {
            let all: Vec<_> = c.deploying.iter().map(|d| d.workload.clone()).collect();
            return Status::new(State::Working, format!("Deploying {}", names(&all)));
        }
        let unclear = cluster.and_then(|c| c.machines.iter().find(|m| !m.unclear.is_empty()));
        match (self.health, &self.applied_revision) {
            (HealthSummary::Healthy, _) => match unclear {
                Some(m) => Status::new(
                    State::Ok,
                    format!(
                        "Healthy; its machine {} may be {}",
                        m.name,
                        m.unclear.join(" or ")
                    ),
                ),
                // It answers, but not to everything asked.
                None => match cluster.and_then(|c| c.reachable_error.as_deref()) {
                    Some(why) => Status::new(State::Ok, format!("Healthy; {why}")),
                    None => Status::new(State::Ok, "Healthy"),
                },
            },
            (_, None) => Status::new(State::Waiting, "Nothing applied yet"),
            _ => Status::new(State::Waiting, "No health reading yet"),
        }
    }
}

/// What a unit says whose apply was lost after it had begun.
pub const CUT_OFF: &str = "Its last apply was cut off: see what it changed, then unlock it";

impl Stands for StackRunner {
    fn standing_mut(&mut self) -> &mut Status {
        &mut self.standing
    }

    fn status(&self) -> Status {
        let of = |state| {
            let mut counts = self.counts.iter();
            counts.find(|c| c.state == state).map_or(0, |c| c.count)
        };
        let units: u32 = self.counts.iter().map(|c| c.count).sum();
        if self.hosts.iter().all(|h| h.problem.is_some()) {
            return Status::new(
                State::NeedsYou,
                match self.hosts.as_slice() {
                    [] => "No agent may serve it".to_owned(),
                    [one] => format!("{} {}", one.id, one.problem.as_deref().unwrap_or_default()),
                    _ => "None of its agents can run its units".to_owned(),
                },
            );
        }
        let all = count(units, "unit", "units");
        match () {
            _ if of(State::Failed) > 0 => Status::new(
                State::Failed,
                format!("{} of {all} failed", of(State::Failed)),
            ),
            _ if of(State::NeedsYou) > 0 => Status::new(
                State::NeedsYou,
                match of(State::NeedsYou) {
                    1 => "1 unit needs you".to_owned(),
                    n => format!("{n} units need you"),
                },
            ),
            _ if !self.applying.is_empty() => Status::new(
                State::Working,
                format!("Applying {}", self.applying.join(", ")),
            ),
            _ if units == 0 => Status::new(State::Ok, "Ready, and has no units"),
            _ => Status::new(State::Ok, format!("{all} on it")),
        }
    }
}

impl Stands for StackSummary {
    fn standing_mut(&mut self) -> &mut Status {
        &mut self.standing
    }

    fn status(&self) -> Status {
        use HostRolloutState as S;
        if self.lock.as_ref().is_some_and(|l| l.unsure) {
            return Status::new(State::NeedsYou, CUT_OFF);
        }
        if let Some(lock) = self.lock.as_ref().filter(|l| !l.online && !l.finished) {
            let doing = match lock.operation.as_str() {
                "import" => "importing its state",
                _ => "applying it",
            };
            return Status::new(
                State::Failed,
                format!("Locked: {} went offline while {doing}", lock.host),
            );
        }
        if let Some(listed) = &self.listed {
            return listed.clone();
        }
        // A rollout that is done with it, or not at it yet, says no more
        // than what follows.
        if let Some(entry) = self.rollout.as_ref().map(|r| &r.entry)
            && (entry.needs_approval
                || !matches!(
                    entry.state,
                    S::Pending | S::Planned | S::Healthy | S::Skipped
                ))
        {
            return entry.standing.clone();
        }
        if let Some(why) = &self.waiting {
            return Status::new(State::NeedsYou, format!("No agent can run it: {why}"));
        }
        if self.health == HealthSummary::Failing {
            return Status::new(State::Failed, "Health checks failing");
        }
        if !self.declared {
            return Status::new(State::Waiting, "Removed, until a rollout lets go of it");
        }
        if !self.drift.is_empty() {
            let n = count(self.drift.len() as u32, "resource", "resources");
            let n = match self.drift.len() {
                1 => "1 resource differs".to_owned(),
                _ => format!("{n} differ"),
            };
            return Status::new(State::NeedsYou, format!("{n} from the configuration"));
        }
        if self.state.is_none() && self.applied_revision.is_none() {
            return Status::new(State::Waiting, "Nothing applied yet");
        }
        Status::new(State::Ok, "In sync")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use serde_json::{Value, json};

    /// `base` with the fields of `with` set.
    fn made<T: serde::de::DeserializeOwned>(mut base: Value, with: Value) -> T {
        let fields = with.as_object().expect("an object").clone();
        base.as_object_mut().expect("an object").extend(fields);
        serde_json::from_value(base).expect("a DTO")
    }

    fn row(with: Value) -> RolloutHost {
        let base = json!({
            "host": "pi-1", "phase": "home", "wave": null, "state": "pending",
            "updated_at": "2027-01-01T00:00:00Z",
        });
        made(base, with)
    }

    fn target(with: Value) -> HostSummary {
        let base = json!({
            "id": "pi-1", "status": "active", "connection": "online", "agent_labels": {},
            "labels": {}, "effective_labels": {}, "groups": [], "platform": null, "arch": null,
            "agent_version": null, "applied_revision": "r1", "health": "healthy",
            "health_at": null, "drifted": false, "first_seen": "2027-01-01T00:00:00Z",
            "last_seen": null,
        });
        made(base, with)
    }

    fn stack(with: Value) -> StackSummary {
        let base = json!({
            "name": "dns", "runner": "home", "declared": true, "health": "healthy",
            "applied_revision": "r1",
        });
        made(base, with)
    }

    fn rollout(with: Value) -> RolloutSummary {
        let base = json!({
            "id": "1", "revision": "r", "revision_message": "m", "state": "rolling",
            "started_at": "2027-01-01T00:00:00Z", "triggered_by": "c", "hosts_total": 4,
            "hosts_done": 1, "hosts_failed": 0, "current_phase": "canary",
        });
        made(base, with)
    }

    fn said(what: &impl Stands) -> (State, String) {
        let status = what.status();
        (status.state, status.message)
    }

    #[rstest]
    #[case::queued(json!({}), State::Waiting, "Queued")]
    #[case::planned(
        json!({"state": "planned", "plan_changes": 2, "plan_removals": 1}),
        State::Waiting, "3 changes planned"
    )]
    #[case::to_approve(
        json!({"state": "planned", "plan_changes": 1, "needs_approval": true}),
        State::NeedsYou, "1 change to approve"
    )]
    #[case::to_approve_meanwhile(
        json!({"state": "planned", "needs_approval": true, "plan_changes": 1,
            "waiting": {"kind": "needs", "reason": "grafana needs loki"}}),
        State::NeedsYou, "1 change to approve"
    )]
    #[case::waits_for_another(
        json!({"state": "planned", "waiting": {"kind": "needs", "reason": "grafana needs loki"}}),
        State::Waiting, "grafana needs loki"
    )]
    #[case::blocked_by_a_failure(
        json!({"state": "planned", "waiting": {"kind": "blocked", "reason": "pi-2 failed"}}),
        State::NeedsYou, "pi-2 failed"
    )]
    #[case::no_steward(
        json!({"kind": "workload", "workload": "loki"}),
        State::Waiting, "Nobody serves its target now"
    )]
    #[case::no_steward_since(
        json!({"kind": "workload", "workload": "loki", "error": "pi-1 went away"}),
        State::Waiting, "pi-1 went away"
    )]
    #[case::draining(
        json!({"state": "applying", "nodes": [
            {"cluster": "nomad", "state": "draining", "since": "2027-01-01T00:00:00Z"}]}),
        State::Working, "Draining its nomad node"
    )]
    #[case::failed(
        json!({"state": "failed", "error": "a: b: c", "error_detail": {"kind": "user", "message": "mkswap failed."}}),
        State::Failed, "mkswap failed"
    )]
    #[case::failed_without_a_word(
        json!({"state": "failed", "failed_module": "swap"}),
        State::Failed, "swap failed"
    )]
    #[case::rolled_back(json!({"state": "rolled_back"}), State::Failed, "Rolled back")]
    #[case::skipped(
        json!({"state": "skipped", "error": "Skipped by bob: board swap."}),
        State::Off, "Skipped by bob: board swap"
    )]
    #[case::unchanged(
        json!({"state": "healthy", "plan_changes": 0}),
        State::Ok, "Nothing to change"
    )]
    fn a_rollouts_target_says_why_it_stands_there(
        #[case] with: Value,
        #[case] state: State,
        #[case] message: &str,
    ) {
        assert_eq!(said(&row(with)), (state, message.to_owned()));
    }

    #[test]
    fn a_countdown_follows_what_is_awaited() {
        let until: DateTime<Utc> = "2027-01-01T00:10:00Z".parse().unwrap();
        let baking = row(json!({"state": "baking", "bake_until": until}));
        assert_eq!(baking.status().until, Some(until));
        let healthy = row(json!({"state": "healthy", "bake_until": until}));
        assert_eq!(healthy.status().until, None, "it is over");
    }

    #[rstest]
    #[case::healthy(json!({}), State::Ok, "Healthy")]
    #[case::asks_to_join(
        json!({"status": "pending", "connection": "offline"}),
        State::NeedsYou, "Asks to join the fleet"
    )]
    #[case::paused(json!({"status": "paused"}), State::Off, "Paused")]
    #[case::paused_and_failing(
        json!({"status": "paused", "health": "failing", "failing": ["nomad/api"]}),
        State::Off, "Paused, nomad/api failing"
    )]
    #[case::offline(
        json!({"connection": "offline", "health": "failing", "last_seen": Utc::now()}),
        State::Waiting, "Offline"
    )]
    #[case::offline_for_long(
        json!({"connection": "offline", "last_seen": "2026-12-01T00:00:00Z"}),
        State::NeedsYou, "Offline"
    )]
    #[case::failing_by_name(
        json!({"health": "failing", "failing": ["nomad/api", "apt/updates"]}),
        State::Failed, "nomad/api, apt/updates failing"
    )]
    #[case::failing_before_drifted(
        json!({"health": "failing", "drifted": true}),
        State::Failed, "Health checks failing; differs from the configuration too"
    )]
    #[case::a_unit_failed_to_apply(
        json!({"failed": ["host/web"], "drifted": true}),
        State::Failed, "host/web failed to apply"
    )]
    #[case::drifted(json!({"drifted": true}), State::NeedsYou, "Differs from the configuration")]
    #[case::new(
        json!({"health": "unknown", "applied_revision": null}),
        State::Waiting, "Nothing applied yet"
    )]
    #[case::a_cluster_has_no_agent_of_its_own(
        json!({"kind": "cluster", "connection": "offline", "cluster_status":
            {"executor": "pi-1", "workloads": 3, "failing": ["loki", "grafana"]}}),
        State::Failed, "loki, grafana failing"
    )]
    #[case::deploying(
        json!({"kind": "cluster", "cluster_status":
            {"executor": "pi-1", "workloads": 3, "deploying": [{"workload": "loki"}]}}),
        State::Working, "Deploying loki"
    )]
    #[case::no_steward(
        json!({"kind": "cluster", "health": "unknown", "cluster_status": {"workloads": 3}}),
        State::NeedsYou, "No agent serves it"
    )]
    #[case::steward_too_old(
        json!({"kind": "cluster", "cluster_status":
            {"workloads": 3, "outdated_agent": "s1"}}),
        State::NeedsYou, "Upgrade s1, the agent that serves it"
    )]
    #[case::unreachable(
        json!({"kind": "cluster", "cluster_status": {"reachable": false}}),
        State::Failed, "Cannot be reached"
    )]
    #[case::its_plugin_is_away(
        json!({"kind": "cluster", "cluster_status": {"steward": "notes-1", "workloads": 1,
            "reachable": false, "reachable_error": "an error of before",
            "away": {"name": "notes-1", "since": "2027-01-01T00:00:00Z"}}}),
        State::NeedsYou, "notes-1 is offline since 2027-01-01 00:00 UTC"
    )]
    #[case::its_plugin_is_paused(
        json!({"kind": "cluster", "cluster_status": {"workloads": 1, "away": {"name": "notes-1"}}}),
        State::NeedsYou, "notes-1 is paused, or waits for approval"
    )]
    fn a_target_says_the_most_pressing_thing(
        #[case] with: Value,
        #[case] state: State,
        #[case] message: &str,
    ) {
        assert_eq!(said(&target(with)), (state, message.to_owned()));
    }

    #[rstest]
    #[case::in_sync(json!({}), State::Ok, "In sync")]
    #[case::drifted(
        json!({"drift": [{"module": "dns", "kind": "k", "key": "a", "summary": "s"}]}),
        State::NeedsYou, "1 resource differs from the configuration"
    )]
    #[case::stranded(
        json!({"lock": {"host": "pi-1", "operation": "apply", "since": "2027-01-01T00:00:00Z"}}),
        State::Failed, "Locked: pi-1 went offline while applying it"
    )]
    #[case::being_stored(
        json!({"lock": {"host": "pi-1", "operation": "apply", "since": "2027-01-01T00:00:00Z",
            "finished": true}}),
        State::Ok, "In sync"
    )]
    fn a_stack_says_the_most_pressing_thing(
        #[case] with: Value,
        #[case] state: State,
        #[case] message: &str,
    ) {
        assert_eq!(said(&stack(with)), (state, message.to_owned()));
    }

    #[test]
    fn a_stack_in_a_rollout_stands_as_its_row_does() {
        let mut dns = stack(json!({}));
        let entry = row(
            json!({"kind": "stack", "state": "planned", "plan_changes": 2,
            "executor": "pi-1", "needs_approval": true}),
        );
        dns.rollout = Some(crate::StackRollout {
            id: "1".into(),
            name: None,
            revision: "r".into(),
            phase: "home".into(),
            entry: entry.stand(),
        });
        assert_eq!(said(&dns), (State::NeedsYou, "2 changes to approve".into()));
    }

    #[rstest]
    #[case::rolling(json!({}), State::Working, "Rolling out canary", Some(25))]
    #[case::to_approve(
        json!({"state": "awaiting_approval"}),
        State::NeedsYou, "Waits for approval of canary", Some(25)
    )]
    #[case::paused(
        json!({"state": "paused", "pause_reason": "1 of 1 failures"}),
        State::NeedsYou, "Paused: 1 of 1 failures", Some(25)
    )]
    #[case::paused_by_hand(
        json!({"state": "paused", "pause_reason": "paused by alice"}),
        State::NeedsYou, "Paused by alice", Some(25)
    )]
    #[case::superseded(
        json!({"state": "skipped", "end_reason": "superseded by 2", "superseded_by": "2"}),
        State::Off, "Superseded by 2", None
    )]
    #[case::completed_in_part(
        json!({"state": "completed", "hosts_failed": 2}),
        State::Ok, "Completed, 2 failed", None
    )]
    #[case::aborted(
        json!({"state": "aborted", "end_reason": "aborted by alice"}),
        State::Off, "aborted by alice", None
    )]
    #[case::its_cluster_is_not_ready(
        json!({"state": "planning", "waits_for": "lab is not ready: no leader"}),
        State::Working, "lab is not ready: no leader", None
    )]
    #[case::nothing_to_roll(json!({"hosts_total": 0, "hosts_done": 0}), State::Working, "Rolling out canary", None)]
    fn a_rollout_says_where_it_is(
        #[case] with: Value,
        #[case] state: State,
        #[case] message: &str,
        #[case] progress: Option<u8>,
    ) {
        let status = rollout(with).status();
        assert_eq!((status.state, status.message.as_str()), (state, message),);
        assert_eq!(status.progress, progress);
    }

    #[test]
    fn a_status_is_small_on_the_wire() {
        let status = Status::new(State::NeedsYou, "held.");
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json, json!({"state": "needs_you", "message": "held"}));
        assert_eq!(serde_json::from_value::<Status>(json).unwrap(), status);
    }
}
