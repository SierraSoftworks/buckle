//! The card that the pages of hosts and clusters share: the units there, each
//! row with how it stands now and what a run did to it, and opened, its
//! checks, that run's steps and its resources. A unit's own page shows the
//! same row for each target that it is on.

use buckle_api::{
    ActionInfo, DriftItem, HostCheck, HostDetail, ModuleReport, ModuleState, RemovalReport,
    RepairScope, ResourceSummary, RunReport, RunSummary, State, Status, TargetKind,
};
use yew::prelude::*;

use super::host::check_row;
use crate::api;
use crate::app::Route;
use crate::components::RouteLink;
use crate::components::blueprint::resource_steps;
use crate::components::changes::Took;
use crate::components::drift::drift_items;
use crate::components::revision::RevisionAsk;
use crate::components::run_report::{health_bar, module_steps, removal_steps, run_summary};
use crate::components::ui::StatusLine;
use crate::components::{
    ActionsButton, Button, Changes, Empty, ErrorBlock, ErrorState, Kind, Loading, Panel, Pill,
    suspended_pill,
};
use crate::hooks::{RunSource, use_fetch, use_now, use_run_report};
use crate::logic::actions::of_module;
use crate::logic::blueprint::blueprint;
use crate::logic::clusters::{WorkloadRow, WorkloadState, standing_of, unit_rows};
use crate::logic::format::{commit, count, millis, relative, timestamp};
use crate::logic::pause::{PauseAsk, attribution, offer, review_text};
use crate::logic::run::{
    elapsed_ms, expanded_by_default, follow_run_list, module_label, module_slug, module_tally,
    resource_module, run_finished, run_label,
};
use crate::logic::units::path_on;
use crate::store::use_live;

#[derive(Properties, PartialEq)]
pub(super) struct UnitsProps {
    pub detail: HostDetail,
    /// Set where the operator may run the units' actions.
    pub on_action: Option<Callback<ActionInfo>>,
    /// Set where the operator may check one unit for drift, which the click
    /// names.
    #[prop_or_default]
    pub on_check_drift: Option<Callback<String>>,
    /// Set where the operator may suspend a unit, and resume one.
    #[prop_or_default]
    pub on_pause: Option<Callback<PauseAsk>>,
    /// Set where the operator may have a drifted unit repaired.
    #[prop_or_default]
    pub on_repair: Option<Callback<RevisionAsk>>,
    /// Whether the target can take a new pause: it is active and its agent
    /// (a cluster's steward) is connected.
    #[prop_or_default]
    pub reachable: bool,
    /// The newest run heard of (a run may have started since the detail).
    pub newest: Option<String>,
    /// The run the reader picked; `None` follows the newest.
    pub picked: Option<String>,
    pub on_pick: Callback<Option<String>>,
}

