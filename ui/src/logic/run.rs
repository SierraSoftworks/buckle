//! What a run report says, decided once: the colour, glyph and name of every
//! run, module and step state, which modules open by default, how long
//! things took, and what a host is doing right now.

use buckle_api::{
    LiveEvent, ModuleReport, ModuleState, RunProgress, RunReport, RunState, RunSummary, StepReport,
    StepState,
};
use chrono::{DateTime, Utc};

use super::areas::Runs;
use super::fleet_plan::Tally;
use super::live::EventLog;
use super::tone::Tone;

pub fn run_label(state: RunState) -> &'static str {
    match state {
        RunState::Pending => "pending",
        RunState::Running => "running",
        RunState::Succeeded => "succeeded",
        RunState::Failed => "failed",
        RunState::NeedsAttention => "needs attention",
        RunState::RolledBack => "rolled back",
        RunState::StalePlan => "stale plan",
    }
}

pub fn run_tone(state: RunState) -> Tone {
    match state {
        RunState::Pending => Tone::Neutral,
        RunState::Running => Tone::Active,
        RunState::Succeeded => Tone::Ok,
        RunState::Failed => Tone::Danger,
        RunState::NeedsAttention | RunState::StalePlan => Tone::Warn,
        RunState::RolledBack => Tone::Mute,
    }
}

/// Whether a run has ended, one way or another.
pub fn run_finished(state: RunState) -> bool {
    !matches!(state, RunState::Pending | RunState::Running)
}

pub fn module_label(state: ModuleState) -> &'static str {
    match state {
        ModuleState::Pending => "pending",
        ModuleState::Running => "running",
        ModuleState::Applied => "applied",
        ModuleState::Unchanged => "unchanged",
        ModuleState::Failed => "failed",
        ModuleState::Unhealthy => "unhealthy",
        ModuleState::RolledBack => "rolled back",
        ModuleState::NotStarted => "not started",
        ModuleState::Deferred => "deferred",
        ModuleState::Indeterminate => "indeterminate",
        ModuleState::Blocked => "blocked",
        ModuleState::Skipped => "skipped",
    }
}

pub fn module_tone(state: ModuleState) -> Tone {
    match state {
        ModuleState::Pending
        | ModuleState::Unchanged
        | ModuleState::NotStarted
        | ModuleState::Skipped => Tone::Neutral,
        ModuleState::Running => Tone::Active,
        ModuleState::Applied => Tone::Ok,
        ModuleState::Failed | ModuleState::Unhealthy => Tone::Danger,
        ModuleState::RolledBack => Tone::Mute,
        ModuleState::Deferred => Tone::Info,
        ModuleState::Indeterminate | ModuleState::Blocked => Tone::Warn,
    }
}

/// The BEM modifier and `data-state` of a module (`run-module--rolled-back`).
pub fn module_slug(state: ModuleState) -> &'static str {
    match state {
        ModuleState::Pending => "pending",
        ModuleState::Running => "running",
        ModuleState::Applied => "applied",
        ModuleState::Unchanged => "unchanged",
        ModuleState::Failed => "failed",
        ModuleState::Unhealthy => "unhealthy",
        ModuleState::RolledBack => "rolled-back",
        ModuleState::NotStarted => "not-started",
        ModuleState::Deferred => "deferred",
        ModuleState::Indeterminate => "indeterminate",
        ModuleState::Blocked => "blocked",
        ModuleState::Skipped => "skipped",
    }
}

pub fn step_label(state: StepState) -> &'static str {
    match state {
        StepState::Pending => "pending",
        StepState::Running => "running",
        StepState::Changed => "changed",
        StepState::Unchanged => "unchanged",
        StepState::Failed => "failed",
        StepState::Blocked => "blocked",
        StepState::Skipped => "skipped",
        StepState::NotRun => "not run",
        StepState::RolledBack => "rolled back",
    }
}

/// Pending grey, running the accent, changed green, unchanged muted, failed
/// red, blocked amber, skipped and not run dim, rolled back purple.
pub fn step_tone(state: StepState) -> Tone {
    match state {
        StepState::Pending | StepState::Unchanged | StepState::Skipped | StepState::NotRun => {
            Tone::Neutral
        }
        StepState::Running => Tone::Active,
        StepState::Changed => Tone::Ok,
        StepState::Failed => Tone::Danger,
        StepState::Blocked => Tone::Warn,
        StepState::RolledBack => Tone::Mute,
    }
}

/// A glyph per state, so the states differ by shape as well as colour.
pub fn step_glyph(state: StepState) -> &'static str {
    match state {
        StepState::Pending => "○",
        StepState::Running => "◉",
        StepState::Changed => "✓",
        StepState::Unchanged => "=",
        StepState::Failed => "✕",
        StepState::Blocked => "!",
        StepState::Skipped => "↷",
        StepState::NotRun => "–",
        StepState::RolledBack => "↶",
    }
}

/// The BEM modifier and `data-state` of a step (`run-step--not-run`).
pub fn step_slug(state: StepState) -> &'static str {
    match state {
        StepState::Pending => "pending",
        StepState::Running => "running",
        StepState::Changed => "changed",
        StepState::Unchanged => "unchanged",
        StepState::Failed => "failed",
        StepState::Blocked => "blocked",
        StepState::Skipped => "skipped",
        StepState::NotRun => "not-run",
        StepState::RolledBack => "rolled-back",
    }
}

/// Every step state, in the order a legend would list them.
#[cfg(test)]
pub const STEP_STATES: &[StepState] = &[
    StepState::Pending,
    StepState::Running,
    StepState::Changed,
    StepState::Unchanged,
    StepState::Failed,
    StepState::Blocked,
    StepState::Skipped,
    StepState::NotRun,
    StepState::RolledBack,
];

/// The tone of the error under a step or module of the given tone: a
/// blocked step's reason is a warning and a rolled-back module's cause takes
/// the rollback's colour; anything else is a failure.
pub fn error_tone(tone: Tone) -> Tone {
    match tone {
        Tone::Warn | Tone::Mute => tone,
        _ => Tone::Danger,
    }
}

/// A module state an operator has to read: it failed, its health failed, it
/// was rolled back, steps stayed blocked, or it could not be decided.
pub fn module_problem(state: ModuleState) -> bool {
    matches!(
        state,
        ModuleState::Failed
            | ModuleState::Unhealthy
            | ModuleState::RolledBack
            | ModuleState::Blocked
            | ModuleState::Indeterminate
    )
}

/// Whether a module needs reading: a problem state, an error of its own, or
/// a failed or blocked step (which a live update can report before the
/// module's own state follows).
pub fn module_has_problem(m: &ModuleReport) -> bool {
    module_problem(m.state)
        || m.error.is_some()
        || m.steps
            .iter()
            .chain(&m.handlers)
            .any(|s| matches!(s.state, StepState::Failed | StepState::Blocked))
}

