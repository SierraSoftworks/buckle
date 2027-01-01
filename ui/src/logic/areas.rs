//! What a rollout changes, area by area: a module, a workload, or something
//! that leaves the configuration, each with the targets it changes, how far
//! it got on every one of them, and one line on what changes and where it
//! stands. The plan says what changes where; the targets' runs
//! ([`TargetRun`]) say how far it got, step by step.

use std::collections::{BTreeMap, BTreeSet};

use buckle_api::{
    FleetModule, FleetPlan, FleetStep, HandlerView, HostRolloutState, HostSummary, ModuleReport,
    ModuleState, RemovalView, RolloutDetail, RolloutHost, Shared, State, StepOutcome, StepState,
    StepView, TargetRun,
};

use super::clusters;
use super::diff::{Segment, segments};
use super::limits;
use super::run::{resource_module, step_key};
use super::tone::{health_failing, host_error_headline, rollout_finished};
use super::units;
use super::words::{address, column, summary, verb};

/// Every target's run in the rollout, by target key.
pub type Runs = BTreeMap<String, TargetRun>;

/// How far one area got on one target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// Applied, and nothing about it is still in question.
    Done,
    /// Applied, on a target still in flight: baking, or on other modules.
    Applied,
    Applying,
    Held,
    Failed,
    RolledBack,
    Skipped,
    /// Not reached.
    Rest,
}

impl Reach {
    /// The colour and name of each part of an area's bar, in order; what is
    /// not reached is the bar's empty track.
    pub const PARTS: [(Reach, State, &'static str); 7] = [
        (Reach::Done, State::Ok, "done"),
        (Reach::Applied, State::Working, "applied, in flight"),
        (Reach::Applying, State::Working, "applying"),
        (Reach::Held, State::NeedsYou, "held"),
        (Reach::Failed, State::Failed, "failed"),
        (Reach::RolledBack, State::Failed, "rolled back"),
        (Reach::Skipped, State::Off, "skipped"),
    ];

    pub fn applied(self) -> bool {
        matches!(self, Reach::Done | Reach::Applied)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub text: String,
}

impl Status {
    fn new(state: State, text: impl Into<String>) -> Self {
        Status {
            state,
            text: text.into(),
        }
    }
}

/// One module, workload or removal the rollout changes something for.
#[derive(Debug, Clone, PartialEq)]
pub struct Area {
    pub name: String,
    /// The unit, by its path (`nomad/web`).
    pub path: String,
    /// What changes, in one line.
    pub summary: String,
    pub needs: Vec<String>,
    /// The targets it changes, in the rollout's order, and how far each got.
    pub targets: Vec<(String, Reach)>,
    pub status: Status,
    /// Why there is no plan of it yet, or why it has none at all.
    pub unplanned: Option<String>,
}

impl Area {
    pub fn count(&self, reach: Reach) -> usize {
        self.targets.iter().filter(|(_, r)| *r == reach).count()
    }

    /// Targets it is applied on.
    pub fn applied(&self) -> usize {
        self.targets.iter().filter(|(_, r)| r.applied()).count()
    }

    pub fn on(&self, target: &str) -> Option<Reach> {
        self.targets.iter().find(|(t, _)| t == target).map(|t| t.1)
    }
}

/// What went wrong with an area, and on which targets alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub targets: Vec<String>,
    /// [`State::Failed`] where it failed, [`State::NeedsYou`] where it is held.
    pub state: State,
    /// The step it stopped at, by its short name and its whole resource.
    pub step: Option<(String, String)>,
    pub said: String,
    /// The root of it, where that says more.
    pub cause: Option<String>,
    pub fix: Option<String>,
}

/// What an operator has to act on in `area`, one entry per distinct error.
pub fn problems(d: &RolloutDetail, runs: &Runs, area: &Area) -> Vec<Problem> {
    let mut out: Vec<Problem> = Vec::new();
    for h in d.phases.iter().flat_map(|p| &p.hosts) {
        let key = units::key(h);
        let state = match area.on(&key) {
            Some(Reach::Failed) => State::Failed,
            Some(Reach::Held) => State::NeedsYou,
            _ => continue,
        };
        let module = runs
            .get(&key)
            .and_then(|r| r.report.modules.iter().find(|m| m.name == area.name));
        let step = module.and_then(|m| {
            m.steps
                .iter()
                .chain(&m.handlers)
                .find(|s| matches!(s.state, StepState::Failed | StepState::Blocked))
        });
        let error = step
            .and_then(|s| s.error.as_ref())
            .or_else(|| module.and_then(|m| m.error.as_ref()))
            .or(h.error_detail.as_ref());
        let (said, cause, fix) = match error {
            Some(e) => (
                e.message.clone(),
                e.causes.last().filter(|c| !e.message.contains(*c)).cloned(),
                e.advice.first().cloned(),
            ),
            None => (
                host_error_headline(h)
                    .or_else(|| {
                        let failing = h.failed_checks.join(", ");
                        (!failing.is_empty()).then(|| format!("{failing} failing"))
                    })
                    .unwrap_or_else(|| "no reason was reported".into()),
                None,
                None,
            ),
        };
        let step = step.map(|s| {
            (
                column(&area.name, &s.kind, step_key(&s.kind, &s.id)),
                s.id.clone(),
            )
        });
        match out
            .iter_mut()
            .find(|p| p.state == state && p.said == said && p.cause == cause)
        {
            Some(p) => p.targets.push(key),
            None => out.push(Problem {
                targets: vec![key],
                state,
                step,
                said,
                cause,
                fix,
            }),
        }
    }
    out.sort_by_key(|p| p.state);
    out
}

/// The plan's warnings about module `name`: those that name one of its
/// resources, or itself in front of one (`grey/command.run[…]`).
pub fn warnings<'a>(plan: &'a FleetPlan, name: &str) -> Vec<&'a Shared<String>> {
    let module = plan.modules.iter().find(|m| m.module == name);
    let resources: Vec<String> = module
        .into_iter()
        .flat_map(|m| m.steps.iter().map(FleetStep::resource))
        .chain(
            plan.removals
                .iter()
                .filter(|r| r.value.module == name)
                .map(|r| format!("{}[{}]", r.value.kind, r.value.key)),
        )
        .collect();
    let itself = format!("{name}/");
    plan.warnings
        .iter()
        .filter(|w| {
            w.value.split_whitespace().any(|x| x.starts_with(&itself))
                || resources.iter().any(|r| w.value.contains(r))
        })
        .collect()
}

