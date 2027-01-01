//! One place that decides what colour a state is and what it is called, so a
//! failed host reads the same on the pipeline, in a table and in a pill.
//!
//! Colours are never chosen here directly: a [`Tone`] names a semantic token
//! (`--ok`, `--danger`, …) and the stylesheet maps it onto the active theme.

use buckle_api::{
    Connection, ErrorKind, HealthSummary, HostReboot, HostRolloutState, HostSummary, PhaseState,
    RevisionStatus, RolloutHost, RolloutState, State, Status,
};
use chrono::{DateTime, Utc};

/// How much attention something asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Danger,
    /// In motion: applying, planning, rolling.
    Active,
    /// Worth knowing, and no state at all: a kind, a hint.
    Info,
    /// Neither good nor bad: waiting, or left alone.
    Neutral,
}

impl Tone {
    /// The modifier class a pill (or anything else toned) takes.
    pub fn class(self) -> &'static str {
        match self {
            Tone::Ok => "tone-ok",
            Tone::Warn => "tone-warn",
            Tone::Danger => "tone-danger",
            Tone::Active => "tone-active",
            Tone::Info => "tone-info",
            Tone::Neutral => "tone-neutral",
        }
    }
}

impl From<State> for Tone {
    fn from(state: State) -> Self {
        match state {
            State::Ok => Tone::Ok,
            State::Working => Tone::Active,
            State::NeedsYou => Tone::Warn,
            State::Failed => Tone::Danger,
            State::Waiting | State::Off => Tone::Neutral,
        }
    }
}

/// The colour of whatever has one of the six states.
pub fn tone_of(state: impl Into<State>) -> Tone {
    Tone::from(state.into())
}

/// The class that gives an icon, a block or a pill the colour and the mark
/// of its state.
pub fn state_class(state: State) -> &'static str {
    match state {
        State::Waiting => "state--waiting",
        State::Working => "state--working",
        State::NeedsYou => "state--needs-you",
        State::Ok => "state--ok",
        State::Failed => "state--failed",
        State::Off => "state--off",
    }
}

/// A state as the address of a filtered list has it: `needs-you`.
pub fn slug(state: State) -> String {
    state.label().replace(' ', "-")
}

pub fn host_state_label(state: HostRolloutState) -> &'static str {
    match state {
        HostRolloutState::Pending => "pending",
        HostRolloutState::PlanPending => "plan pending",
        HostRolloutState::Planned => "planned",
        HostRolloutState::Held => "held",
        HostRolloutState::Applying => "applying",
        HostRolloutState::Rebooting => "rebooting",
        HostRolloutState::Baking => "baking",
        HostRolloutState::Healthy => "healthy",
        HostRolloutState::Failed => "failed",
        HostRolloutState::RolledBack => "rolled back",
        HostRolloutState::Skipped => "skipped",
    }
}

/// What a host block looks like: its rollout state, plus what the fleet's
/// latest reading says about the host itself. The two disagree on purpose
/// when it matters: a host the rollout calls healthy that the last drift
/// check found failing has regressed, and is drawn as failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockLook {
    pub classes: Vec<&'static str>,
    /// The one-line state for a tooltip and a screen reader.
    pub label: String,
}

/// Whether a target that the rollout has nothing against fails its health
/// checks now. A placement fails with its own workload, not the whole
/// cluster.
pub fn health_failing(entry: &RolloutHost, host: Option<&HostSummary>) -> bool {
    let settled = matches!(
        entry.state,
        HostRolloutState::Healthy | HostRolloutState::Baking | HostRolloutState::Applying
    );
    settled
        && host.is_some_and(|host| match &entry.workload {
            Some(w) => host
                .cluster_status
                .as_ref()
                .is_some_and(|s| s.failing.contains(w)),
            None => host.health == HealthSummary::Failing,
        })
}

/// How a target of a rollout stands, with what its own health says now.
pub fn standing_now(entry: &RolloutHost, host: Option<&HostSummary>) -> Status {
    let standing = entry.standing.clone();
    if !health_failing(entry, host) {
        return standing;
    }
    let was = match entry.state {
        HostRolloutState::Healthy => "Applied",
        _ => &standing.message,
    };
    let message = format!("{was}, but fails its health checks now");
    Status::new(State::Failed, message)
}

/// The shape of a block that is not a host's, and what it stands for: a
/// workload (or an old-style cluster row) is a diamond and a stack is
/// round, so neither reads as a host.
fn shape(entry: &RolloutHost) -> Option<(&'static str, &'static str)> {
    use buckle_api::TargetKind as K;
    match entry.kind {
        _ if super::units::is_placement(entry) => Some(("block--cluster", "workload")),
        K::Cluster | K::Workload => Some(("block--cluster", "cluster")),
        K::Stack => Some(("block--stack", "stack")),
        K::Host => None,
    }
}