/// The units on a target: how each stands now, what the run shown did to it
/// and its resources at a glance. A row opens (rendered only once opened) to
/// its checks, that run's steps and its resources, a cluster's jobs linked
/// into its UI.
#[function_component(UnitsPanel)]
pub(super) fn units_panel(props: &UnitsProps) -> Html {
    let d = &props.detail;
    let cluster = of_cluster(d);
    let shown = props.picked.clone().or_else(|| props.newest.clone());
    let older = props.picked.is_some() && props.picked != props.newest;
    let feed = use_run_report(
        shown.clone().map(|run| RunSource::Host {
            host: d.summary.id.clone(),
            run,
        }),
        d.latest_run.clone(),
    );
    let run = feed.report.as_ref();
    let live = run.is_some_and(|r| !run_finished(r.state));
    let now = use_now(if live { 1 } else { 30 });
    // What the reader opened or closed; the rest follows the defaults (a
    // problem, drift or the module being applied opens), reset with each run shown.
    let overrides = use_state_eq(Vec::<(String, bool)>::new);
    {
        let overrides = overrides.clone();
        use_effect_with(shown.clone(), move |_| {
            overrides.set(Vec::new());
            || ()
        });
    }
    let mut rows = unit_rows(d, run.filter(|_| !cluster).or(d.latest_run.as_ref()));
    // What wants a look first; the rest keep their order, also while a run
    // goes through them.
    rows.sort_by_key(|r| {
        let state = standing_of(d, &r.name).map(|s| s.state);
        state.filter(|s| *s <= State::NeedsYou).unwrap_or(State::Ok)
    });
    let total = rows.len().max(d.unit_count as usize);
    let failing = rows
        .iter()
        .filter(|r| r.state == WorkloadState::Failing)
        .count();
    let deploying = rows
        .iter()
        .filter(|r| r.state == WorkloadState::Deploying)
        .count();
    let mut subtitle = format!(
        "What Buckle manages on this {}, how it reads and what {} did: {}",
        if cluster { "target" } else { "host" },
        if older {
            "the run shown"
        } else {
            "the latest run"
        },
        count(total, "unit", "units")
    );
    if failing > 0 {
        subtitle.push_str(&format!(" · {failing} failing"));
    }
    if deploying > 0 {
        subtitle.push_str(&format!(" · {deploying} applying"));
    }
    let head = match (&shown, run, &feed.error) {
        (None, _, _) => html! {},
        (Some(_), Some(r), _) => html! {
            <div class="run units__run" data-run={r.id.clone()} data-state={run_label(r.state).replace(' ', "-")}>
                { run_summary(r, now, "units") }
                <ErrorBlock error={r.error.clone()} context={AttrValue::from("The run")} />
            </div>
        },
        (Some(_), None, Some(e)) => {
            html! { <ErrorState error={e.clone()} retry={feed.reload.clone()} /> }
        }
        (Some(_), None, None) => html! { <Loading label="Loading the run…" /> },
    };
    let back = older.then(|| {
        let on_pick = props.on_pick.clone();
        html! { <Button small=true kind={Kind::Subtle} onclick={Callback::from(move |_| on_pick.emit(None))}>{ "Show the newest" }</Button> }
    });
    let picker = html! {
        <RunPicker host={d.summary.id.clone()} shown={shown.clone()} newest={props.newest.clone()} on_pick={props.on_pick.clone()} />
    };
    let removals: Vec<&RemovalReport> =
        run.map(|r| r.removals.iter().collect()).unwrap_or_default();
    let body = if rows.is_empty() {
        let message = if cluster {
            "The newest revision has none for it. A unit of its driver, such as nomad/NAME/unit.yaml, comes here where its `when` matches this cluster."
        } else {
            "Units appear once a revision has been applied."
        };
        html! { <Empty title="No units" {message} /> }
    } else {
        html! {
            <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true class="table--units" attrs={yewi::attrs! { "data-testid" => "units" }}>
                    <thead><tr>
                        <th scope="col">{ "Unit" }</th>
                        <th scope="col">{ "Status" }</th>
                        <th scope="col">{ if older { "This run" } else { "Latest run" } }</th>
                        <th scope="col">{ "Resources" }</th>
                        <th scope="col">{ "Applied" }</th>
                        <th scope="col"><span class="visually-hidden">{ "Details" }</span></th>
                    </tr></thead>
                    <tbody>
                        { for rows.iter().map(|r| {
                            let module = run.and_then(|x| x.modules.iter().find(|m| m.name == r.name));
                            let is_open = overrides
                                .iter()
                                .find(|(n, _)| *n == r.name)
                                .map(|(_, o)| *o)
                                .unwrap_or_else(|| {
                                    r.state == WorkloadState::Failing
                                        || module.is_some_and(expanded_by_default)
                                        || d.drift.iter().any(|x| x.module == r.name)
                                });
                            let toggle = {
                                let (overrides, name) = (overrides.clone(), r.name.clone());
                                Callback::from(move |e: MouseEvent| {
                                    let own = e
                                        .target_dyn_into::<web_sys::Element>()
                                        .and_then(|t| t.closest("a").ok().flatten())
                                        .is_some();
                                    if !own {
                                        let mut next: Vec<(String, bool)> =
                                            (*overrides).iter().filter(|(n, _)| *n != name).cloned().collect();
                                        next.push((name.clone(), !is_open));
                                        overrides.set(next);
                                    }
                                })
                            };
                            let gone: Vec<&RemovalReport> = removals
                                .iter()
                                .copied()
                                .filter(|x| resource_module(&x.resource) == Some(r.name.as_str()))
                                .collect();
                            html! { <>
                                { unit_row(d, r, false, module, run, is_open, toggle, now, live,
                                    row_actions(d, r, props.on_action.as_ref(), props.on_check_drift.as_ref().map(|c| { let n = r.name.clone(); c.reform(move |_| n.clone()) }),
                                        props.on_pause.as_ref().map(|p| (p, props.reachable)), props.on_repair.as_ref(), format!("actions-{}", r.name))) }
                                if is_open {
                                    <tr class="yi-table__detail" key={format!("{}-detail", r.name)} data-detail-of={r.name.clone()}>
                                        <td colspan="6">
                                            { unit_detail(d, r, false, module, &gone, run, now, live) }
                                        </td>
                                    </tr>
                                }
                            </> }
                        }) }
                    </tbody>
            </yewi::SimpleTable>
        }
    };
    let rest = (total > rows.len()).then(|| {
        html! {
            <p class="list-more" data-testid="all-units">
                <span class="muted small">{ format!("The {} most pressing of {total}", rows.len()) }</span>
                <RouteLink to={Route::Units} query={vec![("target".to_owned(), d.summary.id.clone())]}>{ "All of its units" }</RouteLink>
            </p>
        }
    });
    html! {
        <Panel title="Units" id="units"
            {subtitle} actions={html! { <>{ back.unwrap_or_default() }{ picker }</> }}>
            { head }
            { body }
            { rest.unwrap_or_default() }
        </Panel>
    }
}