/// What a rollout changes, and what it leaves alone.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Areas {
    pub list: Vec<Area>,
    /// Modules, workloads and targets the rollout found as configured.
    pub unchanged: Vec<String>,
    /// Targets without a plan, which may add to any of this.
    pub unplanned: Vec<String>,
}

impl Areas {
    pub fn get(&self, name: &str) -> Option<&Area> {
        self.list.iter().find(|a| a.name == name)
    }

    /// The one to open first: the most pressing of what is not settled or
    /// still to come, else the first.
    pub fn first(&self) -> Option<&Area> {
        self.list
            .iter()
            .filter(|a| a.status.state <= State::Working)
            .min_by_key(|a| a.status.state)
            .or(self.list.first())
    }
}

/// What the plan says of one area, before anything ran.
#[derive(Default)]
struct Draft<'a> {
    module: Option<&'a FleetModule>,
    removals: Vec<&'a Shared<RemovalView>>,
    targets: BTreeSet<&'a str>,
    /// Why (some of) it is not planned, from the plan's own notes.
    note: Option<&'a str>,
    /// Its selection or plan failed: it is not coming by itself.
    undecided: bool,
    rehomed: usize,
}

/// The areas of `d`, `wanting` naming the phases an approval is wanted for.
pub fn areas(d: &RolloutDetail, runs: &Runs, wanting: &[&str]) -> Areas {
    let all: Vec<&RolloutHost> = d.phases.iter().flat_map(|p| &p.hosts).collect();
    let keys: Vec<String> = all.iter().map(|h| units::key(h)).collect();
    let none = FleetPlan::default();
    let plan = d.fleet.as_ref().unwrap_or(&none);

    let mut order: Vec<&str> = Vec::new();
    let mut drafts: BTreeMap<&str, Draft> = BTreeMap::new();
    let mut unchanged: Vec<String> = Vec::new();
    fn draft<'a, 'b>(
        order: &mut Vec<&'a str>,
        drafts: &'b mut BTreeMap<&'a str, Draft<'a>>,
        name: &'a str,
    ) -> &'b mut Draft<'a> {
        drafts.entry(name).or_insert_with(|| {
            order.push(name);
            Draft::default()
        })
    }
    for m in &plan.modules {
        let changed: BTreeSet<&str> = changed_on(m).collect();
        if changed.is_empty() {
            unchanged.push(m.module.clone());
            continue;
        }
        let x = draft(&mut order, &mut drafts, &m.module);
        x.module = Some(m);
        x.targets.extend(changed);
    }
    for r in &plan.removals {
        let x = draft(&mut order, &mut drafts, &r.value.module);
        x.targets.extend(r.hosts.iter().map(String::as_str));
        x.removals.push(r);
    }
    for r in &plan.rehomed {
        let module = resource_module(&r.value.to).unwrap_or(&r.value.to);
        let x = draft(&mut order, &mut drafts, module);
        x.targets.extend(r.hosts.iter().map(String::as_str));
        x.rehomed += 1;
    }
    for (notes, undecided) in [(&plan.deferred, false), (&plan.indeterminate, true)] {
        for n in notes.iter() {
            let x = draft(&mut order, &mut drafts, &n.value.module);
            x.targets.extend(n.hosts.iter().map(String::as_str));
            x.undecided |= undecided;
            x.note.get_or_insert(&n.value.reason);
        }
    }
    // A workload that has yet to plan names itself.
    for (h, key) in all.iter().zip(&keys) {
        if let Some(w) = &h.workload
            && !plan.hosts.contains(key)
            && !units::unchanged(h)
        {
            draft(&mut order, &mut drafts, w).targets.insert(key);
        }
    }

    let finished = rollout_finished(d.summary.state);
    let stopped: BTreeSet<String> = limits::lines(d)
        .into_iter()
        .filter(limits::LimitLine::stopped)
        .map(|l| l.name)
        .collect();
    let list: Vec<Area> = order
        .into_iter()
        .filter_map(|name| {
            let x = drafts.remove(name)?;
            let units: Vec<(&RolloutHost, &String)> = all
                .iter()
                .copied()
                .zip(&keys)
                .filter(|(_, k)| x.targets.contains(k.as_str()))
                .collect();
            let targets: Vec<(String, Reach)> = units
                .iter()
                .map(|(h, k)| ((*k).clone(), reach(h, name, runs.get(*k))))
                .collect();
            let planned = x.module.is_some()
                || !x.removals.is_empty()
                || x.rehomed > 0
                || targets
                    .iter()
                    .any(|(_, r)| !matches!(r, Reach::Rest | Reach::Skipped));
            let unplanned = (!planned).then(|| why_unplanned(&x, &units));
            let on_the_way = if x.module.is_none() {
                let on: Vec<&str> = targets.iter().map(|(t, _)| t.as_str()).collect();
                module_of(None, runs, name, &on)
            } else {
                None
            };
            let status = status(
                &Standing {
                    name,
                    units: &units,
                    targets: &targets,
                    runs,
                    wanting: if finished { &[] } else { wanting },
                    stopped: stopped.contains(name),
                    finished,
                },
                planned,
                x.undecided,
            );
            Some(Area {
                name: name.to_owned(),
                path: units
                    .first()
                    .map_or_else(|| name.to_owned(), |(h, _)| units::path_in(h, name)),
                summary: summary(
                    name,
                    x.module.or(on_the_way.as_ref()),
                    &x.removals.iter().map(|r| &r.value).collect::<Vec<_>>(),
                    units.iter().any(|(h, _)| h.removal),
                    x.rehomed,
                ),
                needs: x.module.map(|m| m.needs.clone()).unwrap_or_default(),
                targets,
                status,
                unplanned,
            })
        })
        .collect();

    unchanged.retain(|m| !list.iter().any(|a| a.name == *m));
    for h in &all {
        if units::unchanged(h) {
            let name = units::name(h).to_owned();
            if !unchanged.contains(&name) && !list.iter().any(|a| a.name == name) {
                unchanged.push(name);
            }
        }
    }
    let unplanned = all
        .iter()
        .zip(&keys)
        .filter(|(h, k)| {
            h.workload.is_none()
                && !plan.hosts.contains(k)
                && matches!(
                    h.state,
                    HostRolloutState::Pending | HostRolloutState::PlanPending
                )
        })
        .map(|(_, k)| units::stack_name(k).to_owned())
        .collect();
    Areas {
        list,
        unchanged,
        unplanned,
    }
}