pub fn block_look(entry: &RolloutHost, host: Option<&HostSummary>) -> BlockLook {
    let standing = standing_now(entry, host);
    let mut classes = vec!["block", state_class(standing.state)];
    let mut label = in_words(&standing);
    if let Some((class, kind)) = shape(entry) {
        classes.push(class);
        label = format!("{kind}, {label}");
    }
    if entry.removal {
        classes.push("block--removal");
        label.push_str(", removing");
    }

    // Its own rollback failed: an operator must look, whatever the state.
    if entry.needs_attention {
        classes.push("block--attention");
        label.push_str(", needs attention");
    }

    if let Some(host) = host {
        // A rebooting host is offline by design: the state says so already.
        if host.connection == Connection::Offline
            && entry.state != HostRolloutState::Rebooting
            && entry.kind == buckle_api::TargetKind::Host
        {
            classes.push("block--offline");
            label.push_str(", offline");
        }
    }

    if !entry.waived_checks.is_empty() {
        classes.push("block--waived");
        label.push_str(", checks waived");
    }

    BlockLook { classes, label }
}

/// A status as a screen reader says it: `needs you: 3 changes to approve`.
fn in_words(s: &Status) -> String {
    match s.message.as_str() {
        "" => s.state.label().to_owned(),
        message => format!("{}: {message}", s.state.label()),
    }
}

/// How a target outside the rollout on a fleet map looks: as the target
/// itself stands, since the rollout has no state for it.
pub fn outside_block_look(entry: &RolloutHost, host: Option<&HostSummary>) -> BlockLook {
    let standing = host.map(|h| h.standing.clone()).unwrap_or_default();
    let mut classes = vec!["block", state_class(standing.state)];
    let mut label = format!("not in this rollout, {}", in_words(&standing));
    if let Some((class, kind)) = shape(entry) {
        classes.push(class);
        label = format!("{kind}, {label}");
    }
    // Only a host has a connection of its own.
    if entry.kind == buckle_api::TargetKind::Host
        && host.is_some_and(|h| h.connection == Connection::Offline)
    {
        classes.push("block--offline");
    }
    BlockLook { classes, label }
}

pub fn rollout_state_label(state: RolloutState) -> &'static str {
    match state {
        RolloutState::Detected => "detected",
        RolloutState::Planning => "planning",
        RolloutState::AwaitingApproval => "awaiting approval",
        RolloutState::Rolling => "rolling",
        RolloutState::Baking => "baking",
        RolloutState::Paused => "paused",
        RolloutState::RollingBack => "rolling back",
        RolloutState::RolledBack => "rolled back",
        RolloutState::Completed => "completed",
        RolloutState::Aborted => "aborted",
        RolloutState::Skipped => "skipped",
    }
}

/// Whether a rollout has stopped for good. Only a live rollout has actions.
pub fn rollout_finished(state: RolloutState) -> bool {
    matches!(
        state,
        RolloutState::Completed
            | RolloutState::RolledBack
            | RolloutState::Aborted
            | RolloutState::Skipped
    )
}

/// Whether a rollout is in progress, as the server's `is_active` has it: a
/// rollout queued behind another (`detected`) is not, so it never takes the
/// running one's place.
pub fn rollout_active(state: RolloutState) -> bool {
    !rollout_finished(state) && state != RolloutState::Detected
}

pub fn phase_state_label(state: PhaseState) -> &'static str {
    match state {
        PhaseState::Pending => "pending",
        PhaseState::AwaitingApproval => "awaiting approval",
        PhaseState::Running => "running",
        PhaseState::Baking => "baking",
        PhaseState::Done => "done",
        PhaseState::Paused => "paused",
        PhaseState::Skipped => "skipped",
        PhaseState::Open => "open",
    }
}

pub fn revision_status_tone(status: RevisionStatus) -> Tone {
    match status {
        RevisionStatus::Valid => Tone::Ok,
        RevisionStatus::Rejected => Tone::Danger,
    }
}

/// A health check result (`pass`, `fail`, `unknown`, `flap`). The wire value
/// is a string so the server can add kinds; anything unrecognised waits to
/// be told.
pub fn check_state(status: &str) -> State {
    match status.to_ascii_lowercase().as_str() {
        "pass" | "passed" | "ok" | "healthy" => State::Ok,
        "fail" | "failed" | "failing" | "error" => State::Failed,
        "flap" | "flapping" | "warn" | "warning" => State::NeedsYou,
        "waived" | "paused" => State::Off,
        _ => State::Waiting,
    }
}