#[derive(Properties, PartialEq)]
pub(super) struct PlacementProps {
    /// The target, with what it says of the unit.
    pub detail: HostDetail,
    /// The unit's name.
    pub unit: String,
    /// Set where the operator may run the unit's actions there.
    pub on_action: Option<Callback<ActionInfo>>,
    /// Set where the operator may check the placement for drift.
    #[prop_or_default]
    pub on_check_drift: Option<Callback<()>>,
    /// Set where the operator may suspend the placement, and resume it.
    #[prop_or_default]
    pub on_pause: Option<Callback<PauseAsk>>,
    /// Set where the operator may have a drifted unit repaired.
    #[prop_or_default]
    pub on_repair: Option<Callback<RevisionAsk>>,
    /// Whether the target can take a new pause.
    #[prop_or_default]
    pub reachable: bool,
    /// Opened at first (the target the page was opened for).
    #[prop_or_default]
    pub focus: bool,
}

/// A row's split button: repairing it where it drifted, its module's actions where the operator may run
/// them, then checking it for drift, then suspending or resuming it, each
/// where offered; nothing when none is. A suspended unit keeps only Resume:
/// everything else leaves it alone.
fn row_actions(
    d: &HostDetail,
    r: &WorkloadRow,
    on_action: Option<&Callback<ActionInfo>>,
    on_check_drift: Option<Callback<()>>,
    on_pause: Option<(&Callback<PauseAsk>, bool)>,
    on_repair: Option<&Callback<RevisionAsk>>,
    testid: String,
) -> Option<Html> {
    let drifted = r.paused.is_none() && d.drift.iter().any(|x| x.module == r.name);
    let on_repair = on_repair.filter(|_| drifted).map(|ask| {
        let scope = RepairScope {
            target: Some(d.summary.id.clone()),
            units: vec![path_on(&d.summary, &r.name)],
        };
        ask.reform(move |()| RevisionAsk::Repair(scope.clone()))
    });
    let workload = of_cluster(d);
    let pause = on_pause.and_then(|(ask, reachable)| {
        let offer = offer(r.paused.is_some(), reachable)?;
        let asked = PauseAsk {
            target: d.summary.id.clone(),
            unit: r.name.clone(),
            workload,
            paused: r.paused.clone(),
        };
        Some((offer, workload, ask.reform(move |_| asked.clone())))
    });
    let (on_action, on_check_drift) = match r.paused {
        Some(_) => (None, None),
        None => (on_action, on_check_drift),
    };
    if on_action.is_none() && on_check_drift.is_none() && pause.is_none() && on_repair.is_none() {
        return None;
    }
    let actions = on_action
        .map(|_| of_module(&d.actions, &r.name))
        .unwrap_or_default();
    let on_run = on_action.cloned().unwrap_or_default();
    Some(html! {
        <ActionsButton {actions} {on_run} {on_repair} {on_check_drift} {pause} {testid} />
    })
}