/// Problems open by default, and so does the module that is running, since
/// it is the one being watched; everything else starts collapsed.
pub fn expanded_by_default(m: &ModuleReport) -> bool {
    module_has_problem(m) || m.state == ModuleState::Running
}

/// The step a module is on: the first running task, else a running handler.
pub fn current_step(m: &ModuleReport) -> Option<&StepReport> {
    m.steps
        .iter()
        .chain(&m.handlers)
        .find(|s| s.state == StepState::Running)
}

/// The step's key without its kind, since the kind is shown beside it:
/// `file.template[/etc/x]` → `/etc/x`, and a removal's resource without
/// its module too: `nomad/file.copy[/etc/x]` → `/etc/x`. An id of another
/// shape is kept whole.
pub fn step_key<'a>(kind: &str, id: &'a str) -> &'a str {
    let bare = |id: &'a str| {
        id.strip_prefix(kind)
            .and_then(|rest| rest.strip_prefix('['))
            .and_then(|rest| rest.strip_suffix(']'))
            .filter(|key| !key.is_empty())
    };
    bare(id)
        .or_else(|| {
            id.split_once('/')
                .filter(|(module, _)| !module.contains('['))
                .and_then(|(_, rest)| bare(rest))
        })
        .unwrap_or(id)
}

/// The module of a removal's resource (`nomad/file.copy[/etc/x]` → `nomad`).
pub fn resource_module(resource: &str) -> Option<&str> {
    resource
        .split_once('/')
        .map(|(module, _)| module)
        .filter(|module| !module.is_empty() && !module.contains('['))
}

/// What a module's tasks change, by the shape of their planned change; a
/// task the report gives no shape for counts as a modification once it has
/// changed something. Handlers change nothing of their own.
pub fn module_tally(m: &ModuleReport) -> Tally {
    m.steps.iter().fold(Tally::default(), |t, s| {
        let mut one = Tally::default();
        match (s.diff, s.state) {
            (Some(buckle_api::DiffKind::Create), _) => one.create = 1,
            (Some(buckle_api::DiffKind::Delete), _) => one.remove = 1,
            (Some(buckle_api::DiffKind::Replace), _) => (one.create, one.remove) = (1, 1),
            (Some(_), _) | (None, StepState::Changed) => one.modify = 1,
            (None, _) => {}
        }
        t.sum(one)
    })
}

/// A run's changes: its modules' and its removals'.
pub fn run_tally(r: &RunReport) -> Tally {
    r.modules.iter().map(module_tally).fold(
        Tally {
            remove: r.removals.len(),
            ..Tally::default()
        },
        Tally::sum,
    )
}

/// How long something took, or has been running so far: the reported
/// duration, else the span between its timestamps, else (while running) the
/// time since it started.
pub fn elapsed_ms(
    duration_ms: Option<u64>,
    started: Option<DateTime<Utc>>,
    finished: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    running: bool,
) -> Option<u64> {
    if duration_ms.is_some() {
        return duration_ms;
    }
    let started = started?;
    let end = match finished {
        Some(f) => f,
        None if running => now,
        None => return None,
    };
    Some(end.signed_duration_since(started).num_milliseconds().max(0) as u64)
}

/// Steps finished out of all of them (tasks, handlers and removals), for a
/// progress bar.
pub fn step_progress(r: &RunReport) -> (u32, u32) {
    let s = &r.counts.steps;
    let total = s.pending
        + s.running
        + s.changed
        + s.unchanged
        + s.failed
        + s.blocked
        + s.skipped
        + s.not_run
        + s.rolled_back;
    (total - s.pending - s.running, total)
}

/// What a live update did to the report it was offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The report now reflects it.
    Changed,
    /// About another host or another run: nothing to do here.
    Ignored,
    /// About this run, but it names a module or step the report does not
    /// hold (a deferred module was planned since, or updates were missed):
    /// the report has to be fetched again.
    Refetch,
}

/// Where in a report an update lands.
enum Target {
    Run,
    Module(usize),
    Task(usize, usize),
    Handler(usize, usize),
    Removal(usize),
}

fn target(report: &RunReport, p: &RunProgress) -> Option<Target> {
    // A removal is addressed by its resource (`module/kind[key]`), as the
    // step of its module or on its own.
    let removal = |id: &str| {
        report
            .removals
            .iter()
            .position(|r| r.resource == id)
            .map(Target::Removal)
    };
    match (&p.module, &p.step) {
        (None, None) => Some(Target::Run),
        (None, Some(step)) => removal(step),
        (Some(module), step) => {
            let Some(i) = report.modules.iter().position(|m| &m.name == module) else {
                return step
                    .as_ref()
                    .and_then(|s| removal(&format!("{module}/{s}")));
            };
            let Some(step) = step else {
                return Some(Target::Module(i));
            };
            let m = &report.modules[i];
            if let Some(j) = m.steps.iter().position(|s| &s.id == step) {
                Some(Target::Task(i, j))
            } else if let Some(j) = m.handlers.iter().position(|s| &s.id == step) {
                Some(Target::Handler(i, j))
            } else {
                removal(&format!("{module}/{step}")).or_else(|| removal(step))
            }
        }
    }
}

/// A fresh attempt (pending or running again) clears the error of the last
/// one unless the update brings its own.
fn fresh(step: StepState) -> bool {
    matches!(step, StepState::Pending | StepState::Running)
}

fn apply_step(s: &mut StepReport, p: &RunProgress) {
    if let Some(state) = p.step_state {
        match state {
            // Started (again): the last attempt's times are not this one's.
            StepState::Running if s.state != StepState::Running => {
                s.started_at = Some(p.at);
                s.finished_at = None;
                s.duration_ms = None;
            }
            StepState::Running => {}
            // Planned again: it has not run yet.
            StepState::Pending => {
                s.started_at = None;
                s.finished_at = None;
                s.duration_ms = None;
            }
            _ if s.finished_at.is_none() => s.finished_at = Some(p.at),
            _ => {}
        }
        s.state = state;
    }
    if let Some(result) = &p.result {
        s.result = Some(result.clone());
    }
    match &p.error {
        Some(e) => s.error = Some(e.clone()),
        None if fresh(s.state) => s.error = None,
        None => {}
    }
}

fn apply_module(m: &mut ModuleReport, p: &RunProgress, own_error: bool) {
    let Some(state) = p.module_state else {
        return;
    };
    match state {
        // Started (again), as for a step: a retry's time is its own.
        ModuleState::Running if m.state != ModuleState::Running => {
            m.started_at = Some(p.at);
            m.finished_at = None;
            m.duration_ms = None;
        }
        ModuleState::Running => {}
        ModuleState::Pending | ModuleState::Deferred => {
            m.started_at = None;
            m.finished_at = None;
            m.duration_ms = None;
        }
        _ if m.finished_at.is_none() => m.finished_at = Some(p.at),
        _ => {}
    }
    m.state = state;
    if own_error {
        match &p.error {
            Some(e) => m.error = Some(e.clone()),
            None if matches!(state, ModuleState::Pending | ModuleState::Running) => m.error = None,
            None => {}
        }
    }
}

