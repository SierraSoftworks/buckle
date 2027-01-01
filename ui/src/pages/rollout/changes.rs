//! What a rollout changes, side by side: every module and workload it
//! touches with how far that got, and beside the list the one that is open,
//! as what changes or as how far each target is. A target picked in the
//! pipeline (or in an area's progress) takes the pane's place.

use std::collections::BTreeMap;
use std::rc::Rc;

use buckle_api::{
    DiffKind, FleetPlan, FleetStep, HostSummary, PlanGroup, RemovalView, RolloutDetail,
    RolloutState, Shared, State, StepOutcome, StepView,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use yew::prelude::*;

use super::target::{TargetPane, approvable_alone};
use super::{Ask, failed};
use crate::app::Route;
use crate::components::diff::FactExemplars;
use crate::components::plan::{Mark as Change, mark as change_mark};
use crate::components::ui::{Badge, Note, NoteKind, state_icon};
use crate::components::{
    Button, Countdown, DiffView, Meter, Pill, PlanGroupView, RouteLink, Segment, Segmented, icons,
    secret_text,
};
use crate::logic::areas::{
    Area, Areas, Problem, Reach, Runs, TargetProgress, module_of, problems, progress, warnings,
};
use crate::logic::fleet_plan::{Phases, scope_label, scope_title, unit_label};
use crate::logic::format::count;
use crate::logic::limits;
use crate::logic::tone::{Tone, rollout_finished, tone_of};
use crate::logic::units;
use crate::logic::words::{address, step_does, verb};

/// What the section shows, kept in the URL so that a link shows what its
/// sender saw. An area named here is picked out in the pipeline.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Shown {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    /// `progress` for how far each target is, else what changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    /// A target, by key, in place of the area.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Properties, PartialEq)]
pub(super) struct ChangesProps {
    pub detail: RolloutDetail,
    pub areas: Rc<Areas>,
    pub runs: Rc<Runs>,
    /// The fleet's targets by id, for one's own page and health.
    pub hosts: BTreeMap<String, HostSummary>,
    /// The rollout's distinct plans, for a target yet to run.
    pub plans: Vec<PlanGroup>,
    pub shown: Shown,
    /// The area that is open, by name.
    pub open: Option<String>,
    pub on_show: Callback<Shown>,
    pub admin: bool,
    pub on_ask: Callback<Ask>,
    /// Runs a decision without a dialog.
    pub on_run: Callback<Ask>,
    pub now: DateTime<Utc>,
}

#[function_component(ChangesPane)]
pub(super) fn changes_pane(props: &ChangesProps) -> Html {
    let (d, areas) = (&props.detail, &props.areas);
    let area = props.open.as_deref().and_then(|a| areas.get(a));
    let facts = d.fleet.as_ref().map(|f| f.facts.clone());
    let exemplars = use_memo(facts, |f| {
        FactExemplars(Rc::new(FleetPlan {
            facts: f.clone().unwrap_or_default(),
            ..Default::default()
        }))
    });
    let phases = Phases(
        d.phases
            .iter()
            .map(|p| (p.name.clone(), p.hosts.iter().map(units::key).collect()))
            .collect(),
    );
    let target = props.shown.target.as_ref().and_then(|key| {
        d.phases
            .iter()
            .flat_map(|p| &p.hosts)
            .find(|h| units::key(h) == *key)
    });
    let pane = match (target, area) {
        (Some(h), _) => {
            let back = {
                let (on_show, shown) = (props.on_show.clone(), props.shown.clone());
                Callback::from(move |_: MouseEvent| {
                    on_show.emit(Shown {
                        target: None,
                        ..shown.clone()
                    })
                })
            };
            html! { <>
                if let Some(a) = area {
                    <p class="areas__back"><button type="button" class="link-button" onclick={back}>{ format!("Back to {}", a.path) }</button></p>
                }
                <TargetPane key={units::key(h)} detail={d.clone()} host={h.clone()} target={props.hosts.get(&h.host).cloned()} plans={props.plans.clone()}
                    admin={props.admin} on_ask={props.on_ask.clone()} on_run={props.on_run.clone()} now={props.now} />
            </> }
        }
        (None, Some(a)) => area_pane(props, a, &phases),
        (None, None) => nothing(props),
    };
    // A warning that names no area is said once for all of them.
    let general: Vec<&Shared<String>> = d
        .fleet
        .as_ref()
        .map(|f| {
            let told: Vec<&Shared<String>> = areas
                .list
                .iter()
                .flat_map(|a| warnings(f, &a.name))
                .collect();
            f.warnings.iter().filter(|w| !told.contains(w)).collect()
        })
        .unwrap_or_default();
    html! {
        <ContextProvider<FactExemplars> context={(*exemplars).clone()}>
        <ContextProvider<Phases> context={phases.clone()}>
            { for general.into_iter().map(warning) }
            <div class={classes!("areas", areas.list.is_empty().then_some("areas--empty"))}>
                if !areas.list.is_empty() {
                    <ul class="areas__menu" aria-label="What this rollout changes">
                        { for areas.list.iter().map(|a| item(a, props, target.is_none())) }
                    </ul>
                }
                <div class="areas__pane" id="changes-pane" data-testid="area-pane">{ pane }</div>
            </div>
            { foot(props) }
        </ContextProvider<Phases>>
        </ContextProvider<FactExemplars>>
    }
}

/// An area in the list: how much of it is applied, and where it stands.
fn item(a: &Area, props: &ChangesProps, areas_shown: bool) -> Html {
    let open = areas_shown && props.open.as_deref() == Some(a.name.as_str());
    let picked = open && props.shown.area.is_some();
    let onclick = {
        let (on_show, shown, name) = (props.on_show.clone(), props.shown.clone(), a.name.clone());
        Callback::from(move |_: MouseEvent| {
            on_show.emit(Shown {
                // Pressed again, it is no longer picked out.
                area: (!picked).then(|| name.clone()),
                view: shown.view.clone(),
                target: None,
            })
        })
    };
    let segments: Vec<Segment> = Reach::PARTS
        .iter()
        .map(|(reach, state, label)| Segment::new(a.count(*reach), *state, label))
        .collect();
    let total = a.targets.len();
    html! {
        <li>
            <button type="button" class={classes!("area", open.then_some("area--open"))} aria-pressed={open.to_string()}
                data-area={a.name.clone()} {onclick}>
                <span class="area__name">{ a.path.clone() }</span>
                <span class="area__count" title={format!("applied on {} of {}", a.applied(), count(total, "target", "targets"))}>
                    { format!("{}/{total}", a.applied()) }
                </span>
                if a.unplanned.is_none() { <Meter {segments} {total} class="area__meter" /> }
                <span class={classes!("area__status", tone_of(a.status.state).class())}>{ a.status.text.clone() }</span>
            </button>
        </li>
    }
}

fn area_pane(props: &ChangesProps, a: &Area, phases: &Phases) -> Html {
    let by_target = props.shown.view.as_deref() == Some("progress");
    let on_view = {
        let (on_show, shown) = (props.on_show.clone(), props.shown.clone());
        Callback::from(move |v: AttrValue| {
            on_show.emit(Shown {
                view: (v == "progress").then(|| v.to_string()),
                ..shown.clone()
            })
        })
    };
    let approve = props
        .detail
        .phases
        .iter()
        .flat_map(|p| &p.hosts)
        .filter(|h| props.admin && a.on(&units::key(h)).is_some())
        .find_map(|h| approvable_alone(&props.detail, h))
        .map(|scope| {
            let on_ask = props.on_ask.clone();
            let onclick =
                Callback::from(move |_: MouseEvent| on_ask.emit(Ask::Approve(scope.clone())));
            html! { <Button small=true {onclick}>{ "Approve…" }</Button> }
        });
    let head = html! {
        <div class="areas__head">
            <h3 data-testid="area-name"><RouteLink to={Route::path(&a.path)}>{ a.path.clone() }</RouteLink></h3>
            <p class="muted">{ secret_text(&a.summary) }</p>
            if a.unplanned.is_none() {
                <Segmented label="Show" testid="area-view" value={if by_target { "progress" } else { "changes" }}
                    options={vec![("changes".into(), "What changes".into()), ("progress".into(), "Progress".into())]} on_change={on_view} />
            }
            { approve.unwrap_or_default() }
        </div>
    };
    let problems = problems(&props.detail, &props.runs, a);
    let body = if let Some(why) = &a.unplanned {
        let on: Vec<String> = a
            .targets
            .iter()
            .map(|(t, _)| {
                // `on lab-nomad` says it, under the workload's own name.
                let label = unit_label(t);
                label
                    .strip_prefix(&format!("{} on ", a.name))
                    .map(str::to_owned)
                    .unwrap_or(label)
            })
            .collect();
        html! { <>
            <p class="areas__why">{ secret_text(why) }</p>
            if !on.is_empty() && *on != [a.name.clone()] { <p class="muted small">{ format!("On {}.", on.join(", ")) }</p> }
        </> }
    } else if by_target {
        let on_target = {
            let (on_show, shown) = (props.on_show.clone(), props.shown.clone());
            Callback::from(move |t: String| {
                on_show.emit(Shown {
                    target: Some(t),
                    ..shown.clone()
                })
            })
        };
        let targets = progress(&props.detail, &props.runs, a, &props.hosts);
        // With one target there is nothing to pick from.
        let open = targets.len() == 1;
        html! {
            <ul class="target-list" data-testid="area-progress">
                { for targets.iter().map(|t| html! {
                    <TargetRow key={format!("{}/{}", a.name, t.target)} progress={t.clone()} {open} on_target={on_target.clone()} />
                }) }
            </ul>
        }
    } else {
        what_changes(props, a, &problems, phases)
    };
    html! { <>
        { head }
        if !by_target { { for problems.iter().map(|p| problem(props, a, p)) } }
        { body }
        { below(&props.detail, a) }
    </> }
}

/// What went wrong, what it keeps from happening, and what to do.
fn problem(props: &ChangesProps, a: &Area, p: &Problem) -> Html {
    let names: Vec<String> = p.targets.iter().map(|t| unit_label(t)).collect();
    let who = match names.as_slice() {
        [a, b, c, rest @ ..] if !rest.is_empty() => {
            format!("{a}, {b}, {c} and {} more", rest.len())
        }
        names => names.join(", "),
    };
    let verb = if p.state == State::Failed {
        "failed"
    } else if names.len() == 1 {
        "is held"
    } else {
        "are held"
    };
    let stops = p.state == State::Failed
        && a.count(Reach::Rest) > 0
        && limits::lines(&props.detail)
            .iter()
            .any(|l| l.name == a.name && l.stopped());
    let all = failed(&props.detail).len();
    let retry = (props.admin && p.state == State::Failed).then(|| {
        let (label, ask) = match (p.targets.as_slice(), names.as_slice()) {
            ([t], [name]) => (format!("Retry {name}"), Ask::Host("retry", t.clone())),
            _ => (format!("Retry all {all} failed"), Ask::Action("retry")),
        };
        let on_run = props.on_run.clone();
        html! {
            <Button small=true onclick={Callback::from(move |_: MouseEvent| on_run.emit(ask.clone()))}>{ label }</Button>
        }
    });
    let end = |s: &str| {
        if s.ends_with(['.', '!', '?']) {
            " "
        } else {
            ". "
        }
    };
    html! {
        <Note kind={if p.state == State::Failed { NoteKind::Danger } else { NoteKind::Warn }} aside={retry.unwrap_or_default()} testid="area-problem">
            <strong>
                { format!("{who} {verb}") }
                if let Some((step, resource)) = &p.step { { " at " }<span title={resource.clone()}>{ secret_text(step) }</span> }
                { ": " }
            </strong>
            { secret_text(&p.said) }{ end(&p.said) }
            if let Some(cause) = &p.cause { { secret_text(cause) }{ end(cause) } }
            if stops { { format!("No other target starts {} until it is retried or skipped. ", a.name) } }
            if let Some(fix) = &p.fix { { "To fix: " }{ secret_text(fix) } }
        </Note>
    }
}

fn what_changes(props: &ChangesProps, a: &Area, problems: &[Problem], phases: &Phases) -> Html {
    let d = &props.detail;
    let on: Vec<&str> = a.targets.iter().map(|(t, _)| t.as_str()).collect();
    let all: Vec<String> = on.iter().map(|t| (*t).to_owned()).collect();
    let module = module_of(d.fleet.as_ref(), &props.runs, &a.name, &on);
    let steps: Vec<&FleetStep> = module
        .iter()
        .flat_map(|m| &m.steps)
        .filter(|s| !s.variants.is_empty())
        .collect();
    // The one that failed, else the first there is something to see of.
    let failed = problems
        .iter()
        .filter_map(|p| p.step.as_ref())
        .find_map(|(_, r)| steps.iter().position(|s| s.resource() == *r));
    let first = failed.or_else(|| {
        steps
            .iter()
            .position(|s| s.variants.first().is_some_and(|v| shows(&v.value)))
    });
    let deferred = module.as_ref().is_some_and(|m| !m.deferred.is_empty());
    let scope = |hosts: &[String]| scope(&all, hosts, phases);
    let plan = d.fleet.as_ref();
    let removals = plan
        .into_iter()
        .flat_map(|f| &f.removals)
        .filter(|r| r.value.module == a.name);
    let rehomed = plan.into_iter().flat_map(|f| &f.rehomed).filter(|r| {
        crate::logic::run::resource_module(&r.value.to).unwrap_or(&r.value.to) == a.name
    });
    let leaves = d
        .phases
        .iter()
        .flat_map(|p| &p.hosts)
        .filter(|h| h.removal && h.workload.as_deref() == Some(a.name.as_str()))
        .filter_map(units::cluster)
        .collect::<Vec<_>>();
    html! { <>
        { for plan.map(|f| warnings(f, &a.name)).unwrap_or_default().into_iter().map(warning) }
        { lost(&steps) }
        if !leaves.is_empty() {
            <p class="areas__why">{ format!("Left the configuration of {}: this removes its job there.", listed(&leaves)) }</p>
        }
        <ul class="change-list" data-testid="area-changes">
            { for steps.iter().enumerate().map(|(i, s)| html! {
                <ChangeRow key={format!("{}/{}", a.name, s.resource())} step={(*s).clone()} targets={all.clone()} open={first == Some(i)} />
            }) }
            { for module.iter().flat_map(|m| &m.handlers).map(|h| html! {
                <li class="change" data-resource={format!("{}:{}", a.name, h.value.handler)}>
                    <div class="change__row">
                        <span class="mark mark--handler" title="runs once the rest is done">{ icons::refresh() }</span>
                        <span class="change__resource">{ h.value.handler.clone() }</span>
                        <span class="change__kind">{ h.value.kind.clone() }</span>
                        <span class="change__does">{ secret_text(&h.value.summary) }</span>
                        { scope(&h.hosts) }
                    </div>
                </li>
            }) }
            { for removals.map(|r| removal(&r.value, scope(&r.hosts))) }
            { for rehomed.map(|r| html! {
                <li class="change">
                    <div class="change__row">
                        { change_mark(Change::Forget) }
                        <span class="change__resource">{ secret_text(&format!("{} → {}", r.value.from, r.value.to)) }</span>
                        <span class="change__does">{ secret_text(&r.value.summary) }</span>
                        { scope(&r.hosts) }
                    </div>
                </li>
            }) }
        </ul>
        if deferred {
            <p class="muted small">{ "Planned ahead of what it waits on. Applied only if its real plan keeps these resources and actions; otherwise it asks for approval again." }</p>
        }
    </> }
}

/// What a stack's plan takes away, which no rollback brings back.
fn lost(steps: &[&FleetStep]) -> Html {
    let of = |diff: DiffKind| {
        steps
            .iter()
            .filter(|s| address(&s.kind, &s.key).is_some())
            .filter(|s| {
                s.variants
                    .iter()
                    .any(|v| v.value.diff == Some(diff) && v.value.destructive)
            })
            .count()
    };
    let is = |n: usize| if n == 1 { "is" } else { "are" };
    let said = match (of(DiffKind::Replace), of(DiffKind::Delete)) {
        (0, 0) => return html! {},
        (r, 0) => format!("{} {} replaced.", count(r, "resource", "resources"), is(r)),
        (0, d) => format!("{} {} deleted.", count(d, "resource", "resources"), is(d)),
        (r, d) => format!(
            "{} {} replaced and {d} {} deleted.",
            count(r, "resource", "resources"),
            is(r),
            is(d)
        ),
    };
    html! {
        <Note kind={NoteKind::Warn} testid="stack-lost">
            <strong>{ said }</strong>
            { " A rollback leaves Terraform units as they are, so it does not undo this." }
        </Note>
    }
}

fn removal(r: &RemovalView, scope: Html) -> Html {
    html! {
        <li class="change" data-resource={r.resource()}>
            <div class="change__row">
                { change_mark(if r.cleanup { Change::Remove } else { Change::Forget }) }
                <span class="change__resource">{ secret_text(&r.key) }</span>
                <span class="change__kind">{ r.kind.clone() }</span>
                <span class="change__does">{ secret_text(&r.summary) }</span>
                if !r.cleanup { <Badge>{ "left in place" }</Badge> }
                if r.caution && r.cleanup {
                    <Badge tone={Tone::Warn} title="This kind's removal can take unrelated things down (dependent packages, files owned by a user).">{ icons::alert() }{ "caution" }</Badge>
                }
                { scope }
            </div>
        </li>
    }
}

/// Which of the area's targets a line is for, where that is not all of them.
fn scope(all: &[String], hosts: &[String], phases: &Phases) -> Html {
    if all.iter().all(|t| hosts.contains(t)) {
        return html! {};
    }
    let (_, label) = scope_label(all, hosts, phases);
    html! { <span class="change__scope" title={scope_title(hosts, phases)}>{ label }</span> }
}

fn warning(w: &Shared<String>) -> Html {
    html! { <Note kind={NoteKind::Warn} testid="plan-warning">{ secret_text(&w.value) }</Note> }
}

/// Whether a step has more to show than its line.
fn shows(s: &StepView) -> bool {
    s.outcome == StepOutcome::Change && (s.unified.is_some() || s.preview.is_some())
}

#[derive(Properties, PartialEq)]
struct ChangeRowProps {
    step: FleetStep,
    /// The targets its area changes.
    targets: Vec<String>,
    /// Open until pressed.
    open: bool,
}

/// One resource's change, its diff under it once open, with a tab for each
/// version where targets differ beyond their own values.
#[function_component(ChangeRow)]
fn change_row(props: &ChangeRowProps) -> Html {
    let s = &props.step;
    let phases = use_context::<Phases>().unwrap_or_default();
    let pressed = use_state(|| None::<bool>);
    let version = use_state(|| 0usize);
    let at = (*version).min(s.variants.len().saturating_sub(1));
    let Some(Shared { value: chosen, .. }) = s.variants.get(at) else {
        return html! {};
    };
    let changed: Vec<String> = s.changed_hosts().cloned().collect();
    let more = shows(chosen) || s.variants.len() > 1;
    let open = more && pressed.unwrap_or(props.open);
    let toggle = {
        let pressed = pressed.clone();
        Callback::from(move |_: MouseEvent| pressed.set(Some(!open)))
    };
    // The whole line opens it, except what has a use of its own.
    let on_row = {
        let toggle = toggle.clone();
        Callback::from(move |e: MouseEvent| {
            let own = e
                .target_dyn_into::<web_sys::Element>()
                .and_then(|t| t.closest("a, button, .fact").ok().flatten())
                .is_some();
            if more && !own {
                toggle.emit(e);
            }
        })
    };
    // An address names its type, and is long: what happens to it is said in
    // place of the type, and how on a line of its own.
    let stack = address(&s.kind, &s.key).is_some();
    let kind = match chosen.diff {
        Some(d) if stack => verb(d).to_owned(),
        _ => s.kind.clone(),
    };
    html! {
        <li class={classes!("change", stack.then_some("change--stack"))} data-resource={s.resource()}>
            <div class={classes!("change__row", more.then_some("change__row--opens"))} onclick={on_row}>
                { change_mark(Change::of(chosen)) }
                <span class="change__resource">{ secret_text(&s.key) }</span>
                <span class="change__kind">{ kind }</span>
                <span class="change__does">{ secret_text(&step_does(chosen)) }</span>
                if chosen.destructive && !matches!(chosen.diff, Some(DiffKind::Delete | DiffKind::Replace)) {
                    <Badge tone={Tone::Danger}>{ icons::alert() }{ "destructive" }</Badge>
                }
                if chosen.drifted {
                    <Badge title="This was changed outside Buckle since it was last applied. Applying puts it back.">{ "drifted" }</Badge>
                }
                if chosen.always_runs { <Badge tone={Tone::Warn}>{ "always runs" }</Badge> }
                if s.variants.len() > 1 { <span class="change__scope">{ format!("{} versions", s.variants.len()) }</span> }
                { scope(&props.targets, &changed, &phases) }
                if more {
                    <button type="button" class={classes!("change__toggle", open.then_some("change__toggle--open"))} onclick={toggle}
                        aria-expanded={open.to_string()} aria-label={format!("Diff of {}", s.resource())}>{ icons::chevron() }</button>
                }
            </div>
            if open {
                <div class="change__detail">
                    if s.variants.len() > 1 {
                        <Segmented label="Versions of this change" value={at.to_string()}
                            options={s.variants.iter().enumerate().map(|(i, v)| {
                                (AttrValue::from(i.to_string()), AttrValue::from(scope_label(&props.targets, &v.hosts, &phases).1))
                            }).collect::<Vec<_>>()}
                            on_change={{ let version = version.clone(); Callback::from(move |v: AttrValue| version.set(v.parse().unwrap_or(0))) }} />
                    }
                    { match (&chosen.unified, &chosen.preview) {
                        (Some(u), _) => html! { <DiffView unified={u.clone()} bare=true /> },
                        (None, Some(p)) => html! { <pre class="step__preview">{ secret_text(p) }</pre> },
                        _ => html! {},
                    } }
                </div>
            }
        </li>
    }
}

#[derive(Properties, PartialEq)]
struct TargetRowProps {
    progress: TargetProgress,
    /// Open until pressed.
    open: bool,
    on_target: Callback<String>,
}

/// How far one target is through the area's resources, and how it is; each
/// of the resources under it once open.
#[function_component(TargetRow)]
fn target_row(props: &TargetRowProps) -> Html {
    let t = &props.progress;
    let pressed = use_state(|| None::<bool>);
    let more = !t.items.is_empty();
    let open = more && pressed.unwrap_or(props.open);
    // The whole line opens it, its name the target itself.
    let toggle = {
        let pressed = pressed.clone();
        Callback::from(move |e: MouseEvent| {
            let name = e
                .target_dyn_into::<web_sys::Element>()
                .and_then(|t| t.closest(".link-button").ok().flatten())
                .is_some();
            if more && !name {
                pressed.set(Some(!open));
            }
        })
    };
    let on_name = {
        let (on_target, key) = (props.on_target.clone(), t.target.clone());
        Callback::from(move |_: MouseEvent| on_target.emit(key.clone()))
    };
    let label = unit_label(&t.target);
    let (parts, total, done) = match more {
        true => (t.parts(), t.items.len(), t.count(State::Ok)),
        // Nothing to go by but how far the target got.
        false => (
            Reach::PARTS
                .iter()
                .map(|(r, state, label)| (usize::from(*r == t.reach), *state, *label))
                .collect(),
            1,
            usize::from(t.reach.applied()),
        ),
    };
    let segments: Vec<Segment> = parts
        .into_iter()
        .map(|(n, state, label)| Segment::new(n, state, label))
        .collect();
    html! {
        <li class="target" data-target={t.target.clone()}>
            <div class={classes!("target__row", more.then_some("target__row--opens"))} onclick={toggle}>
                <span class="target__name">
                    <button type="button" class="link-button mono" title="Open its run" onclick={on_name}>{ label.clone() }</button>
                </span>
                <Meter {segments} {total} rest="not started" class="target__meter" />
                <span class="target__count" title={format!("{done} of {} done", count(total, "resource", "resources"))}>
                    { format!("{done}/{total}") }
                </span>
                <span class="target__health">
                    <Pill state={t.health.state} label={t.health.text.clone()} />
                    if let Some(until) = t.until { <span class="muted"><Countdown {until} />{ " left" }</span> }
                    if let Some(note) = &t.note { <span class="muted">{ secret_text(note) }</span> }
                </span>
                if more {
                    <button type="button" class={classes!("change__toggle", open.then_some("change__toggle--open"))}
                        aria-expanded={open.to_string()} aria-label={format!("Resources of {label}")}>{ icons::chevron() }</button>
                }
            </div>
            if open {
                <ul class="target__items">
                    { for t.items.iter().map(|i| html! {
                        <li class="target__item" data-resource={i.resource.clone()} data-state={i.word()}>
                            { state_icon(i.state) }
                            <span class="change__resource">{ secret_text(&i.name) }</span>
                            <span class="change__kind">{ i.kind.clone() }</span>
                            <span class="target__state">{ i.word() }</span>
                            if let Some(said) = &i.said { <span class="target__said">{ secret_text(said) }</span> }
                        </li>
                    }) }
                </ul>
            }
        </li>
    }
}

/// What an area runs after, and how much of its own limits is in use.
fn below(d: &RolloutDetail, a: &Area) -> Html {
    let usage = limits::lines(d)
        .into_iter()
        .find(|l| l.name == a.name)
        .filter(|_| !rollout_finished(d.summary.state));
    if a.needs.is_empty() && usage.is_none() {
        return html! {};
    }
    html! {
        <p class="areas__foot" data-testid="area-foot">
            if !a.needs.is_empty() { { format!("Runs after {}. ", a.needs.join(", ")) } }
            if let Some(l) = usage { <span title={l.tip.clone()} data-testid="area-limit">{ format!("Limited across targets: {}.", l.usage) }</span> }
        </p>
    }
}

/// The section of a rollout that changes nothing, or has yet to say.
fn nothing(props: &ChangesProps) -> Html {
    let d = &props.detail;
    if d.fleet.is_none() && !props.plans.is_empty() {
        return html! {
            <div class="plans">{ for props.plans.iter().map(|g| html! { <PlanGroupView group={g.clone()} /> }) }</div>
        };
    }
    let s = &d.summary;
    let waits = matches!(s.state, RolloutState::Detected | RolloutState::Planning);
    let unplanned = waits || s.state == RolloutState::Skipped || !props.areas.unplanned.is_empty();
    let text = match (unplanned, rollout_finished(s.state)) {
        (true, false) => {
            "Nothing is planned yet. What changes shows here as the targets answer with their plans."
        }
        (true, true) => "It ended before anything was planned.",
        _ if s.repair.is_some() => "Nothing to repair: every target is as configured.",
        _ => "This rollout changes nothing.",
    };
    html! { <p class="muted">{ text }</p> }
}

/// Up to six names, the rest counted.
fn listed(names: &[impl AsRef<str>]) -> String {
    let join = |names: &[&str]| names.join(", ");
    let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
    match names.as_slice() {
        [] => String::new(),
        [a] => (*a).to_owned(),
        names if names.len() > 7 => {
            format!("{} and {} more", join(&names[..6]), names.len() - 6)
        }
        [rest @ .., last] => format!("{} and {last}", join(rest)),
    }
}

/// What the rollout leaves alone, and what is not known yet.
fn foot(props: &ChangesProps) -> Html {
    let (d, areas) = (&props.detail, &props.areas);
    let held: Vec<String> = d
        .fleet
        .iter()
        .flat_map(|f| &f.held)
        .map(|n| n.value.module.clone())
        .collect();
    let is = |n: usize| if n == 1 { "is" } else { "are" };
    // A repair of some units did not look at the others.
    let asked = |name: &String| match &d.summary.repair {
        Some(r) => r.units.is_empty() || r.units.contains(name),
        None => true,
    };
    let (found, others): (Vec<String>, Vec<String>) =
        areas.unchanged.iter().cloned().partition(asked);
    let why = match d.summary.of_commit() {
        true => "not changed by this commit and left alone",
        false => "as configured",
    };
    let alone = [(found, why), (others, "not part of this repair")];
    // What a commit leaves alone stays as someone changed it.
    let mut drifted: Vec<&str> = Vec::new();
    if d.summary.of_commit() && !rollout_finished(d.summary.state) {
        let here = d.phases.iter().flat_map(|p| &p.hosts);
        drifted.extend(
            here.filter_map(|h| props.hosts.get(units::cluster(h).unwrap_or(&h.host)))
                .filter(|h| h.drifted)
                .map(|h| h.id.as_str()),
        );
        drifted.sort_unstable();
        drifted.dedup();
    }
    html! {
        <div class="areas__foot" data-testid="areas-foot">
            { for alone.iter().filter(|(names, _)| !names.is_empty()).map(|(names, why)| html! {
                <p title={names.join(", ")}>{ format!("{} {} {why}.", listed(names), is(names.len())) }</p>
            }) }
            if !drifted.is_empty() {
                <p title={drifted.join(", ")} data-testid="areas-drift">{ format!("{} {} drifted. What this commit does not change there stays as it is until a repair.",
                    listed(&drifted), if drifted.len() == 1 { "has" } else { "have" }) }</p>
            }
            if !held.is_empty() {
                <p title={held.join(", ")}>{ format!("{} {} left alone: not applied at this revision.", listed(&held), is(held.len())) }</p>
            }
            if !areas.unplanned.is_empty() {
                <p title={areas.unplanned.join(", ")}>{ format!("No plan yet: {}.", listed(&areas.unplanned)) }</p>
            }
        </div>
    }
}