/// A unit on one target as a row of its page: the target's own row for it, on
/// the target's newest run, opening to the same checks, steps and resources.
#[function_component(PlacementRow)]
pub(super) fn placement_row(props: &PlacementProps) -> Html {
    let d = &props.detail;
    let feed = use_run_report(
        d.latest_run.as_ref().map(|r| RunSource::Host {
            host: d.summary.id.clone(),
            run: r.id.clone(),
        }),
        d.latest_run.clone(),
    );
    let run = feed.report.as_ref();
    let live = run.is_some_and(|r| !run_finished(r.state));
    let now = use_now(if live { 1 } else { 30 });
    let opened = use_state_eq(|| None::<bool>);
    let Some(r) = unit_rows(d, d.latest_run.as_ref())
        .into_iter()
        .find(|r| r.name == props.unit)
    else {
        return html! {};
    };
    let module = run.and_then(|x| x.modules.iter().find(|m| m.name == r.name));
    let is_open = (*opened).unwrap_or_else(|| {
        props.focus
            || r.state == WorkloadState::Failing
            || module.is_some_and(expanded_by_default)
            || d.drift.iter().any(|x| x.module == r.name)
    });
    let toggle = {
        let opened = opened.clone();
        Callback::from(move |e: MouseEvent| {
            let own = e
                .target_dyn_into::<web_sys::Element>()
                .and_then(|t| t.closest("a").ok().flatten())
                .is_some();
            if !own {
                opened.set(Some(!is_open));
            }
        })
    };
    let gone: Vec<&RemovalReport> = run
        .map(|x| {
            x.removals
                .iter()
                .filter(|x| resource_module(&x.resource) == Some(r.name.as_str()))
                .collect()
        })
        .unwrap_or_default();
    let actions = row_actions(
        d,
        &r,
        props.on_action.as_ref(),
        props.on_check_drift.clone(),
        props.on_pause.as_ref().map(|p| (p, props.reachable)),
        props.on_repair.as_ref(),
        format!("actions-{}-{}", d.summary.id, r.name),
    );
    html! { <>
        { unit_row(d, &r, true, module, run, is_open, toggle, now, live, actions) }
        if is_open {
            <tr class="yi-table__detail" key={format!("{}-detail", d.summary.id)} data-detail-of={r.name.clone()} data-host={d.summary.id.clone()}>
                <td colspan="6">{ unit_detail(d, &r, true, module, &gone, run, now, live) }</td>
            </tr>
        }
    </> }
}