/// Applies a live update for one step or module (or the run itself) to a
/// report: the state, result and error it carries, the times implied, the
/// module's change count, and the counts recomputed. An update for another
/// host or run is ignored; one naming something the report does not hold
/// asks for a refetch and leaves the report as it was.
pub fn apply_progress(report: &mut RunReport, p: &RunProgress) -> Applied {
    if p.host != report.host || p.run_id != report.id {
        return Applied::Ignored;
    }
    let Some(target) = target(report, p) else {
        return Applied::Refetch;
    };
    report.state = p.run_state;
    if p.at > report.updated_at {
        report.updated_at = p.at;
    }
    match target {
        Target::Run => {
            if let Some(e) = &p.error {
                report.error = Some(e.clone());
            }
        }
        Target::Module(i) => apply_module(&mut report.modules[i], p, true),
        Target::Task(i, j) | Target::Handler(i, j) => {
            let m = &mut report.modules[i];
            let step = if matches!(target, Target::Task(..)) {
                &mut m.steps[j]
            } else {
                &mut m.handlers[j]
            };
            apply_step(step, p);
            if p.module_state.is_some() {
                apply_module(m, p, false);
            } else if p.step_state == Some(StepState::Running)
                && matches!(
                    m.state,
                    ModuleState::Pending | ModuleState::NotStarted | ModuleState::Deferred
                )
            {
                // A step started before the module's own update arrived.
                m.state = ModuleState::Running;
                m.started_at = Some(p.at);
                m.finished_at = None;
                m.duration_ms = None;
            }
            m.changes = m
                .steps
                .iter()
                .filter(|s| s.state == StepState::Changed)
                .count() as u32;
        }
        Target::Removal(j) => {
            let r = &mut report.removals[j];
            if let Some(state) = p.step_state {
                r.state = state;
            }
            match &p.error {
                Some(e) => r.error = Some(e.clone()),
                None if fresh(r.state) => r.error = None,
                None => {}
            }
        }
    }
    if report.state == RunState::Running {
        report.started_at.get_or_insert(p.at);
    }
    if run_finished(report.state) && report.finished_at.is_none() {
        report.finished_at = Some(p.at);
    }
    report.recount();
    Applied::Changed
}

/// Which live updates a view of one run takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    pub host: String,
    /// Only the run of this rollout (a rollout page's host drawer): an
    /// update must name it, since a run outside any rollout (drift
    /// correction, a local rollback) on the same host names none.
    pub rollout: Option<String>,
    /// An update about another run of the host means the one held is no
    /// longer the one to show (a retry started a new run), so fetch again.
    pub follow: bool,
}

/// Offers an update to the report a view holds, or to a view that holds
/// none yet (the host had not started): applied, ignored, or a reason to
/// fetch the report again.
pub fn follow(held: Option<&mut RunReport>, p: &RunProgress, watch: &Watch) -> Applied {
    if p.host != watch.host {
        return Applied::Ignored;
    }
    if watch.rollout.is_some() && p.rollout_id != watch.rollout {
        return Applied::Ignored;
    }
    match held {
        Some(report) if report.id == p.run_id => apply_progress(report, p),
        _ if watch.follow => Applied::Refetch,
        _ => Applied::Ignored,
    }
}

/// Keeps a host's list of runs current from the updates after `base` (the
/// sequence number the list was fetched at; `None` when it never loaded, so
/// every update still in the log counts), and returns the sequence number
/// of the newest update about a run the list does not hold. A caller fetches
/// the list again for it, and, should that fail, again on the next such
/// update, whose number is higher.
pub fn follow_run_list(
    list: &mut [RunSummary],
    host: &str,
    base: Option<u64>,
    log: &EventLog,
) -> Option<u64> {
    let from = base.unwrap_or_else(|| log.oldest());
    let events = log.since(from)?;
    let mut newest = None;
    for (i, event) in events.iter().enumerate() {
        if let LiveEvent::RunProgress { progress } = &**event
            && !apply_run_list(list, host, progress)
        {
            newest = Some(from + 1 + i as u64);
        }
    }
    newest
}

/// What the "local" mark on a run means, for its tooltip: `user` applied
/// the host's revision again from the host's own command line.
pub fn local_run_title(user: &str) -> String {
    format!(
        "{user} ran `buckle apply` on the host itself: its revision applied again, outside any rollout"
    )
}

/// What an update the report cannot take is about, so that the same
/// question is not asked again before the last answer is in: the run, when
/// it is not the run held (or none is); the module, when the report does
/// not have it (a deferred module just planned, all its steps new); the
/// step otherwise.
pub fn refetch_key(held: Option<&RunReport>, p: &RunProgress) -> String {
    let step = p.step.as_deref().unwrap_or("");
    match (held, &p.module) {
        (Some(r), Some(m)) if r.id == p.run_id => {
            if r.modules.iter().any(|x| x.name == *m) {
                format!("{}|{m}|{step}", p.run_id)
            } else {
                format!("{}|{m}", p.run_id)
            }
        }
        (Some(r), None) if r.id == p.run_id => format!("{}||{step}", p.run_id),
        _ => p.run_id.clone(),
    }
}

/// How long to wait before fetching a report again for the `attempt`th
/// time about the same thing: at once the first time, then half a second,
/// doubling up to fifteen seconds.
pub fn refetch_delay(attempt: u32) -> u32 {
    match attempt {
        0 => 0,
        n => (500u32 << (n - 1).min(5)).min(15_000),
    }
}

/// Paces the refetches a report's updates ask for, so a server that is
/// slow to learn of a new step is not asked once per update: nothing while
/// a fetch is in flight, the first fetch for a question at once, and the
/// same question again (the last answer did not have it yet) only after a
/// growing wait.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefetchPolicy {
    last: Option<String>,
    attempts: u32,
}

impl RefetchPolicy {
    /// Milliseconds to wait before fetching again for `question`, or `None`
    /// to not fetch (nothing to ask, or a fetch is in flight).
    pub fn next(&mut self, question: Option<&str>, in_flight: bool) -> Option<u32> {
        if in_flight {
            return None;
        }
        let Some(question) = question else {
            *self = Self::default();
            return None;
        };
        if self.last.as_deref() == Some(question) {
            self.attempts += 1;
        } else {
            self.last = Some(question.to_string());
            self.attempts = 0;
        }
        Some(refetch_delay(self.attempts))
    }
}

