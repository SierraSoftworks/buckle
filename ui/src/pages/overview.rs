//! Overview (design §12): one bar of every host and workload by its state
//! now, the latest rollout's card with its decisions while it is live, the
//! whole fleet laid out on that rollout's stages, and the last five
//! revisions with their rollouts. What needs attention is the app bar's
//! bell.

use std::collections::BTreeMap;
use std::rc::Rc;

use buckle_api::{
    Fleet, HostSummary, Overview, PausedUnit, RevisionSummary, RolloutDetail, RolloutState, State,
    TargetKind,
};
use yew::prelude::*;

use crate::api;
use crate::app::{Route, use_auth};
use crate::components::revision::RolloutProgress;
use crate::components::{
    Commit, CommitCard, Empty, ErrorState, Loading, Meter, PageHead, Panel, Pill, Pipeline,
    Refresh, RevisionLog, RouteLink, Segment, use_revision_actions, use_stack_changes,
    use_unit_changes,
};
use crate::hooks::{Fetch, use_debounced, use_fetch, use_live_value, use_now, use_rollout_runs};
use crate::logic::fleet::{FleetStates, fleet_states};
use crate::logic::format::{commit, count, relative, timestamp};
use crate::logic::live::{apply_overview, overview_behind, rollout_refetch_at};
use crate::logic::pause::{listed, review_due, review_text};
use crate::logic::pipeline::layout;
use crate::logic::tone::{Tone, rollout_finished, tone_of};
use crate::pages::rollout::{
    controls, next_approval, phase_approvable, use_rollout_actions, wanting_approval,
};
use crate::store::use_live;

#[function_component(OverviewPage)]
pub fn overview() -> Html {
    let now = use_now(15);
    let auth = use_auth();
    let page = use_fetch((), |_| api::overview());
    let overview = use_live_value(&page, apply_overview);
    // What no event carries: asked for again once one says it changed.
    use_stack_changes(&page);
    use_unit_changes(&page);
    use_rollout_changes(&page);

    let rollout = overview.as_ref().and_then(|o| o.rollout.as_ref());
    let rollout_id = rollout.map(|d| d.summary.id.clone()).unwrap_or_default();
    let runs = use_rollout_runs(rollout_id.clone(), rollout_id.clone());
    let actions = {
        let (set, overview) = (page.set.clone(), overview.clone());
        use_rollout_actions(
            rollout_id,
            Callback::from(move |d: RolloutDetail| {
                if let Some(overview) = &overview {
                    set.emit(Overview {
                        rollout: Some(d),
                        ..overview.clone()
                    });
                }
            }),
        )
    };
    let revision_actions = use_revision_actions();

    let content = match (&overview, &page.error) {
        (None, Some(e)) => html! { <ErrorState error={e.clone()} retry={page.reload.clone()} /> },
        (None, None) => html! { <Loading label="Reading the fleet…" /> },
        (Some(o), _) => {
            let targets: BTreeMap<String, _> = (o.fleet.targets())
                .map(|h| (h.id.clone(), h.clone()))
                .collect();
            let mut rollouts = o.rollouts.clone();
            rollouts.extend(rollout.map(|d| d.summary.clone()));
            html! { <>
                { fleet_bar(&o.fleet) }
                <Panel title="Latest rollout" class="overview__rollout"
                    actions={rollout.filter(|_| auth.is_admin())
                        .map(|d| controls(d, approvable(d).as_deref(), &actions.open))
                        .unwrap_or_default()}>
                    { match rollout {
                        Some(d) => latest(d, &o.revisions, now),
                        None => html! { <Empty title="No rollouts yet"
                            message={o.fleet.stable_revision.as_ref().map(|r| format!("Every host converges to the stable revision {}.", commit(r)))} /> },
                    } }
                </Panel>
                <Panel title="Fleet" class="overview__fleet"
                    subtitle="Every host, workload and stack on the latest rollout's stages: its state in that rollout, with its current health and connection">
                    { match rollout {
                        Some(d) => html! { <Pipeline detail={d.clone()} fleet={Rc::new(o.fleet.clone())} {runs} whole_fleet=true legend=true {now} /> },
                        None => html! { <Empty title="No stages yet" message="The fleet is laid out on a rollout's stages once the first rollout starts." /> },
                    } }
                </Panel>
                { suspended(o.paused.clone(), &targets, now) }
                <Panel title="Rollouts" actions={html! { <yewi::Button size={yewi::Size::Small} variant={yewi::ButtonVariant::Subtle} href={yewi::NavTarget::route(Route::Rollouts)}>{ "All rollouts" }</yewi::Button> }}>
                    if o.revisions.is_empty() {
                        <Empty title="No revisions yet" message="The server has not seen a commit of the configuration repository." />
                    } else {
                        <RevisionLog revisions={o.revisions.clone()} rollouts={o.rollouts.clone()} {now}
                            open={revision_actions.open.clone()} limit={Some(5)} total={o.revisions_total} />
                    }
                </Panel>
                { rollout.map(|d| actions.dialog(d, &d.plans)).unwrap_or_default() }
                { revision_actions.dialog(&rollouts) }
            </> }
        }
    };

    html! {
        <div class="page page--wide">
            <PageHead title="Overview" subtitle={html! { "The fleet from each host's latest health report and agent liveness." }}
                actions={html! { <Refresh loading={page.loading} reload={page.reload.reform(|_| ())} /> }} />
            { content }
        </div>
    }
}