/// An opened unit: what differs there (a target's page has that in a panel
/// of its own, so on a unit's page, `placement`, alone), its checks with their history, what the run shown
/// did to it, and the resources Buckle manages for it.
#[allow(clippy::too_many_arguments)]
fn unit_detail(
    d: &HostDetail,
    r: &WorkloadRow,
    placement: bool,
    module: Option<&ModuleReport>,
    removals: &[&RemovalReport],
    run: Option<&RunReport>,
    now: chrono::DateTime<chrono::Utc>,
    live: bool,
) -> Html {
    let checks: Vec<&HostCheck> = d
        .health_checks
        .iter()
        .filter(|c| c.module == r.name)
        .collect();
    let resources: Vec<ResourceSummary> = d
        .resources
        .iter()
        .filter(|x| x.module == r.name)
        .cloned()
        .collect();
    let drift: Vec<DriftItem> = d
        .drift
        .iter()
        .filter(|x| x.module == r.name)
        .cloned()
        .collect();
    html! {
        <div class="unit-detail" data-testid="unit-detail">
            if placement && !drift.is_empty() {
                <section aria-label={format!("Drift of {}", r.name)} data-testid="unit-drift">
                    <h4 class="subhead">{ "Changed outside Buckle" }</h4>
                    { drift_items(&drift, now) }
                </section>
            }
            <section aria-label={format!("Health of {}", r.name)}>
                <h4 class="subhead">{ "Health" }</h4>
                if checks.is_empty() {
                    <p class="muted small">{ if of_plugin(d) {
                        "Its driver has not said how it is yet."
                    } else if of_cluster(d) {
                        "No checks read yet: its jobs are checked during rollouts and whenever the cluster's health is read."
                    } else {
                        "It declares no health checks, or none has been read yet."
                    } }</p>
                } else {
                    <ul class="checks">{ for checks.into_iter().map(|c| check_row(c, now)) }</ul>
                }
            </section>
            <section aria-label={format!("{} in the run", r.name)}>
                <h4 class="subhead">
                    { "In the run" }
                    if let Some(m) = module {
                        { " " }<Pill state={State::from(m.state)} label={module_label(m.state)} />
                    }
                </h4>
                { match (module, removals.is_empty()) {
                    (Some(m), _) => module_steps(m, now, live),
                    (None, false) => html! {},
                    (None, true) => html! { <p class="muted small">{ if run.is_some() { "Not part of this run." } else { "No run yet." } }</p> },
                } }
                if !removals.is_empty() {
                    <h5 class="run-module__sub">{ "Removed" }</h5>
                    { removal_steps(removals, now, live) }
                }
            </section>
            <section aria-label={format!("Resources of {}", r.name)}>
                // A plugin says what it changes, and not what it leaves alone.
                <h4 class="subhead">{ if of_plugin(d) { "Changed last" } else { "Blueprint" } }<span class="muted">{ format!(" · {}", count(resources.len(), "resource", "resources")) }</span></h4>
                if resources.is_empty() {
                    <p class="muted small">{ "Nothing applied yet." }</p>
                } else {
                    { resource_steps(&resources, &drift, run, d.summary.cluster.as_ref().map(|c| &c.spec), now) }
                }
            </section>
        </div>
    }
}

/// Whether the driver of target `d` is one that a plugin brought.
fn of_plugin(d: &HostDetail) -> bool {
    let cluster = d.summary.cluster.as_ref();
    cluster.is_some_and(|c| matches!(c.spec.kind, buckle_api::ClusterKind::Outside(_)))
}

fn of_cluster(d: &HostDetail) -> bool {
    d.summary.kind != TargetKind::Host
}

/// How a unit stands on a target: as the server says it, but for what the
/// page knows sooner (that a run is at it now) or can say more of (who
/// suspended it).
fn standing(d: &HostDetail, r: &WorkloadRow, now: chrono::DateTime<chrono::Utc>) -> Html {
    let said = match (r.state, &r.paused) {
        (WorkloadState::Suspended, Some(p)) => return suspended_pill(p, now),
        (WorkloadState::Deploying, _) => None,
        _ => standing_of(d, &r.name),
    };
    let of = said.unwrap_or_else(|| {
        let message = match (r.state, &r.reason) {
            (WorkloadState::Failing, Some(reason)) => reason,
            (WorkloadState::Deploying, _) => "Being applied",
            (WorkloadState::NotApplied, _) => "Not applied yet",
            (WorkloadState::Running, _) => "Applied",
            (WorkloadState::Failing, _) => "A check fails",
            (WorkloadState::Suspended, _) => "Suspended",
        };
        Status::new(r.state.into(), message)
    });
    html! { <StatusLine {of} /> }
}