/// The targets a module changes something on.
pub(super) fn changed_on(m: &FleetModule) -> impl Iterator<Item = &str> {
    m.steps
        .iter()
        .flat_map(FleetStep::changed_hosts)
        .chain(m.handlers.iter().flat_map(|h| &h.hosts))
        .map(String::as_str)
}

fn why_unplanned(x: &Draft, units: &[(&RolloutHost, &String)]) -> String {
    if let Some(note) = x.note {
        return note.to_owned();
    }
    if let [(h, _)] = units
        && let Some(w) = clusters::waiting(h)
    {
        return w.describe();
    }
    "Planned when its phase opens.".to_owned()
}

/// Where a module stands in a run: its own state, or for one that only
/// removes things, that of its removals.
fn module_state(run: &TargetRun, name: &str) -> Option<ModuleState> {
    if let Some(m) = run.report.modules.iter().find(|m| m.name == name) {
        return Some(m.state);
    }
    let states: Vec<StepState> = run
        .report
        .removals
        .iter()
        .filter(|r| resource_module(&r.resource) == Some(name))
        .map(|r| r.state)
        .collect();
    let has = |s: StepState| states.contains(&s);
    if states.is_empty() {
        None
    } else if has(StepState::Failed) {
        Some(ModuleState::Failed)
    } else if has(StepState::Blocked) {
        Some(ModuleState::Blocked)
    } else if has(StepState::RolledBack) {
        Some(ModuleState::RolledBack)
    } else if has(StepState::Running) || (has(StepState::Pending) && has(StepState::Changed)) {
        Some(ModuleState::Running)
    } else if has(StepState::Pending) {
        Some(ModuleState::Pending)
    } else if has(StepState::NotRun) {
        Some(ModuleState::NotStarted)
    } else {
        Some(ModuleState::Applied)
    }
}

/// How far `name` got on target `h`. Without the target's run its state
/// stands for all it changes.
fn reach(h: &RolloutHost, name: &str, run: Option<&TargetRun>) -> Reach {
    use HostRolloutState as S;
    if h.state != S::RolledBack && run.is_some_and(|r| r.earlier.contains_key(name)) {
        return Reach::Done;
    }
    let state = run.and_then(|r| module_state(r, name));
    let problem = |s: ModuleState| match s {
        ModuleState::Failed | ModuleState::Unhealthy => Some(Reach::Failed),
        ModuleState::Blocked | ModuleState::Indeterminate => Some(Reach::Held),
        ModuleState::RolledBack => Some(Reach::RolledBack),
        ModuleState::Skipped => Some(Reach::Skipped),
        _ => None,
    };
    match h.state {
        S::Pending | S::PlanPending | S::Planned => Reach::Rest,
        S::Held => Reach::Held,
        S::Skipped => Reach::Skipped,
        S::RolledBack => Reach::RolledBack,
        S::Healthy => state.and_then(problem).unwrap_or(Reach::Done),
        S::Applying | S::Rebooting | S::Baking => match (state, run) {
            (Some(s), _) if problem(s).is_some() => problem(s).unwrap_or(Reach::Failed),
            (Some(ModuleState::Applied | ModuleState::Unchanged), _) => Reach::Applied,
            (Some(ModuleState::Running), _) => Reach::Applying,
            (Some(_), _) => Reach::Rest,
            (None, _) if h.state != S::Applying => Reach::Applied,
            (None, Some(_)) => Reach::Rest,
            (None, None) => Reach::Applying,
        },
        S::Failed if h.failed_module.as_deref() == Some(name) => Reach::Failed,
        S::Failed => match state {
            Some(ModuleState::Applied | ModuleState::Unchanged) => Reach::Done,
            Some(s) => problem(s).unwrap_or(Reach::Rest),
            None if h.failed_module.is_some() => Reach::Rest,
            None => Reach::Failed,
        },
    }
}

struct Standing<'a> {
    name: &'a str,
    units: &'a [(&'a RolloutHost, &'a String)],
    targets: &'a [(String, Reach)],
    runs: &'a Runs,
    wanting: &'a [&'a str],
    /// A failure of it keeps its other targets from starting.
    stopped: bool,
    finished: bool,
}

impl Standing<'_> {
    fn at(&self, reach: Reach) -> Vec<&RolloutHost> {
        self.units
            .iter()
            .zip(self.targets)
            .filter(|(_, (_, r))| *r == reach)
            .map(|((h, _), _)| *h)
            .collect()
    }
}

/// `pi-4`, `pi-4 and pi-5`, `pi-4 and 3 more`.
fn named(hosts: &[&RolloutHost]) -> String {
    let names: Vec<&str> = hosts.iter().map(|h| units::name(h)).collect();
    match names.as_slice() {
        [] => String::new(),
        [a] => (*a).to_owned(),
        [a, b] => format!("{a} and {b}"),
        [a, rest @ ..] => format!("{a} and {} more", rest.len()),
    }
}