/// A run or audit outcome (`success`, `failed`, `rolled_back`, `denied`, …).
pub fn outcome_state(outcome: &str) -> State {
    let outcome = outcome.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|w| outcome.contains(w));
    if says(&["fail", "error", "roll", "denied", "refused"]) {
        State::Failed
    } else if outcome == "running" {
        State::Working
    } else if matches!(outcome.as_str(), "needs_attention" | "stale_plan") {
        State::NeedsYou
    } else if says(&["success", "succeeded", "ok", "applied", "no_change", "noop"]) {
        State::Ok
    } else {
        State::Off
    }
}

/// The tag on an error block: who should act on it.
pub fn error_kind_label(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::User => "user",
        ErrorKind::System => "system",
    }
}

pub fn error_kind_title(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::User => "Something the configuration author or an operator can fix",
        ErrorKind::System => "Something in Buckle or on the host that needs investigating",
    }
}

pub fn error_kind_class(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::User => "error-block--user",
        ErrorKind::System => "error-block--system",
    }
}

/// How loudly a rollout host's `error` is shown. The field carries notes as
/// well as failures (why a host was skipped, held or has no plan), and a
/// skip reason drawn in red would read as a failure.
pub fn host_error_tone(entry: &RolloutHost) -> Tone {
    if entry.needs_attention {
        return Tone::Danger;
    }
    match entry.state {
        HostRolloutState::Failed | HostRolloutState::RolledBack => Tone::Danger,
        HostRolloutState::Held => Tone::Warn,
        _ => Tone::Neutral,
    }
}

/// A rollout host's error in one line, for a tooltip: the structured
/// headline when there is one, the reported string otherwise.
pub fn host_error_headline(entry: &RolloutHost) -> Option<String> {
    let said = |e: &&str| !e.trim().is_empty();
    entry
        .error_detail
        .as_ref()
        .map(|e| e.message.as_str())
        .filter(said)
        .or_else(|| entry.error.as_deref().filter(said))
        .map(str::to_string)
}