#[allow(clippy::too_many_arguments)]
fn unit_row(
    d: &HostDetail,
    r: &WorkloadRow,
    placement: bool,
    module: Option<&ModuleReport>,
    run: Option<&RunReport>,
    open: bool,
    toggle: Callback<MouseEvent>,
    now: chrono::DateTime<chrono::Utc>,
    live: bool,
    actions: Option<Html>,
) -> Html {
    let path = path_on(&d.summary, &r.name);
    html! {
        <tr key={r.name.clone()} class={classes!("yi-table__row", "yi-table__row--clickable", open.then_some("yi-table__row--expanded"))}
            id={placement.then(|| format!("on-{}", d.summary.id))} data-host={placement.then(|| d.summary.id.clone())}
            data-unit={path.clone()}
            data-state={r.state.label().replace(' ', "-")} onclick={toggle.clone()}>
            <td>
                if placement {
                    <RouteLink to={Route::target(&d.summary.id)} classes={classes!("mono", "strong")}>{ d.summary.id.clone() }</RouteLink>
                    if of_cluster(d) {
                        <span class="cell-sub">{ match d.summary.cluster_status.as_ref().and_then(|s| s.steward.as_ref()) {
                            Some(agent) => format!("served by {agent}"),
                            None => "no agent serves it".to_owned(),
                        } }</span>
                    }
                } else {
                    <RouteLink to={Route::path(&path)} query={vec![("target".to_owned(), d.summary.id.clone())]}
                        classes={classes!("mono", "strong")}>{ path.clone() }</RouteLink>
                }
                if !placement && !r.description.is_empty() { <span class="cell-sub">{ r.description.clone() }</span> }
                if !placement && !r.needs.is_empty() { <span class="cell-sub">{ format!("needs {}", r.needs.join(", ")) }</span> }
            </td>
            <td class="cell-state">
                { standing(d, r, now) }
                if let Some(p) = &r.paused {
                    <span class="cell-sub" data-testid="suspended-note">{ p.note.clone() }</span>
                    <span class="cell-sub muted">
                        { attribution(p, now) }
                        if let Some(review) = review_text(p, now) { { format!(" · {review}") } }
                    </span>
                } else if r.checks.1 > 0 && r.state != WorkloadState::Failing {
                    <span class="cell-sub muted" data-testid="unit-checks">{ format!("{} of {} passing", r.checks.0, count(r.checks.1, "check", "checks")) }</span>
                }
            </td>
            <td data-testid="unit-run" data-run-state={module.map(|m| module_slug(m.state))}>
                // Even lines: its state and how long, what it changed and how
                // it read meanwhile, then any deploy progress.
                <div class="run-cell">
                    { match module {
                        Some(m) => {
                            let running = live && m.state == ModuleState::Running;
                            html! { <>
                                <div class="run-cell__line">
                                    <Pill state={State::from(m.state)} label={module_label(m.state)} />
                                    if let Some(took) = elapsed_ms(m.duration_ms, m.started_at, m.finished_at, now, running).map(millis) {
                                        <Took label={took} {running} />
                                    }
                                </div>
                                <div class="run-cell__line">
                                    <Changes tally={module_tally(m)} />
                                    { health_bar(m, run.and_then(|x| x.started_at)) }
                                </div>
                            </> }
                        }
                        None => html! { <span class="muted">{ "—" }</span> },
                    } }
                    if let Some(p) = &r.progress {
                        <span class="run-cell__progress mono" data-testid="unit-progress">{ p.clone() }</span>
                    }
                </div>
            </td>
            <td>{ resources_cell(d, &r.name, run) }</td>
            <td class="nowrap">
                { match &r.applied {
                    Some((at, rev)) => html! { <>
                        <span title={timestamp(*at)}>{ relative(*at, now) }</span>
                        <span class="cell-sub mono" title={rev.clone()}>{ commit(rev) }</span>
                    </> },
                    None => html! { <span class="muted">{ "—" }</span> },
                } }
            </td>
            <td class="row-controls">
                // Its actions are its own, not the row's toggle.
                <span class="row-controls__actions" onclick={Callback::from(|e: MouseEvent| e.stop_propagation())}>
                    { actions.unwrap_or_default() }
                </span>
                <yewi::IconButton icon={yewi::icons::CHEVRON_RIGHT} class="row-toggle" size={yewi::Size::Small}
                    variant={yewi::ButtonVariant::Subtle} on_click={toggle} label={format!("Details of {}", r.name)}
                    attrs={yewi::attrs! { "aria-expanded" => open.to_string(), "title" => if open { "Hide details" } else { "Show health, run and resources" } }} />
            </td>
        </tr>
    }
}

/// A unit's resources at a glance: how many, how many removal
/// cleans up, and their worst state where it wants a look.
fn resources_cell(d: &HostDetail, module: &str, run: Option<&RunReport>) -> Html {
    if of_plugin(d) {
        return html! { <span class="muted" title="What its driver manages, only the driver knows.">{ "—" }</span> };
    }
    let own: Vec<ResourceSummary> = d
        .resources
        .iter()
        .filter(|x| x.module == module)
        .cloned()
        .collect();
    let drift: Vec<DriftItem> = d
        .drift
        .iter()
        .filter(|x| x.module == module)
        .cloned()
        .collect();
    let Some(m) = blueprint(&own, &drift, run)
        .into_iter()
        .find(|m| m.name == module)
    else {
        return html! { <span class="muted">{ "—" }</span> };
    };
    let state = m.state();
    html! { <>
        { count(m.resources.len(), "resource", "resources") }
        if state.is_problem() {
            { " " }<Pill state={state.state()} label={state.label()} />
        }
        <span class="cell-sub muted" title="Deleted if the revision drops them">{ format!("{} tagged for cleanup", m.cleanup()) }</span>
    </> }
}