/// Where the area stands, in the few words the menu has room for: what
/// went wrong first, then what is moving, then what it waits for.
fn status(s: &Standing, planned: bool, undecided: bool) -> Status {
    let total = s.targets.len();
    let applied = s.targets.iter().filter(|(_, r)| r.applied()).count();
    let partly = || format!("Applied on {applied} of {total}");
    // A workload on its own reads by what it does, not by its own name.
    let on = |verb: &str, hosts: &[&RolloutHost]| match hosts {
        [h] if units::name(h) == s.name && total == 1 => verb.to_owned(),
        hosts => format!("{verb} on {}", named(hosts)),
    };

    let failed = s.at(Reach::Failed);
    if !failed.is_empty() {
        return Status::new(
            State::Failed,
            if s.stopped && !s.at(Reach::Rest).is_empty() {
                format!("Stopped by {}", named(&failed))
            } else {
                on("Failed", &failed)
            },
        );
    }
    if !planned {
        return if undecided {
            Status::new(State::NeedsYou, "Could not be planned")
        } else if s.finished {
            Status::new(State::Off, "Never planned")
        } else {
            Status::new(State::Waiting, "Not planned yet")
        };
    }
    let (skipped, back) = (s.at(Reach::Skipped), s.at(Reach::RolledBack));
    if s.at(Reach::Done).len() == total {
        return Status::new(State::Ok, "Done");
    }
    let applying = s.at(Reach::Applying);
    if !applying.is_empty() {
        let progress = match applying.as_slice() {
            [h] => s
                .runs
                .get(&units::key(h))
                .and_then(|r| r.report.modules.iter().find(|m| m.name == s.name))
                .and_then(deploying),
            _ => None,
        };
        return Status::new(
            State::Working,
            progress.unwrap_or_else(|| on("Applying", &applying)),
        );
    }
    let flying = s.at(Reach::Applied);
    if !flying.is_empty() {
        let baking: Vec<&RolloutHost> = flying
            .iter()
            .copied()
            .filter(|h| h.state == HostRolloutState::Baking)
            .collect();
        return Status::new(
            State::Working,
            if baking.len() == flying.len() {
                on("Baking", &baking)
            } else {
                partly()
            },
        );
    }
    let held = s.at(Reach::Held);
    if !held.is_empty() {
        return Status::new(State::NeedsYou, on("Held", &held));
    }
    let rest = s.at(Reach::Rest);
    if let Some(phase) = s
        .wanting
        .iter()
        .find(|p| rest.iter().any(|h| h.phase == **p))
    {
        // Until the stages before it are done, nobody can give it.
        let now = rest
            .iter()
            .any(|h| h.phase == **phase && h.standing.state == State::NeedsYou);
        return match now {
            true => Status::new(State::NeedsYou, format!("Needs approval in {phase}")),
            false => Status::new(State::Waiting, format!("Needs approval in {phase} later")),
        };
    }
    if let Some(w) = rest
        .iter()
        .filter_map(|h| clusters::waiting(h))
        .find(clusters::Waiting::blocked)
        .filter(|_| !s.finished)
    {
        return Status::new(State::NeedsYou, w.describe());
    }
    if applied == 0 && !back.is_empty() {
        return Status::new(State::Failed, on("Rolled back", &back));
    }
    if applied > 0 {
        let state = if s.finished || rest.is_empty() {
            State::Off
        } else {
            State::Working
        };
        return Status::new(state, partly());
    }
    if skipped.len() == total {
        return Status::new(State::Off, "Skipped");
    }
    if s.finished {
        Status::new(State::Off, "Never started")
    } else {
        Status::new(State::Waiting, "Not started")
    }
}

/// `Deploying, server 1/2 healthy`, from the step that says how far it got.
fn deploying(m: &ModuleReport) -> Option<String> {
    let said = super::run::current_step(m)?.result.as_deref()?;
    let said = said.strip_prefix("deploying: ")?;
    Some(format!("Deploying, {said}"))
}

/// One resource an area changes on a target, and where it stands there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The whole resource, which tells it from the others.
    pub resource: String,
    pub kind: String,
    /// Its name, as the target has it.
    pub name: String,
    pub state: State,
    /// Why it failed, or how far it is.
    pub said: Option<String>,
}

impl Item {
    /// What its state is called for a resource.
    pub fn word(&self) -> &'static str {
        match self.state {
            State::Ok => "done",
            State::Working => "running",
            State::Failed => "failed",
            State::NeedsYou => "blocked",
            State::Waiting => "not started",
            State::Off => "rolled back",
        }
    }
}

/// How far a target is through an area, and how the target is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetProgress {
    pub target: String,
    pub items: Vec<Item>,
    pub reach: Reach,
    pub health: Status,
    /// What the few words of `health` leave out.
    pub note: Option<String>,
    /// The end of the bake it waits out, for a countdown.
    pub until: Option<chrono::DateTime<chrono::Utc>>,
}