/// The run a host page follows: the run of the newest update seen for the
/// host since the page loaded, else the latest run its detail named.
pub fn newest_run<'a>(
    held: Option<&str>,
    host: &str,
    events: impl IntoIterator<Item = &'a LiveEvent>,
) -> Option<String> {
    events
        .into_iter()
        .filter_map(|e| match e {
            LiveEvent::RunProgress { progress } if progress.host == host => {
                Some(progress.run_id.clone())
            }
            _ => None,
        })
        .last()
        .or_else(|| held.map(str::to_string))
}

/// Keeps a host's list of runs current from an update: the run's state
/// changes in place. Returns false when the run is not in the list (a new
/// run started), so the caller fetches the list again.
pub fn apply_run_list(list: &mut [RunSummary], host: &str, p: &RunProgress) -> bool {
    if p.host != host {
        return true;
    }
    match list.iter_mut().find(|r| r.id == p.run_id) {
        Some(run) => {
            run.state = Some(p.run_state);
            true
        }
        None => false,
    }
}

/// What a host is doing right now: the module it is in and, when known,
/// the step, with how far the step got (a deployment's healthy allocations).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub module: String,
    pub step: Option<String>,
    pub progress: Option<String>,
}

impl Activity {
    /// `nomad › file.template[/etc/nomad.d/nomad.hcl]`, then its progress:
    /// `atuin › nomad.job[default/atuin] · deploying: server 1/2 healthy`.
    pub fn describe(&self) -> String {
        let mut text = match &self.step {
            Some(step) => format!("{} › {}", self.module, step),
            None => self.module.clone(),
        };
        if let Some(p) = &self.progress {
            text.push_str(&format!(" · {p}"));
        }
        text
    }
}

/// The module a report is in and the step it is on, while it runs.
pub fn activity(r: &RunReport) -> Option<Activity> {
    if run_finished(r.state) {
        return None;
    }
    let module = r
        .modules
        .iter()
        .find(|m| m.state == ModuleState::Running)
        .or_else(|| r.modules.iter().find(|m| current_step(m).is_some()))?;
    let step = current_step(module);
    Some(Activity {
        module: module.name.clone(),
        step: step.map(|s| s.id.clone()),
        progress: step.and_then(|s| s.result.clone()),
    })
}

/// A run the host has been given but has not started.
pub const WAITING_TO_START: &str = "waiting for the agent to start";

/// What a target is doing, for its block: the step it is on, or that its
/// agent has yet to start on the plan it was handed.
pub fn doing(r: &RunReport) -> Option<String> {
    match activity(r) {
        Some(a) => Some(a.describe()),
        None => (r.state == RunState::Pending).then(|| WAITING_TO_START.to_owned()),
    }
}