#[derive(Properties, PartialEq)]
struct PickerProps {
    host: String,
    shown: Option<String>,
    newest: Option<String>,
    on_pick: Callback<Option<String>>,
}

/// Which run the card shows: the target's runs, newest first, their states
/// kept current and the list fetched again when a run it lacks starts.
#[function_component(RunPicker)]
fn run_picker(props: &PickerProps) -> Html {
    let now = use_now(30);
    let shown = &props.shown;
    let list = use_fetch(
        props.host.clone(),
        |id| async move { api::host_runs(&id).await },
    );
    let store = use_live();
    let mut runs: Vec<RunSummary> = list.value().cloned().unwrap_or_default();
    let unlisted = follow_run_list(
        &mut runs,
        &props.host,
        list.data.as_ref().map(|d| d.0),
        &store.log,
    );
    // Fetched again once per update about a run it lacks: a fetch that
    // fails is tried again on the next such update, not in a loop.
    let tried = use_mut_ref(|| 0u64);
    {
        let (reload, tried) = (list.reload.clone(), tried.clone());
        use_effect_with((unlisted, list.loading), move |(unlisted, loading)| {
            if let Some(seq) = *unlisted
                && !*loading
                && seq > *tried.borrow()
            {
                *tried.borrow_mut() = seq;
                reload.emit(());
            }
            || ()
        });
    }
    runs.retain(|r| !r.id.is_empty());
    let list_error = list.error.as_ref().map(|e| {
        let reload = list.reload.clone();
        html! {
            <span class="run-picker__error" role="alert" title={e.to_string()}>
                { if runs.is_empty() { "The runs could not be listed." } else { "The list of runs may be out of date." } }
                <Button small=true kind={Kind::Subtle} onclick={Callback::from(move |_| reload.emit(()))}>{ "Try again" }</Button>
            </span>
        }
    });
    let on_change = {
        let (on_pick, newest) = (props.on_pick.clone(), props.newest.clone());
        Callback::from(move |run: String| {
            on_pick.emit((Some(&run) != newest.as_ref()).then_some(run));
        })
    };
    let picker = (!runs.is_empty()).then(|| {
        let listed = shown
            .as_ref()
            .is_some_and(|s| runs.iter().any(|r| &r.id == s));
        let unlisted = shown
            .clone()
            .filter(|_| !listed)
            .map(|s| (AttrValue::from(s), AttrValue::from("newest")));
        // A run started on the host itself is never the newest the card
        // follows: that stays the fleet's latest apply.
        let newest_at = runs.iter().position(|r| r.local.is_none());
        let options = unlisted
            .into_iter()
            .chain(runs.iter().enumerate().map(|(i, r)| {
                let state = r
                    .state
                    .map(run_label)
                    .map(str::to_string)
                    .unwrap_or_else(|| r.outcome.replace('_', " "));
                let label = format!(
                    "{}{} · {state} · {}{}",
                    if Some(i) == newest_at {
                        "newest · "
                    } else {
                        ""
                    },
                    relative(r.started_at, now),
                    commit(&r.revision),
                    match &r.local {
                        Some(user) => format!(" · local, by {user}"),
                        None => String::new(),
                    }
                );
                (AttrValue::from(r.id.clone()), AttrValue::from(label))
            }))
            .collect::<std::rc::Rc<[_]>>();
        html! {
            <label class="run-picker">
                <span class="muted small">{ "Run" }</span>
                <yewi::NativeSelect label="Run to show" size={yewi::Size::Small} fit=true {options}
                    value={shown.clone().unwrap_or_default()} {on_change} />
            </label>
        }
    });
    html! { <>{ list_error.unwrap_or_default() }{ picker.unwrap_or_default() }</> }
}