impl TargetProgress {
    /// The colour and name of each part of its bar, in order; what has not
    /// started is the bar's empty track.
    const PARTS: [(State, &'static str); 5] = [
        (State::Ok, "done"),
        (State::Working, "running"),
        (State::Failed, "failed"),
        (State::NeedsYou, "blocked"),
        (State::Off, "rolled back"),
    ];

    pub fn count(&self, state: State) -> usize {
        self.items.iter().filter(|i| i.state == state).count()
    }

    /// How many of its resources stand where: how many, in which state,
    /// called what.
    pub fn parts(&self) -> Vec<(usize, State, &'static str)> {
        Self::PARTS
            .iter()
            .map(|(state, label)| (self.count(*state), *state, *label))
            .collect()
    }
}

/// A resource of an area, as the plan has it for all its targets.
struct Planned {
    resource: String,
    kind: String,
    name: String,
    /// The targets that change it.
    on: Vec<String>,
}

/// What the plan changes in module `name`, or for one planned on the way
/// (once the facts it waited for were in) what the runs of `targets` say it
/// changes.
pub fn module_of(
    plan: Option<&FleetPlan>,
    runs: &Runs,
    name: &str,
    targets: &[&str],
) -> Option<FleetModule> {
    let planned = plan
        .and_then(|p| p.modules.iter().find(|m| m.module == name))
        .filter(|m| changed_on(m).next().is_some());
    if let Some(m) = planned {
        return Some(m.clone());
    }
    let on: Vec<String> = targets.iter().map(|t| (*t).to_owned()).collect();
    let mut out = FleetModule {
        module: name.to_owned(),
        hosts: on.clone(),
        ..FleetModule::default()
    };
    let ran = targets
        .iter()
        .filter_map(|t| runs.get(*t))
        .flat_map(|r| &r.report.modules)
        .filter(|m| m.name == name);
    for m in ran {
        for s in &m.steps {
            let key = step_key(&s.kind, &s.id);
            if out.steps.iter().any(|x| x.kind == s.kind && x.key == key) {
                continue;
            }
            let value = StepView {
                kind: s.kind.clone(),
                key: key.to_owned(),
                name: s.name.clone(),
                outcome: StepOutcome::Change,
                summary: s.summary.clone(),
                diff: s.diff,
                destructive: s.destructive,
                ..StepView::default()
            };
            out.steps.push(FleetStep {
                task: s.id.clone(),
                kind: s.kind.clone(),
                key: key.to_owned(),
                variants: vec![Shared {
                    hosts: on.clone(),
                    value,
                }],
                unchanged: Vec::new(),
            });
        }
        for h in &m.handlers {
            let handler = h.id.rsplit(':').next().unwrap_or(&h.id);
            if !out.handlers.iter().any(|x| x.value.handler == handler) {
                out.handlers.push(Shared {
                    hosts: on.clone(),
                    value: HandlerView {
                        handler: handler.to_owned(),
                        kind: h.kind.clone(),
                        summary: h.summary.clone(),
                    },
                });
            }
        }
    }
    let changes = changed_on(&out).next().is_some();
    changes.then_some(out)
}

/// How far every target of `area` is through it, those in question first.
/// `targets` is what the fleet says of each, by id.
pub fn progress(
    d: &RolloutDetail,
    runs: &Runs,
    area: &Area,
    targets: &BTreeMap<String, HostSummary>,
) -> Vec<TargetProgress> {
    let none = FleetPlan::default();
    let plan = d.fleet.as_ref().unwrap_or(&none);
    let planned = planned(d, runs, area);
    let mut out: Vec<TargetProgress> = d
        .phases
        .iter()
        .flat_map(|p| &p.hosts)
        .filter_map(|h| {
            let key = units::key(h);
            let reach = area.on(&key)?;
            let run = runs.get(&key);
            let items = planned
                .iter()
                .filter(|p| p.on.contains(&key))
                .map(|p| item(p, &key, reach, run, plan, &area.name))
                .collect();
            let (health, note) = stands(h, reach, targets.get(&h.host));
            Some(TargetProgress {
                target: key,
                items,
                reach,
                health,
                note,
                until: h.bake_until.filter(|_| h.state == HostRolloutState::Baking),
            })
        })
        .collect();
    out.sort_by_key(|t| t.health.state);
    out
}

/// The resources `area` changes, and on which targets.
fn planned(d: &RolloutDetail, runs: &Runs, area: &Area) -> Vec<Planned> {
    let name = area.name.as_str();
    let mut out: Vec<Planned> = Vec::new();
    let targets: Vec<&str> = area.targets.iter().map(|(t, _)| t.as_str()).collect();
    if let Some(m) = module_of(d.fleet.as_ref(), runs, name, &targets) {
        for s in m.steps.iter().filter(|s| !s.variants.is_empty()) {
            // An address names its type: what happens to it says more.
            let diff = s.variants.iter().find_map(|v| v.value.diff);
            let kind = match diff.filter(|_| address(&s.kind, &s.key).is_some()) {
                Some(diff) => verb(diff).to_owned(),
                None => s.kind.clone(),
            };
            out.push(Planned {
                resource: s.resource(),
                kind,
                name: s.key.clone(),
                on: s.changed_hosts().cloned().collect(),
            });
        }
        for h in &m.handlers {
            out.push(Planned {
                resource: format!("{name}:{}", h.value.handler),
                kind: h.value.kind.clone(),
                name: h.value.handler.clone(),
                on: h.hosts.clone(),
            });
        }
    }
    for r in d
        .fleet
        .iter()
        .flat_map(|p| &p.removals)
        .filter(|r| r.value.module == name && r.value.cleanup)
    {
        out.push(Planned {
            resource: r.value.resource(),
            kind: r.value.kind.clone(),
            name: r.value.key.clone(),
            on: r.hosts.clone(),
        });
    }
    // A workload that leaves its cluster, before it has planned its removal.
    let leaving: Vec<String> = d
        .phases
        .iter()
        .flat_map(|p| &p.hosts)
        .filter(|h| h.removal && h.workload.as_deref() == Some(name))
        .map(units::key)
        .filter(|k| !out.iter().any(|p| p.on.contains(k)))
        .collect();
    if !leaving.is_empty() {
        out.push(Planned {
            resource: format!("everything {name} runs on its cluster"),
            kind: "removal".into(),
            name: "job".into(),
            on: leaving,
        });
    }
    out
}

/// Where `p` stands on `target`.
fn item(
    p: &Planned,
    target: &str,
    reach: Reach,
    run: Option<&TargetRun>,
    plan: &FleetPlan,
    area: &str,
) -> Item {
    // The plan's resource as this target has it.
    let id = own_text(plan, &p.resource, target);
    let step = run.and_then(|r| {
        r.report
            .modules
            .iter()
            .filter(|m| m.name == area)
            .flat_map(|m| m.steps.iter().chain(&m.handlers))
            .find(|s| s.id == id)
    });
    let ran = step.map(|s| s.state).or_else(|| {
        run?.report
            .removals
            .iter()
            .find(|r| r.resource == id)
            .map(|r| r.state)
    });
    let state = match ran {
        // Undone with the rest of its module: not what went wrong.
        Some(StepState::RolledBack) => State::Off,
        Some(StepState::Changed | StepState::Unchanged) | None if reach == Reach::RolledBack => {
            State::Off
        }
        Some(StepState::Skipped | StepState::NotRun) => State::Waiting,
        Some(state) => state.into(),
        // Already in place by the time it was reached.
        None if reach.applied() => State::Ok,
        None => State::Waiting,
    };
    let said = match state {
        State::Failed | State::NeedsYou => step
            .and_then(|s| s.error.as_ref())
            .map(|e| e.message.clone()),
        State::Working => step.and_then(|s| s.result.clone()),
        _ => None,
    };
    Item {
        kind: p.kind.clone(),
        name: own_text(plan, &p.name, target),
        resource: id,
        state,
        said,
    }
}

/// `text` with its fact placeholders as `target` holds them.
fn own_text(plan: &FleetPlan, text: &str, target: &str) -> String {
    segments(text)
        .into_iter()
        .map(|s| match s {
            Segment::Text(t) => t,
            Segment::Secret { raw, .. } => raw,
            Segment::Fact { raw, path } => plan
                .fact(path)
                .and_then(|f| f.values.get(target))
                .map_or(raw, String::as_str),
        })
        .collect()
}

/// How a target of an area is, in a word or two and what those leave out:
/// what went wrong with it, else how far it is, else its health.
fn stands(h: &RolloutHost, reach: Reach, target: Option<&HostSummary>) -> (Status, Option<String>) {
    use HostRolloutState as S;
    let failing =
        (!h.failed_checks.is_empty()).then(|| format!("{} failing", h.failed_checks.join(", ")));
    let say = |state, text: &str, note: Option<String>| (Status::new(state, text), note);
    let ill = health_failing(h, target);
    match reach {
        Reach::Done | Reach::Applied if ill => say(State::Failed, "health failing", failing),
        Reach::Done if h.state == S::Failed => {
            let at = h.failed_module.as_ref();
            say(
                State::Failed,
                "failed",
                Some(at.map_or("on something else".into(), |m| format!("at {m}"))),
            )
        }
        Reach::Done if h.state == S::Healthy => say(State::Ok, "healthy", None),
        Reach::Done => say(State::Ok, "applied", None),
        Reach::Applied if h.state == S::Baking => say(State::Working, "baking", None),
        Reach::Applied if h.state == S::Rebooting => say(State::Working, "rebooting", None),
        Reach::Applied => say(
            State::Working,
            "applied",
            Some("still on other units".into()),
        ),
        Reach::Applying => say(State::Working, "applying", None),
        Reach::Failed if h.needs_attention => say(
            State::Failed,
            "failed",
            Some("and so did its rollback".into()),
        ),
        Reach::Failed => say(State::Failed, "failed", failing),
        Reach::RolledBack => say(State::Failed, "rolled back", None),
        Reach::Skipped => say(State::Off, "skipped", None),
        Reach::Held => say(State::NeedsYou, "held", failing),
        Reach::Rest if h.state == S::Failed => say(
            State::Waiting,
            "not reached",
            Some("it failed before this".into()),
        ),
        Reach::Rest if h.needs_approval && h.standing.state == State::NeedsYou => {
            say(State::NeedsYou, "needs approval", None)
        }
        Reach::Rest if h.needs_approval => {
            say(State::Waiting, "waiting", Some(h.standing.message.clone()))
        }
        Reach::Rest => match clusters::waiting(h) {
            Some(w) if w.blocked() => say(State::NeedsYou, "waiting", Some(w.describe())),
            Some(w) => say(State::Waiting, "waiting", Some(w.describe())),
            None if matches!(h.state, S::Applying | S::Baking) => {
                say(State::Waiting, "still to come", None)
            }
            None => say(State::Waiting, "waiting", Some("for its turn".into())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buckle_api::{RolloutState, RunReport};
    use serde_json::json;

    /// A rollout of one module, `web`, whose plan writes a file and restarts
    /// a service on every target: `(target, phase, state)`.
    fn rollout(targets: &[(&str, &str, &str)]) -> RolloutDetail {
        let now = chrono::Utc::now();
        let mut phases: Vec<serde_json::Value> = Vec::new();
        for name in ["home", "cloud"] {
            let hosts: Vec<_> = targets
                .iter()
                .filter(|(_, p, _)| *p == name)
                .map(|(t, p, state)| {
                    let stands = match *state {
                        "planned" => State::NeedsYou,
                        _ => State::Waiting,
                    };
                    json!({"host": t, "phase": p, "wave": 1, "state": state, "updated_at": now,
                        "standing": buckle_api::Status::new(stands, ""),
                        "failed_module": (*state == "failed").then_some("web")})
                })
                .collect();
            phases.push(json!({
                "name": name, "state": "running", "parallel": "1", "approval": "auto",
                "bake_seconds": 0, "max_failures": "0", "virtual_stage": false, "hosts": hosts,
            }));
        }
        let names: Vec<&str> = targets.iter().map(|t| t.0).collect();
        serde_json::from_value(json!({
            "id": "1", "revision": "r", "revision_message": "m", "state": "rolling",
            "started_at": now, "triggered_by": "ben", "hosts_total": 1, "hosts_done": 0,
            "hosts_failed": 0, "phases": phases, "plans": [], "events": [],
            "fleet": {
                "hosts": names,
                "modules": [{
                    "module": "web", "hosts": names,
                    "steps": [{
                        "task": "conf", "kind": "file.template", "key": "/etc/«fact:target.id».conf",
                        "variants": [{"hosts": names, "value": {
                            "kind": "file.template", "key": "/etc/web.conf", "outcome": "change",
                            "diff": "create", "summary": "create /etc/web.conf",
                        }}],
                    }],
                    "handlers": [{"hosts": names, "value": {
                        "handler": "restart", "kind": "systemd.restart", "summary": "restart web",
                    }}],
                }, {"module": "idle", "hosts": names, "steps": []}],
                "facts": [{"path": "target.id", "distinct": 2, "samples": [],
                    "values": names.iter().map(|n| (*n, *n)).collect::<BTreeMap<_, _>>()}],
            },
        }))
        .unwrap()
    }

    /// `target`'s run: `web` in `state`, its file step in `step`.
    fn run(target: &str, state: &str, step: &str) -> TargetRun {
        let report: RunReport = serde_json::from_value(json!({
            "id": "run", "host": target, "revision": "r", "plan_digest": "d", "state": "running",
            "updated_at": chrono::Utc::now(),
            "counts": {"modules": buckle_api::ModuleCounts::default(), "steps": buckle_api::StepCounts::default()},
            "modules": [{"name": "web", "state": state, "steps": [{
                "id": format!("file.template[/etc/{target}.conf]"), "kind": "file.template",
                "summary": "create", "state": step, "diff": "create",
            }]}],
        }))
        .unwrap();
        TargetRun::new(target.to_owned(), report)
    }

    fn runs(of: &[(&str, &str, &str)]) -> Runs {
        of.iter()
            .map(|(t, state, step)| (t.to_string(), run(t, state, step)))
            .collect()
    }

    #[test]
    fn an_area_says_what_went_wrong_then_what_moves_then_what_it_waits_for() {
        type Case<'a> = (
            &'a str,
            &'a [(&'a str, &'a str, &'a str)],
            &'a [(&'a str, &'a str, &'a str)],
            (State, &'a str, usize),
        );
        let cases: &[Case] = &[
            (
                "all healthy",
                &[("a", "home", "healthy"), ("b", "home", "healthy")],
                &[],
                (State::Ok, "Done", 2),
            ),
            (
                "a failure outranks what is under way",
                &[("a", "home", "failed"), ("b", "home", "applying")],
                &[("b", "running", "running")],
                (State::Failed, "Failed on a", 0),
            ),
            (
                "applying",
                &[("a", "home", "healthy"), ("b", "home", "applying")],
                &[("b", "running", "running")],
                (State::Working, "Applying on b", 1),
            ),
            (
                "applied where the target is on another unit",
                &[("a", "home", "applying"), ("b", "home", "pending")],
                &[("a", "applied", "changed")],
                (State::Working, "Applied on 1 of 2", 1),
            ),
            (
                "not reached on a target that is on another unit",
                &[("a", "home", "applying")],
                &[("a", "pending", "pending")],
                (State::Waiting, "Not started", 0),
            ),
            (
                "baking",
                &[("a", "home", "baking"), ("b", "cloud", "planned")],
                &[],
                (State::Working, "Baking on a", 1),
            ),
            (
                "waiting for an approval",
                &[("a", "home", "healthy"), ("b", "cloud", "planned")],
                &[],
                (State::NeedsYou, "Needs approval in cloud", 1),
            ),
            (
                "an approval nobody can give yet",
                &[("a", "home", "healthy"), ("b", "cloud", "pending")],
                &[],
                (State::Waiting, "Needs approval in cloud later", 1),
            ),
            (
                "held",
                &[("a", "home", "held"), ("b", "home", "healthy")],
                &[],
                (State::NeedsYou, "Held on a", 1),
            ),
            (
                "undone",
                &[("a", "home", "rolled_back")],
                &[("a", "applied", "changed")],
                (State::Failed, "Rolled back on a", 0),
            ),
        ];
        for (what, targets, ran, (tone, text, applied)) in cases {
            let got = areas(&rollout(targets), &runs(ran), &["cloud"]);
            let web = got.get("web").expect("the area");
            assert_eq!(
                (web.status.state, web.status.text.as_str(), web.applied()),
                (*tone, *text, *applied),
                "{what}"
            );
        }
    }