/// Fetches the overview again for the rollout it should show instead (at
/// once), or for what the events about the one it holds leave out (once
/// they settle: its phases and approvals, and the plans of a target that
/// planned again).
#[hook]
fn use_rollout_changes(page: &Fetch<Overview>) {
    let live = use_live();
    let overview = use_live_value(page, apply_overview);
    let instead = overview.as_ref().and_then(overview_behind);
    {
        let reload = page.reload.clone();
        use_effect_with(instead.map(str::to_owned), move |instead| {
            if instead.is_some() {
                reload.emit(());
            }
            || ()
        });
    }
    let wanted = page.data.as_deref().and_then(|(at, o)| {
        let d = o.rollout.as_ref()?;
        let known = d.plans.iter().map(|g| g.digest.as_str());
        rollout_refetch_at(&live.log, &d.summary.id, *at, *at, known)
    });
    let settled = use_debounced(wanted, 1_500);
    let reload = page.reload.clone();
    use_effect_with(settled, move |at| {
        if at.is_some() {
            reload.emit(());
        }
        || ()
    });
}

/// The modules and workloads suspended across the fleet, those due a
/// review first: each with why, by whom and since when, linked to where it
/// is resumed. Nothing while none is suspended.
fn suspended(
    units: Vec<PausedUnit>,
    targets: &BTreeMap<String, HostSummary>,
    now: chrono::DateTime<chrono::Utc>,
) -> Html {
    if units.is_empty() {
        return html! {};
    }
    let total = units.len();
    let due = units.iter().filter(|p| review_due(p, now)).count();
    let mut subtitle = format!(
        "{} left alone by rollouts, drift correction and actions until resumed",
        count(total, "module or workload", "modules and workloads")
    );
    if due > 0 {
        subtitle.push_str(&format!(" · {due} due a review"));
    }
    html! {
        <Panel title="Suspended" id="suspended" {subtitle}>
            <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true attrs={yewi::attrs! { "data-testid" => "suspended-units" }}>
                <thead><tr>
                    <th scope="col">{ "Unit" }</th>
                    <th scope="col">{ "On" }</th>
                    <th scope="col">{ "Why" }</th>
                    <th scope="col">{ "Since" }</th>
                    <th scope="col">{ "Review" }</th>
                </tr></thead>
                <tbody>
                    { for listed(units, now).into_iter().map(|p| {
                        let kind = targets.get(&p.target).map(|t| t.kind).unwrap_or_default();
                        let cluster = kind != TargetKind::Host;
                        html! {
                            <tr key={format!("{}/{}", p.target, p.unit)} data-unit={p.unit.clone()} data-host={p.target.clone()}
                                data-review={review_due(&p, now).then_some("due")}>
                                <td>
                                    if cluster {
                                        <RouteLink to={Route::Workload { name: p.unit.clone() }} query={vec![("cluster".to_owned(), p.target.clone())]}
                                            classes={classes!("mono", "strong")}>{ p.unit.clone() }</RouteLink>
                                        <span class="cell-sub muted">{ "workload" }</span>
                                    } else {
                                        <RouteLink to={Route::Host { id: p.target.clone() }} classes={classes!("mono", "strong")}>{ p.unit.clone() }</RouteLink>
                                        <span class="cell-sub muted">{ "module" }</span>
                                    }
                                </td>
                                <td>
                                    <RouteLink to={Route::target(&p.target, kind)} classes="mono">{ p.target.clone() }</RouteLink>
                                </td>
                                <td>{ p.note.clone() }</td>
                                <td class="nowrap">
                                    <span title={timestamp(p.at)}>{ relative(p.at, now) }</span>
                                    <span class="cell-sub muted">{ format!("by {}", p.by) }</span>
                                </td>
                                <td class="nowrap">
                                    { match review_text(&p, now) {
                                        Some(text) if review_due(&p, now) => html! { <Pill state={State::NeedsYou} label={text} /> },
                                        Some(text) => html! { <span class="muted">{ text }</span> },
                                        None => html! { <span class="muted">{ "—" }</span> },
                                    } }
                                </td>
                            </tr>
                        }
                    }) }
                </tbody>
            </yewi::SimpleTable>
        </Panel>
    }
}