/// The reboot a rollout host is still being waited for: rebooting, not yet
/// back, and not yet past its deadline.
pub fn awaited_reboot(entry: &RolloutHost, now: DateTime<Utc>) -> Option<&HostReboot> {
    entry.reboot.as_ref().filter(|r| {
        entry.state == HostRolloutState::Rebooting && r.back_at.is_none() && r.until > now
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use buckle_api::{HostStatus, Stands};
    use std::collections::BTreeMap;

    fn entry(state: HostRolloutState) -> RolloutHost {
        RolloutHost {
            standing: Default::default(),
            host: "pi-1".into(),
            phase: "canary".into(),
            wave: Some(1),
            state,
            plan_digest: None,
            plan_changes: None,
            plan_removals: None,
            failed_module: None,
            failed_checks: vec![],
            waived_checks: vec![],
            baseline_failing: vec![],
            error: None,
            updated_at: Utc::now(),
            bake_until: None,
            reboot: None,
            kind: Default::default(),
            step: 0,
            workload: None,
            executor: None,
            bake: None,
            preview: false,
            drifted_from: None,
            removal: false,
            earlier: vec![],
            total: None,
            waiting: None,
            nodes: vec![],
            needs_approval: false,
            needs_attention: false,
            error_detail: None,
            run_id: None,
        }
        .stand()
    }

    fn host(health: HealthSummary, connection: Connection) -> HostSummary {
        HostSummary {
            standing: Default::default(),
            id: "pi-1".into(),
            kind: Default::default(),
            cluster: None,
            status: HostStatus::Active,
            connection,
            agent_labels: BTreeMap::new(),
            labels: BTreeMap::new(),
            effective_labels: BTreeMap::new(),
            reserved_labels: Vec::new(),
            verified_tags: None,
            groups: vec![],
            platform: None,
            arch: None,
            agent_version: None,
            applied_revision: None,
            health,
            health_at: None,
            drifted: false,
            drift_at: None,
            first_seen: Utc::now(),
            last_seen: None,
            notes: String::new(),
            upgrade: None,
            cluster_status: None,
            failing: Vec::new(),
        }
    }

    #[test]
    fn every_state_has_its_own_mark() {
        let mut classes = State::ALL.map(state_class).to_vec();
        classes.sort();
        classes.dedup();
        assert_eq!(classes.len(), State::ALL.len(), "two would look the same");
    }

    #[test]
    fn what_a_server_says_in_words_has_a_state_too() {
        for (said, state) in [
            ("FAIL", State::Failed),
            ("pass", State::Ok),
            ("paused", State::Off),
            ("something-new", State::Waiting),
        ] {
            assert_eq!(check_state(said), state, "{said}");
        }
        for (said, state) in [
            ("success", State::Ok),
            ("no_change", State::Ok),
            ("apply_failed", State::Failed),
            ("rolled_back", State::Failed),
            ("denied", State::Failed),
            ("superseded", State::Off),
            ("running", State::Working),
            ("needs_attention", State::NeedsYou),
            ("stale_plan", State::NeedsYou),
        ] {
            assert_eq!(outcome_state(said), state, "{said}");
        }
    }

    #[test]
    fn a_block_shows_the_hosts_own_health_when_it_contradicts_the_rollout() {
        let healthy = entry(HostRolloutState::Healthy);
        let plain = block_look(
            &healthy,
            Some(&host(HealthSummary::Healthy, Connection::Online)),
        );
        assert_eq!(plain.classes, vec!["block", "state--ok"]);
        assert_eq!(plain.label, "ok: Applied and healthy");

        let regressed = block_look(
            &healthy,
            Some(&host(HealthSummary::Failing, Connection::Offline)),
        );
        assert!(regressed.classes.contains(&"state--failed"), "not as ok");
        assert!(regressed.classes.contains(&"block--offline"));
        assert!(
            regressed
                .label
                .contains("fails its health checks now, offline")
        );

        // A host that has not been touched yet is not "regressed" by a failing
        // reading: that is what the baseline hold is for.
        let pending = block_look(
            &entry(HostRolloutState::Pending),
            Some(&host(HealthSummary::Failing, Connection::Online)),
        );
        assert!(pending.classes.contains(&"state--waiting"));

        // Offline is what a reboot looks like, not news.
        let rebooting = block_look(
            &entry(HostRolloutState::Rebooting),
            Some(&host(HealthSummary::Healthy, Connection::Offline)),
        );
        assert_eq!(rebooting.classes, vec!["block", "state--working"]);
    }

    #[test]
    fn a_stale_plan_is_marked_until_the_host_is_finished() {
        let mut planned = entry(HostRolloutState::Planned);
        planned.needs_approval = true;
        assert!(
            block_look(&planned.stand(), None)
                .classes
                .contains(&"state--needs-you")
        );
        let mut done = entry(HostRolloutState::Healthy);
        done.needs_approval = true;
        assert!(
            !block_look(&done.stand(), None)
                .classes
                .contains(&"state--needs-you")
        );
        let mut waived = entry(HostRolloutState::Baking);
        waived.waived_checks = vec!["nomad/api".into()];
        assert!(block_look(&waived, None).label.ends_with("checks waived"));
    }

    #[test]
    fn a_host_whose_own_rollback_failed_needs_attention() {
        let mut stuck = entry(HostRolloutState::Failed);
        stuck.needs_attention = true;
        let look = block_look(&stuck, None);
        assert!(look.classes.contains(&"block--attention"));
        assert!(look.label.ends_with("needs attention"));
        assert!(
            !block_look(&entry(HostRolloutState::Failed), None)
                .classes
                .contains(&"block--attention")
        );
    }

    #[test]
    fn a_host_error_is_only_red_when_something_failed() {
        let mut skipped = entry(HostRolloutState::Skipped);
        skipped.error = Some("Skipped by bob: board swap.".into());
        assert_eq!(host_error_tone(&skipped), Tone::Neutral);
        assert_eq!(host_error_tone(&entry(HostRolloutState::Held)), Tone::Warn);
        assert_eq!(
            host_error_tone(&entry(HostRolloutState::Failed)),
            Tone::Danger
        );
        let mut stuck = entry(HostRolloutState::RolledBack);
        stuck.needs_attention = true;
        assert_eq!(host_error_tone(&stuck), Tone::Danger);
    }

    #[test]
    fn a_tooltip_prefers_the_structured_headline() {
        let mut e = entry(HostRolloutState::Failed);
        assert_eq!(host_error_headline(&e), None);
        e.error = Some("a: b: c".into());
        assert_eq!(host_error_headline(&e).as_deref(), Some("a: b: c"));
        e.error_detail = Some(buckle_api::ErrorView::user("nomad failed"));
        assert_eq!(host_error_headline(&e).as_deref(), Some("nomad failed"));
        // A structured error with nothing to say does not hide the string.
        e.error_detail = Some(buckle_api::ErrorView::user("  "));
        assert_eq!(host_error_headline(&e).as_deref(), Some("a: b: c"));
        e.error = Some(String::new());
        assert_eq!(host_error_headline(&e), None);
        assert_eq!(error_kind_label(ErrorKind::User), "user");
        assert_eq!(error_kind_label(ErrorKind::System), "system");
        assert_ne!(
            error_kind_class(ErrorKind::User),
            error_kind_class(ErrorKind::System)
        );
    }

    #[test]
    fn only_terminal_rollouts_count_as_finished() {
        assert!(rollout_finished(RolloutState::Completed));
        assert!(rollout_finished(RolloutState::Aborted));
        assert!(rollout_finished(RolloutState::RolledBack));
        assert!(rollout_finished(RolloutState::Skipped));
        assert!(!rollout_finished(RolloutState::Paused));
        assert!(!rollout_finished(RolloutState::RollingBack));
    }
}