    #[test]
    fn a_failure_beyond_the_limit_stops_the_other_targets() {
        let mut d = rollout(&[("a", "home", "failed"), ("b", "home", "pending")]);
        d.limits = vec![
            serde_json::from_value(json!({
                "kind": "module", "name": "web", "total": 2, "queued": 1, "failures": ["a"],
            }))
            .unwrap(),
        ];
        let got = areas(&d, &Runs::new(), &[]);
        assert_eq!(got.get("web").unwrap().status.text, "Stopped by a");
    }

    #[test]
    fn what_changes_nothing_is_only_named() {
        let got = areas(&rollout(&[("a", "home", "healthy")]), &Runs::new(), &[]);
        assert_eq!(got.list.len(), 1);
        assert_eq!(got.unchanged, ["idle"]);
    }

    #[test]
    fn what_an_earlier_attempt_applied_stays_done() {
        let d = rollout(&[("a", "home", "applying")]);
        let mut again = run("a", "unchanged", "unchanged");
        again.report.modules[0].steps.clear();
        again.absorb(1, run("a", "applied", "changed").report);
        let runs = Runs::from([("a".to_owned(), again)]);
        assert_eq!(
            areas(&d, &runs, &[]).get("web").unwrap().on("a"),
            Some(Reach::Done)
        );
    }