/// Applies an update to the rollout's run it is of. What the runs cannot
/// take is returned as a question ([`refetch_key`]), to fetch them again
/// for: a run they lack (a target just started, or was retried), a module
/// planned on the way, or a step that did something. They hold no step that
/// changes nothing, so one of those is let pass.
pub fn follow_runs(runs: &mut Runs, rollout: &str, p: &RunProgress) -> Option<String> {
    if p.rollout_id.as_deref() != Some(rollout) {
        return None;
    }
    let Some(run) = runs.values_mut().find(|r| r.report.id == p.run_id) else {
        return Some(refetch_key(None, p));
    };
    if apply_progress(&mut run.report, p) == Applied::Refetch {
        let module = run
            .report
            .modules
            .iter()
            .find(|m| Some(&m.name) == p.module.as_ref());
        let started = p.step_state == Some(StepState::Running);
        let passing = p.step.is_some()
            && (started
                || matches!(
                    p.step_state,
                    None | Some(StepState::Pending | StepState::Unchanged)
                ));
        let Some(module) = module.filter(|_| passing) else {
            return Some(refetch_key(Some(&run.report), p));
        };
        // The step says its module started, as it would have for one held.
        let starts = started && module.state == ModuleState::Pending;
        let rest = RunProgress {
            module_state: p.module_state.or(starts.then_some(ModuleState::Running)),
            step: None,
            step_state: None,
            result: None,
            error: None,
            ..p.clone()
        };
        apply_progress(&mut run.report, &rest);
    }
    // A module applied by an earlier attempt that turns out to have more to
    // do stands as this attempt has it.
    if let Some(name) = &p.module
        && run.earlier.contains_key(name)
        && !matches!(
            p.module_state,
            None | Some(ModuleState::Pending | ModuleState::Running | ModuleState::Unchanged)
        )
    {
        run.earlier.remove(name);
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use buckle_api::{ErrorView, RunCounts};

    pub fn step(id: &str, state: StepState) -> StepReport {
        StepReport {
            id: format!("file.copy[{id}]"),
            kind: "file.copy".into(),
            name: None,
            summary: format!("copy {id}"),
            state,
            result: None,
            output: None,
            diff: None,
            destructive: false,
            handler: false,
            started_at: None,
            finished_at: None,
            duration_ms: None,
            error: None,
        }
    }

    pub fn module(name: &str, state: ModuleState, steps: Vec<StepReport>) -> ModuleReport {
        ModuleReport {
            name: name.into(),
            state,
            note: None,
            started_at: None,
            finished_at: None,
            duration_ms: None,
            changes: 0,
            error: None,
            steps,
            handlers: vec![],
            health: vec![],
        }
    }

    pub fn report(modules: Vec<ModuleReport>) -> RunReport {
        let mut r = RunReport {
            id: "run-1".into(),
            host: "pi-1".into(),
            revision: "abc".into(),
            plan_digest: "d1".into(),
            rollout_id: Some("42".into()),
            state: RunState::Running,
            started_at: None,
            finished_at: None,
            updated_at: Utc::now(),
            counts: RunCounts::default(),
            modules,
            removals: vec![],
            error: None,
            trace_id: None,
            trace_url: None,
            action: None,
            local: None,
        };
        r.recount();
        r
    }

    #[test]
    fn a_module_counts_its_changes_by_their_shape() {
        use buckle_api::DiffKind;
        let shaped = |id, diff, state| StepReport {
            diff,
            ..step(id, state)
        };
        let m = module(
            "nomad",
            ModuleState::Applied,
            vec![
                shaped("a", Some(DiffKind::Create), StepState::Changed),
                shaped("b", Some(DiffKind::Update), StepState::Pending),
                shaped("c", Some(DiffKind::Opaque), StepState::Changed),
                shaped("d", Some(DiffKind::Delete), StepState::Failed),
                shaped("e", None, StepState::Changed),
                shaped("f", None, StepState::Unchanged),
            ],
        );
        let t = module_tally(&m);
        assert_eq!((t.create, t.modify, t.remove), (1, 3, 1));
        let mut r = report(vec![m]);
        r.removals.push(buckle_api::RemovalReport {
            resource: "nomad/file.copy[/x]".into(),
            kind: "file.copy".into(),
            summary: "remove /x".into(),
            state: StepState::Pending,
            caution: false,
            error: None,
        });
        assert_eq!(run_tally(&r).remove, 2, "removals count as removals");
    }

    #[test]
    fn every_step_state_has_its_own_glyph_slug_and_label() {
        for list in [
            STEP_STATES
                .iter()
                .map(|s| step_glyph(*s))
                .collect::<Vec<_>>(),
            STEP_STATES.iter().map(|s| step_slug(*s)).collect(),
            STEP_STATES.iter().map(|s| step_label(*s)).collect(),
        ] {
            let mut unique = list.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(
                unique.len(),
                STEP_STATES.len(),
                "two states look alike: {list:?}"
            );
        }
    }

    #[test]
    fn step_states_take_the_colours_a_reader_expects() {
        assert_eq!(step_tone(StepState::Pending), Tone::Neutral);
        assert_eq!(step_tone(StepState::Running), Tone::Active);
        assert_eq!(step_tone(StepState::Changed), Tone::Ok);
        assert_eq!(step_tone(StepState::Unchanged), Tone::Neutral);
        assert_eq!(step_tone(StepState::Failed), Tone::Danger);
        assert_eq!(step_tone(StepState::Blocked), Tone::Warn);
        assert_eq!(step_tone(StepState::Skipped), Tone::Neutral);
        assert_eq!(step_tone(StepState::NotRun), Tone::Neutral);
        assert_eq!(step_tone(StepState::RolledBack), Tone::Mute);
        assert_eq!(step_glyph(StepState::Failed), "✕");
        assert_eq!(step_slug(StepState::NotRun), "not-run");
        assert_eq!(step_slug(StepState::RolledBack), "rolled-back");
    }

    #[test]
    fn module_and_run_states_agree_with_the_step_colours() {
        assert_eq!(
            module_tone(ModuleState::Applied),
            step_tone(StepState::Changed)
        );
        assert_eq!(module_tone(ModuleState::Failed), Tone::Danger);
        assert_eq!(module_tone(ModuleState::Unhealthy), Tone::Danger);
        assert_eq!(module_tone(ModuleState::Blocked), Tone::Warn);
        assert_eq!(module_tone(ModuleState::Indeterminate), Tone::Warn);
        assert_eq!(module_tone(ModuleState::RolledBack), Tone::Mute);
        assert_eq!(module_tone(ModuleState::Running), Tone::Active);
        assert_eq!(module_slug(ModuleState::NotStarted), "not-started");
        assert_eq!(run_tone(RunState::Succeeded), Tone::Ok);
        assert_eq!(run_tone(RunState::Failed), Tone::Danger);
        assert_eq!(run_tone(RunState::NeedsAttention), Tone::Warn);
        assert_eq!(run_label(RunState::StalePlan), "stale plan");
        assert!(!run_finished(RunState::Running));
        assert!(!run_finished(RunState::Pending));
        assert!(run_finished(RunState::RolledBack));
    }

    #[test]
    fn an_error_takes_the_tone_of_what_it_explains() {
        assert_eq!(error_tone(step_tone(StepState::Blocked)), Tone::Warn);
        assert_eq!(error_tone(module_tone(ModuleState::RolledBack)), Tone::Mute);
        assert_eq!(error_tone(step_tone(StepState::Failed)), Tone::Danger);
        assert_eq!(error_tone(step_tone(StepState::NotRun)), Tone::Danger);
    }

    #[test]
    fn problems_and_the_running_module_open_by_default() {
        use ModuleState::*;
        for state in [
            Failed,
            Unhealthy,
            Blocked,
            Indeterminate,
            RolledBack,
            Running,
        ] {
            assert!(
                expanded_by_default(&module("m", state, vec![])),
                "{state:?} opens"
            );
        }
        for state in [Pending, Applied, Unchanged, NotStarted, Deferred, Skipped] {
            assert!(
                !expanded_by_default(&module("m", state, vec![])),
                "{state:?} stays collapsed"
            );
        }
        // A step that failed before the module's own state caught up.
        let early = module("m", Applied, vec![step("a", StepState::Failed)]);
        assert!(expanded_by_default(&early));
        let mut with_error = module("m", Applied, vec![]);
        with_error.error = Some(ErrorView::system("state not saved"));
        assert!(module_has_problem(&with_error));
    }

    #[test]
    fn the_current_step_is_the_running_one_handlers_last() {
        let mut m = module(
            "nomad",
            ModuleState::Running,
            vec![step("a", StepState::Changed), step("b", StepState::Pending)],
        );
        assert!(current_step(&m).is_none());
        m.handlers = vec![StepReport {
            handler: true,
            ..step("restart", StepState::Running)
        }];
        assert_eq!(current_step(&m).unwrap().id, "file.copy[restart]");
        m.steps[1].state = StepState::Running;
        assert_eq!(current_step(&m).unwrap().id, "file.copy[b]");
    }

    #[test]
    fn a_step_key_drops_the_kind_it_is_shown_beside() {
        assert_eq!(step_key("file.template", "file.template[/etc/x]"), "/etc/x");
        assert_eq!(step_key("apt.package", "apt.package[ufw, jq]"), "ufw, jq");
        assert_eq!(step_key("file.copy", "restart"), "restart");
        assert_eq!(step_key("file.copy", "file.copy[]"), "file.copy[]");
        // A removal's resource names its module first.
        assert_eq!(
            step_key("file.copy", "nomad/file.copy[/etc/nomad.d/client.hcl]"),
            "/etc/nomad.d/client.hcl"
        );
        assert_eq!(
            resource_module("nomad/file.copy[/etc/nomad.d/client.hcl]"),
            Some("nomad")
        );
        // A key with slashes is not mistaken for a module.
        assert_eq!(step_key("file.copy", "file.copy[/etc/a/b]"), "/etc/a/b");
        assert_eq!(resource_module("file.copy[/etc/a/b]"), None);
        assert_eq!(
            step_key("file.copy", "other/apt.package[x]"),
            "other/apt.package[x]"
        );
    }

    #[test]
    fn elapsed_time_prefers_what_was_reported() {
        let now = Utc::now();
        let ago = |s: i64| Some(now - chrono::Duration::seconds(s));
        assert_eq!(
            elapsed_ms(Some(1_500), ago(9), None, now, true),
            Some(1_500)
        );
        assert_eq!(elapsed_ms(None, ago(10), ago(4), now, false), Some(6_000));
        assert_eq!(elapsed_ms(None, ago(3), None, now, true), Some(3_000));
        assert_eq!(elapsed_ms(None, ago(3), None, now, false), None);
        assert_eq!(elapsed_ms(None, None, None, now, true), None);
    }

    fn progress(module: Option<&str>, step: Option<&str>) -> RunProgress {
        RunProgress {
            host: "pi-1".into(),
            run_id: "run-1".into(),
            rollout_id: Some("42".into()),
            at: Utc::now(),
            run_state: RunState::Running,
            module: module.map(Into::into),
            module_state: None,
            step: step.map(Into::into),
            step_state: None,
            result: None,
            error: None,
        }
    }

    fn live_report() -> RunReport {
        let mut r = report(vec![
            module(
                "common",
                ModuleState::Applied,
                vec![step("a", StepState::Changed)],
            ),
            module(
                "nomad",
                ModuleState::Running,
                vec![step("b", StepState::Running), step("c", StepState::Pending)],
            ),
        ]);
        r.modules[1].handlers = vec![StepReport {
            handler: true,
            ..step("restart", StepState::Pending)
        }];
        r.removals = vec![buckle_api::RemovalReport {
            resource: "grey/file.copy[/etc/grey]".into(),
            kind: "file.copy".into(),
            summary: "delete /etc/grey".into(),
            state: StepState::Pending,
            caution: false,
            error: None,
        }];
        r.recount();
        r
    }

    #[test]
    fn an_update_changes_its_step_and_recounts() {
        let mut r = live_report();
        assert_eq!((r.counts.steps.running, r.counts.steps.pending), (1, 3));
        let mut p = progress(Some("nomad"), Some("file.copy[b]"));
        p.step_state = Some(StepState::Changed);
        p.result = Some("copied".into());
        assert_eq!(apply_progress(&mut r, &p), Applied::Changed);
        let b = &r.modules[1].steps[0];
        assert_eq!(b.state, StepState::Changed);
        assert_eq!(b.result.as_deref(), Some("copied"));
        assert_eq!(b.finished_at, Some(p.at));
        assert_eq!(r.modules[1].changes, 1);
        assert_eq!(r.counts.steps.changed, 2);
        assert_eq!(r.counts.steps.running, 0);
        // The other steps are untouched.
        assert_eq!(r.modules[1].steps[1].state, StepState::Pending);
        assert_eq!(r.modules[0].steps[0].state, StepState::Changed);

        // Applying it again changes nothing.
        let before = r.clone();
        apply_progress(&mut r, &p);
        assert_eq!(r, before);
    }

    #[test]
    fn a_failure_brings_its_error_and_a_retry_clears_it() {
        let mut r = live_report();
        let mut p = progress(Some("nomad"), Some("file.copy[c]"));
        p.step_state = Some(StepState::Failed);
        p.error = Some(ErrorView::user("no space left"));
        p.module_state = Some(ModuleState::Failed);
        p.run_state = RunState::Failed;
        apply_progress(&mut r, &p);
        assert_eq!(
            r.modules[1].steps[1].error.as_ref().unwrap().message,
            "no space left"
        );
        assert_eq!(r.modules[1].state, ModuleState::Failed);
        assert!(
            r.modules[1].error.is_none(),
            "the step's error is the step's"
        );
        assert_eq!((r.state, r.finished_at), (RunState::Failed, Some(p.at)));
        assert_eq!(r.counts.modules.failed, 1);

        p.step_state = Some(StepState::Running);
        p.error = None;
        p.module_state = Some(ModuleState::Running);
        p.run_state = RunState::Running;
        apply_progress(&mut r, &p);
        assert!(r.modules[1].steps[1].error.is_none());
        assert_eq!(r.modules[1].steps[1].started_at, Some(p.at));
    }

    #[test]
    fn a_retry_times_itself_afresh() {
        let mut r = live_report();
        let earlier = Utc::now() - chrono::Duration::minutes(5);
        {
            let m = &mut r.modules[1];
            m.state = ModuleState::Failed;
            m.started_at = Some(earlier);
            m.finished_at = Some(earlier + chrono::Duration::seconds(40));
            m.duration_ms = Some(40_000);
            let s = &mut m.steps[0];
            s.state = StepState::Failed;
            s.started_at = Some(earlier);
            s.finished_at = Some(earlier + chrono::Duration::seconds(30));
            s.duration_ms = Some(30_000);
        }
        // The module is retried: its own times start again, so a duration
        // computed while it runs is this attempt's, not the last one's.
        let mut p = progress(Some("nomad"), None);
        p.module_state = Some(ModuleState::Running);
        apply_progress(&mut r, &p);
        let m = &r.modules[1];
        assert_eq!(m.started_at, Some(p.at));
        assert_eq!((m.finished_at, m.duration_ms), (None, None));
        assert_eq!(
            elapsed_ms(m.duration_ms, m.started_at, m.finished_at, p.at, true),
            Some(0)
        );

        // Its failed step is planned again, then runs again.
        let mut q = progress(Some("nomad"), Some("file.copy[b]"));
        q.step_state = Some(StepState::Pending);
        apply_progress(&mut r, &q);
        let s = &r.modules[1].steps[0];
        assert_eq!(
            (s.started_at, s.finished_at, s.duration_ms),
            (None, None, None)
        );
        q.step_state = Some(StepState::Running);
        apply_progress(&mut r, &q);
        assert_eq!(r.modules[1].steps[0].started_at, Some(q.at));

        // A module planned again has not started.
        let mut d = progress(Some("nomad"), None);
        d.module_state = Some(ModuleState::Pending);
        apply_progress(&mut r, &d);
        assert_eq!(r.modules[1].started_at, None);
    }

    #[test]
    fn module_handler_removal_and_run_updates_land_where_they_belong() {
        let mut r = live_report();
        let mut p = progress(Some("nomad"), Some("file.copy[restart]"));
        p.step_state = Some(StepState::Running);
        apply_progress(&mut r, &p);
        assert_eq!(r.modules[1].handlers[0].state, StepState::Running);

        let mut p = progress(Some("nomad"), None);
        p.module_state = Some(ModuleState::Unhealthy);
        p.error = Some(ErrorView::system("nomad/api failed"));
        apply_progress(&mut r, &p);
        assert_eq!(r.modules[1].state, ModuleState::Unhealthy);
        assert!(r.modules[1].error.is_some());

        let mut p = progress(None, Some("grey/file.copy[/etc/grey]"));
        p.step_state = Some(StepState::Changed);
        assert_eq!(apply_progress(&mut r, &p), Applied::Changed);
        assert_eq!(r.removals[0].state, StepState::Changed);
        // Or as the step of its module.
        let mut p = progress(Some("grey"), Some("file.copy[/etc/grey]"));
        p.step_state = Some(StepState::Failed);
        assert_eq!(apply_progress(&mut r, &p), Applied::Changed);
        assert_eq!(r.removals[0].state, StepState::Failed);

        let mut p = progress(None, None);
        p.run_state = RunState::StalePlan;
        p.error = Some(ErrorView::user("the host planned differently"));
        apply_progress(&mut r, &p);
        assert_eq!(r.state, RunState::StalePlan);
        assert!(r.error.is_some() && r.finished_at.is_some());
    }

    #[test]
    fn a_step_starting_starts_its_pending_module() {
        let mut r = live_report();
        r.modules[0].state = ModuleState::Pending;
        let mut p = progress(Some("common"), Some("file.copy[a]"));
        p.step_state = Some(StepState::Running);
        apply_progress(&mut r, &p);
        assert_eq!(r.modules[0].state, ModuleState::Running);
    }

    #[test]
    fn updates_for_another_host_or_run_are_ignored() {
        let mut r = live_report();
        let before = r.clone();
        let mut p = progress(Some("nomad"), Some("file.copy[b]"));
        p.step_state = Some(StepState::Failed);
        p.run_id = "run-2".into();
        assert_eq!(apply_progress(&mut r, &p), Applied::Ignored);
        p.run_id = "run-1".into();
        p.host = "pi-2".into();
        assert_eq!(apply_progress(&mut r, &p), Applied::Ignored);
        assert_eq!(r, before);
    }

    #[test]
    fn an_unknown_module_or_step_asks_for_a_refetch_and_changes_nothing() {
        let mut r = live_report();
        let before = r.clone();
        let mut p = progress(Some("otel"), Some("apt.package[otel]"));
        p.step_state = Some(StepState::Running);
        assert_eq!(apply_progress(&mut r, &p), Applied::Refetch);
        let mut p = progress(Some("nomad"), Some("file.copy[zz]"));
        p.step_state = Some(StepState::Running);
        p.run_state = RunState::Failed;
        assert_eq!(apply_progress(&mut r, &p), Applied::Refetch);
        assert_eq!(r, before);
    }

    #[test]
    fn a_view_follows_only_its_host_and_rollout() {
        let watch = Watch {
            host: "pi-1".into(),
            rollout: Some("42".into()),
            follow: true,
        };
        let mut r = live_report();
        let mut p = progress(Some("nomad"), Some("file.copy[b]"));
        p.step_state = Some(StepState::Changed);
        assert_eq!(follow(Some(&mut r), &p, &watch), Applied::Changed);
        // A retry started another run of this rollout: fetch it.
        p.run_id = "run-2".into();
        assert_eq!(follow(Some(&mut r), &p, &watch), Applied::Refetch);
        // The host had no run yet: now it has one.
        assert_eq!(follow(None, &p, &watch), Applied::Refetch);
        // Another rollout's run, or another host's, is not this view's, and
        // nor is a run outside any rollout on the same host.
        p.rollout_id = Some("43".into());
        assert_eq!(follow(None, &p, &watch), Applied::Ignored);
        p.rollout_id = None;
        assert_eq!(follow(None, &p, &watch), Applied::Ignored);
        assert_eq!(follow(Some(&mut r), &p, &watch), Applied::Ignored);
        p.rollout_id = Some("42".into());
        p.host = "pi-2".into();
        assert_eq!(follow(None, &p, &watch), Applied::Ignored);
        // A view pinned to one run does not chase others.
        let pinned = Watch {
            rollout: None,
            follow: false,
            ..watch
        };
        let mut p = progress(None, None);
        p.run_id = "run-2".into();
        assert_eq!(follow(Some(&mut r), &p, &pinned), Applied::Ignored);
    }

    #[test]
    fn a_run_list_names_the_newest_update_about_a_run_it_lacks() {
        let summary = |id: &str| RunSummary {
            id: id.into(),
            state: Some(RunState::Running),
            revision: "r".into(),
            plan_digest: "d".into(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            outcome: "running".into(),
            changes: 0,
            removals: 0,
            error: None,
            trace_id: None,
            trace_url: None,
            action: None,
            local: None,
        };
        let on = |host: &str, run: &str, state: RunState| LiveEvent::RunProgress {
            progress: RunProgress {
                host: host.into(),
                run_id: run.into(),
                run_state: state,
                ..progress(None, None)
            },
        };
        let mut log = EventLog::default();
        log.push(on("pi-1", "run-1", RunState::Succeeded)); // 1
        let fetched_at = log.seq;
        log.push(on("pi-1", "run-1", RunState::Succeeded)); // 2
        log.push(on("pi-1", "run-2", RunState::Running)); // 3: a new run
        log.push(on("pi-2", "run-9", RunState::Running)); // 4: another host
        let mut list = vec![summary("run-1")];
        assert_eq!(
            follow_run_list(&mut list, "pi-1", Some(fetched_at), &log),
            Some(3)
        );
        assert_eq!(list[0].state, Some(RunState::Succeeded));
        // The fetch for it failed (the list is as it was): the next update
        // about the new run is a later one, so it is tried again then.
        log.push(on("pi-1", "run-2", RunState::Running)); // 5
        let mut list = vec![summary("run-1")];
        assert_eq!(
            follow_run_list(&mut list, "pi-1", Some(fetched_at), &log),
            Some(5)
        );
        // A list that never loaded counts every update still held.
        assert_eq!(follow_run_list(&mut [], "pi-1", None, &log), Some(5));
        assert_eq!(follow_run_list(&mut [], "pi-3", None, &log), None);
        // A list fetched after the new run is known has nothing to fetch for.
        let mut list = vec![summary("run-2"), summary("run-1")];
        assert_eq!(
            follow_run_list(&mut list, "pi-1", Some(fetched_at), &log),
            None
        );
    }

    #[test]
    fn a_refetch_question_names_the_run_module_or_step() {
        let r = live_report();
        let mut p = progress(Some("nomad"), Some("file.copy[zz]"));
        assert_eq!(refetch_key(Some(&r), &p), "run-1|nomad|file.copy[zz]");
        // Every step of a module the report lacks is one question.
        p.module = Some("otel".into());
        assert_eq!(refetch_key(Some(&r), &p), "run-1|otel");
        p.step = Some("apt.package[otel]".into());
        assert_eq!(refetch_key(Some(&r), &p), "run-1|otel");
        // Another run, or none held: the run is the question.
        p.run_id = "run-2".into();
        assert_eq!(refetch_key(Some(&r), &p), "run-2");
        assert_eq!(refetch_key(None, &p), "run-2");
    }

    #[test]
    fn refetches_wait_for_the_last_answer_and_then_back_off() {
        let mut policy = RefetchPolicy::default();
        // The first time, at once; never while a fetch is in flight.
        assert_eq!(policy.next(Some("run-1|otel"), false), Some(0));
        assert_eq!(policy.next(Some("run-1|otel"), true), None);
        assert_eq!(policy.next(Some("run-1|otel"), true), None);
        // The answer still lacked it: wait, longer each time, up to a cap.
        assert_eq!(policy.next(Some("run-1|otel"), false), Some(500));
        assert_eq!(policy.next(Some("run-1|otel"), false), Some(1_000));
        for _ in 0..10 {
            policy.next(Some("run-1|otel"), false);
        }
        assert_eq!(policy.next(Some("run-1|otel"), false), Some(15_000));
        // A new question is asked at once; an answered one starts over.
        assert_eq!(policy.next(Some("run-2"), false), Some(0));
        assert_eq!(policy.next(None, false), None);
        assert_eq!(policy.next(Some("run-2"), false), Some(0));
    }

    #[test]
    fn a_host_page_follows_the_newest_run_it_has_heard_of() {
        let event = |host: &str, run: &str| LiveEvent::RunProgress {
            progress: RunProgress {
                host: host.into(),
                run_id: run.into(),
                ..progress(None, None)
            },
        };
        let none: Vec<LiveEvent> = vec![];
        assert_eq!(
            newest_run(Some("run-1"), "pi-1", &none).as_deref(),
            Some("run-1")
        );
        assert_eq!(newest_run(None, "pi-1", &none), None);
        let events = [event("pi-1", "run-2"), event("pi-2", "run-9")];
        assert_eq!(
            newest_run(Some("run-1"), "pi-1", &events).as_deref(),
            Some("run-2")
        );
        assert_eq!(newest_run(None, "pi-3", &events), None);
    }

    #[test]
    fn a_run_list_takes_new_states_and_notices_new_runs() {
        let now = Utc::now();
        let summary = |id: &str| RunSummary {
            id: id.into(),
            state: Some(RunState::Running),
            revision: "r".into(),
            plan_digest: "d".into(),
            started_at: now,
            finished_at: now,
            outcome: "running".into(),
            changes: 0,
            removals: 0,
            error: None,
            trace_id: None,
            trace_url: None,
            action: None,
            local: None,
        };
        let mut list = vec![summary("run-1")];
        let mut p = progress(None, None);
        p.run_state = RunState::Succeeded;
        assert!(apply_run_list(&mut list, "pi-1", &p));
        assert_eq!(list[0].state, Some(RunState::Succeeded));
        p.run_id = "run-2".into();
        assert!(!apply_run_list(&mut list, "pi-1", &p), "a new run");
        assert!(apply_run_list(&mut list, "pi-2", &p), "not this host's");
    }

    #[test]
    fn a_running_report_says_where_it_is() {
        let r = live_report();
        let a = activity(&r).unwrap();
        assert_eq!(a.describe(), "nomad › file.copy[b]");
        let mut done = r.clone();
        done.state = RunState::Succeeded;
        assert_eq!(activity(&done), None);
        let mut between = r;
        between.modules[1].steps[0].state = StepState::Changed;
        assert_eq!(activity(&between).unwrap().describe(), "nomad");
    }

    #[test]
    fn a_step_reports_how_far_it_got() {
        let mut r = live_report();
        let running = r.modules[1]
            .steps
            .iter_mut()
            .find(|s| s.state == StepState::Running)
            .unwrap();
        running.result = Some("deploying: web 1/2 healthy".into());
        assert_eq!(
            activity(&r).unwrap().describe(),
            "nomad › file.copy[b] · deploying: web 1/2 healthy"
        );
    }

    /// A rollout's runs, as its page holds them: `pi-1` on `live_report`,
    /// without the steps that change nothing.
    fn held() -> Runs {
        let run = buckle_api::TargetRun::new("pi-1".into(), live_report());
        BTreeMap::from([("pi-1".to_owned(), run)])
    }

    fn update(step: Option<&str>, state: Option<StepState>) -> RunProgress {
        RunProgress {
            rollout_id: Some("42".into()),
            step_state: state,
            ..progress(Some("nomad"), step)
        }
    }

    #[test]
    fn a_rollouts_runs_follow_its_updates() {
        let mut runs = held();
        let done = update(Some("file.copy[b]"), Some(StepState::Changed));
        assert_eq!(follow_runs(&mut runs, "42", &done), None);
        let state = |runs: &Runs| runs["pi-1"].report.modules[1].state;
        let end = RunProgress {
            module_state: Some(ModuleState::Applied),
            ..update(None, None)
        };
        assert_eq!(follow_runs(&mut runs, "41", &end), None);
        assert_eq!(state(&runs), ModuleState::Running, "another rollout's");
        assert_eq!(follow_runs(&mut runs, "42", &end), None);
        assert_eq!(state(&runs), ModuleState::Applied);
    }

    #[test]
    fn a_rollouts_runs_are_fetched_again_for_what_they_lack() {
        let other_run = RunProgress {
            run_id: "run-2".into(),
            ..update(Some("file.copy[b]"), Some(StepState::Running))
        };
        let other_module = RunProgress {
            module: Some("late".into()),
            ..update(None, None)
        };
        for (what, p, asks) in [
            ("a run", other_run, true),
            ("a module", other_module, true),
            (
                "a step that did something",
                update(Some("x"), Some(StepState::Changed)),
                true,
            ),
            (
                "a step found in place",
                update(Some("x"), Some(StepState::Unchanged)),
                false,
            ),
            (
                "a step starting",
                update(Some("x"), Some(StepState::Running)),
                false,
            ),
        ] {
            let asked = follow_runs(&mut held(), "42", &p).is_some();
            assert_eq!(asked, asks, "{what}");
        }
    }

    /// A step that changes nothing still says that its module started.
    #[test]
    fn a_passing_step_starts_its_module() {
        let mut runs = held();
        let run = runs.get_mut("pi-1").unwrap();
        run.report.modules[1].state = ModuleState::Pending;
        let p = update(Some("x"), Some(StepState::Running));
        assert_eq!(follow_runs(&mut runs, "42", &p), None);
        assert_eq!(runs["pi-1"].report.modules[1].state, ModuleState::Running);
    }

    /// A host handed its plan whose agent has not started on it says so,
    /// rather than reading "applying" with nothing under it.
    #[test]
    fn a_host_yet_to_start_says_so() {
        let mut r = live_report();
        r.state = RunState::Pending;
        for m in &mut r.modules {
            m.state = ModuleState::Pending;
            for s in &mut m.steps {
                s.state = StepState::Pending;
            }
        }
        assert_eq!(doing(&r).as_deref(), Some(WAITING_TO_START));
        assert_eq!(
            doing(&live_report()).as_deref(),
            Some("nomad › file.copy[b]")
        );
    }

    #[test]
    fn progress_counts_every_step_that_has_stopped() {
        let r = report(vec![module(
            "m",
            ModuleState::Running,
            vec![
                step("a", StepState::Changed),
                step("b", StepState::Running),
                step("c", StepState::Pending),
                step("d", StepState::Failed),
            ],
        )]);
        assert_eq!(step_progress(&r), (2, 4));
    }
}