/// The phase an approval from the latest rollout's controls is for: the one
/// the rollout page's plans panel would approve, once the phases before it
/// have finished and it has plans to bind.
fn approvable(d: &RolloutDetail) -> Option<String> {
    if rollout_finished(d.summary.state) {
        return None;
    }
    let pipeline = layout(d);
    next_approval(&wanting_approval(&pipeline))
        .filter(|p| phase_approvable(d, p, &d.plans))
        .map(|p| p.name.clone())
}

/// The latest rollout's card: its commit (which opens it) with how the
/// rollout is going, the same card as on Rollouts.
fn latest(
    d: &RolloutDetail,
    revisions: &[RevisionSummary],
    now: chrono::DateTime<chrono::Utc>,
) -> Html {
    let mut s = d.summary.clone();
    s.changes = s.changes.or_else(|| {
        d.fleet
            .as_ref()
            .filter(|f| !f.hosts.is_empty())
            .map(|f| f.changes())
    });
    html! { <>
        <CommitCard commit={Commit::of_rollout(&s, revisions)} rollout={s.clone()} body=true boxed=true {now}>
            <RolloutProgress rollout={s.clone()} {now} />
        </CommitCard>
        if let Some(reason) = &s.pause_reason {
            <yewi::Banner class="note" tone={if s.state == RolloutState::Paused { yewi::Tone::Warn } else { yewi::Tone::Neutral }}>
                <strong>{ if s.state == RolloutState::Paused { "Paused: " } else { "Stopped: " } }</strong>{ reason.clone() }
            </yewi::Banner>
        }
    </> }
}

/// The fleet at a glance: one bar of every host and workload by its state
/// now, with the unusual states named beside the counts. Each part links to
/// the hosts (or clusters) in that state.
fn fleet_bar(f: &Fleet) -> Html {
    let s = fleet_states(&f.hosts, &f.clusters);
    let parts = parts(&s);
    let segments: Vec<Segment> = parts
        .iter()
        .map(|(n, tone, label, _)| Segment::new(*n, *tone, label))
        .collect();
    // Deploying is workloads only: those are on the Workloads page.
    let to = |show: &str| {
        if show.is_empty() {
            Route::Workloads
        } else {
            Route::Hosts
        }
    };
    let link = |show: &str| match show {
        "" => Vec::new(),
        s => vec![("show".to_string(), s.to_string())],
    };
    html! {
        <section class="fleet-bar" aria-label="Fleet health" data-testid="fleet-bar">
            <div class="fleet-bar__head">
                <RouteLink to={Route::Hosts} classes="fleet-bar__total">{ count(s.hosts, "host", "hosts") }</RouteLink>
                if s.workloads > 0 {
                    <RouteLink to={Route::Workloads} classes="fleet-bar__total">{ count(s.workloads, "workload", "workloads") }</RouteLink>
                }
                <span class="fleet-bar__legend">
                    { for parts.iter().filter(|(n, ..)| *n > 0).map(|(n, state, label, show)| html! {
                        <RouteLink to={to(show)} query={link(show)}
                            classes={classes!("fleet-bar__part", tone_of(*state).class())} data_state={*label}>
                            { format!("{n} {label}") }
                        </RouteLink>
                    }) }
                    if s.drifted > 0 {
                        <RouteLink to={Route::Hosts} query={link("drifted")}
                            classes={classes!("fleet-bar__part", "fleet-bar__part--aside", Tone::Warn.class())} data_state="drifted"
                            title="Drift is not a state of its own: these hosts are also counted above">
                            { format!("{} drifted", s.drifted) }
                        </RouteLink>
                    }
                </span>
            </div>
            <Meter {segments} total={s.total()} rest="other" class="fleet-bar__meter" />
        </section>
    }
}

/// The bar's parts in order: each count, its tone, its name and the hosts
/// filter it links to.
fn parts(s: &FleetStates) -> [(usize, State, &'static str, &'static str); 7] {
    [
        (s.healthy, State::Ok, "healthy", "healthy"),
        (s.deploying, State::Working, "deploying", ""),
        (s.held, State::NeedsYou, "held", "held"),
        (s.failing, State::Failed, "failing", "failing"),
        (s.offline, State::Waiting, "offline", "offline"),
        (s.unknown, State::Waiting, "no reading", "unknown"),
        (s.pending, State::NeedsYou, "awaiting approval", "pending"),
    ]
}