    /// A module planned once its facts are in is described from the runs.
    #[test]
    fn a_deferred_module_is_filled_in_by_its_first_run() {
        let mut d = rollout(&[("a", "home", "applying"), ("b", "home", "pending")]);
        let fleet = d.fleet.as_mut().unwrap();
        fleet.modules.clear();
        fleet.deferred = vec![Shared {
            hosts: vec!["a".into(), "b".into()],
            value: buckle_api::ModuleNote {
                module: "web".into(),
                reason: "waits for docker.version".into(),
                ..Default::default()
            },
        }];
        let before = areas(&d, &Runs::new(), &[]);
        // Without a run the target's state stands for it.
        d.phases[0].hosts[0].state = HostRolloutState::Pending;
        let idle = areas(&d, &Runs::new(), &[]);
        let idle = idle.get("web").unwrap();
        assert_eq!(idle.status.text, "Not planned yet");
        assert!(
            idle.unplanned
                .as_deref()
                .unwrap()
                .contains("docker.version")
        );
        assert!(before.get("web").unwrap().unplanned.is_none());

        d.phases[0].hosts[0].state = HostRolloutState::Applying;
        let runs = runs(&[("a", "running", "running")]);
        let got = areas(&d, &runs, &[]);
        let web = got.get("web").unwrap();
        assert!(web.summary.contains("adds"), "{}", web.summary);
        assert_eq!(progress(&d, &runs, web, &BTreeMap::new())[0].items.len(), 1);
    }

    #[test]
    fn a_workload_without_a_plan_is_an_area_of_its_own() {
        let mut d = rollout(&[("a", "home", "healthy")]);
        let mut grafana = d.phases[0].hosts[0].clone();
        grafana.host = "nomad".into();
        grafana.workload = Some("grafana".into());
        grafana.kind = buckle_api::TargetKind::Workload;
        grafana.state = HostRolloutState::Pending;
        grafana.waiting = Some(buckle_api::RolloutWait {
            kind: buckle_api::RolloutWaitKind::Needs,
            reason: "needs host/web".into(),
        });
        let mut leaving = grafana.clone();
        leaving.workload = Some("grey".into());
        leaving.removal = true;
        d.phases[0].hosts.extend([grafana, leaving]);
        let got = areas(&d, &Runs::new(), &[]);
        let grafana = got.get("grafana").unwrap();
        assert_eq!(grafana.unplanned.as_deref(), Some("needs host/web"));
        assert!(got.get("grey").unwrap().summary.contains("removes"));
    }

    #[test]
    fn progress_reads_each_resource_of_each_target() {
        let d = rollout(&[
            ("a", "home", "healthy"),
            ("b", "home", "applying"),
            ("c", "home", "failed"),
            ("d", "cloud", "planned"),
            ("e", "home", "healthy"),
        ]);
        let mut runs = runs(&[
            ("a", "applied", "changed"),
            ("b", "running", "running"),
            ("c", "failed", "failed"),
        ]);
        runs.get_mut("c").unwrap().report.modules[0].steps[0].error =
            serde_json::from_value(json!({"kind": "user", "message": "rejected"})).unwrap();
        // `e` is done, and has fallen ill since.
        let ill = HostSummary {
            id: "e".into(),
            health: buckle_api::HealthSummary::Failing,
            ..crate::fixtures::data::hosts(chrono::Utc::now())[0].clone()
        };
        let targets = BTreeMap::from([("e".to_owned(), ill)]);
        let all = areas(&d, &runs, &[]);
        let got = progress(&d, &runs, all.get("web").unwrap(), &targets);
        let read: Vec<(&str, Vec<State>, State)> = got
            .iter()
            .map(|t| {
                let marks = t.items.iter().map(|i| i.state).collect();
                (t.target.as_str(), marks, t.health.state)
            })
            .collect();
        assert_eq!(
            read,
            [
                ("c", vec![State::Failed, State::Waiting], State::Failed),
                ("e", vec![State::Ok, State::Ok], State::Failed),
                ("b", vec![State::Working, State::Waiting], State::Working),
                ("d", vec![State::Waiting, State::Waiting], State::Waiting),
                ("a", vec![State::Ok, State::Ok], State::Ok),
            ],
            "what is wrong comes first"
        );
        let failed = &got[0].items[0];
        assert_eq!(failed.name, "/etc/c.conf", "as the target has it");
        assert_eq!(failed.said.as_deref(), Some("rejected"));
    }

    #[test]
    fn a_finished_rollout_waits_for_nothing() {
        let mut d = rollout(&[("a", "home", "healthy"), ("b", "cloud", "planned")]);
        d.summary.state = RolloutState::Aborted;
        let got = areas(&d, &Runs::new(), &["cloud"]);
        assert_eq!(got.get("web").unwrap().status.text, "Applied on 1 of 2");
    }

    /// Targets that failed alike are one problem, told by the step it
    /// stopped at.
    #[test]
    fn an_areas_problems_are_told_once() {
        let d = rollout(&[
            ("a", "home", "failed"),
            ("b", "home", "failed"),
            ("c", "home", "healthy"),
        ]);
        let mut runs = runs(&[("a", "failed", "failed"), ("b", "failed", "failed")]);
        for r in runs.values_mut() {
            r.report.modules[0].steps[0].error = serde_json::from_value(json!({
                "kind": "user", "message": "rejected", "causes": ["no port"],
                "advice": ["add a port"],
            }))
            .unwrap();
        }
        let all = areas(&d, &runs, &[]);
        let found = problems(&d, &runs, all.get("web").unwrap());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].targets, ["a", "b"]);
        assert_eq!(
            (found[0].said.as_str(), found[0].cause.as_deref()),
            ("rejected", Some("no port"))
        );
        assert_eq!(found[0].fix.as_deref(), Some("add a port"));
    }

    #[test]
    fn a_warning_belongs_to_the_module_it_names() {
        let mut plan = rollout(&[("a", "home", "planned")]).fleet.unwrap();
        plan.warnings = [
            "web/command.run[x] always runs",
            "Changing file.template[/etc/«fact:target.id».conf] restarts it",
            "webhook/command.run[x] always runs",
        ]
        .into_iter()
        .map(|w| Shared {
            hosts: vec!["a".into()],
            value: w.to_owned(),
        })
        .collect();
        assert_eq!(warnings(&plan, "web").len(), 2);
    }
}
