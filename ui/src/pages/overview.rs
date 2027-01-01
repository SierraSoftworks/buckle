//! Overview: a bar of every target and one of every unit by its state
//! now, the latest rollout's card with its decisions while it is live, the
//! whole fleet laid out on that rollout's stages, and the last five
//! revisions with their rollouts. What needs attention is the app bar's
//! bell.

use std::collections::BTreeMap;
use std::rc::Rc;

use buckle_api::{
    HostSummary, Overview, PausedUnit, RevisionSummary, RolloutDetail, RolloutState, State,
};
use yew::prelude::*;

use crate::api;
use crate::app::{Route, use_auth};
use crate::components::revision::RolloutProgress;
use crate::components::ui::state_icon;
use crate::components::{
    Commit, CommitCard, Empty, ErrorState, Loading, Meter, PageHead, Panel, Pill, Pipeline,
    Refresh, RevisionLog, RouteLink, Segment, use_revision_actions,
};
use crate::hooks::{
    Fetch, use_changes_that, use_debounced, use_fetch, use_live_value, use_now, use_rollout_runs,
};
use crate::logic::format::{commit, count, relative, timestamp};
use crate::logic::live::{apply_overview, overview_behind, rollout_refetch_at};
use crate::logic::moves::{apply_moves, overview_reloads};
use crate::logic::pause::{changes_units, listed, review_due, review_text};
use crate::logic::pipeline::layout;
use crate::logic::tone::{rollout_finished, slug};
use crate::logic::units::path_on;
use crate::pages::rollout::{
    controls, next_approval, phase_approvable, use_rollout_actions, wanting_approval,
};
use crate::store::use_live;

#[function_component(OverviewPage)]
pub fn overview() -> Html {
    let now = use_now(15);
    let auth = use_auth();
    let page = use_fetch((), |_| api::overview());
    let mut overview = use_live_value(&page, apply_overview);
    // What no event carries: the totals, which the server tells as they
    // change, and the rest, asked for again once something says it changed.
    for changes in use_live().moves.since(page.moved.0) {
        overview.iter_mut().for_each(|o| apply_moves(o, changes));
    }
    use_changes_that(&page, overview_reloads);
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
                { fleet_bar(o) }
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
                    subtitle="Every host and unit on the latest rollout's stages: its state in that rollout, with its current health and connection">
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
    // Something was suspended, or resumed.
    let suspended = page.data.as_deref().and_then(|(at, _)| {
        let after = live.log.numbered_since(*at)?;
        after
            .filter(|(_, e)| changes_units(e))
            .map(|(s, _)| s)
            .last()
    });
    let wanted = wanted.max(suspended);
    let settled = use_debounced(wanted, 1_500);
    let reload = page.reload.clone();
    use_effect_with(settled, move |at| {
        if at.is_some() {
            reload.emit(());
        }
        || ()
    });
}

/// The units suspended across the fleet, those due a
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
        "{} left alone by rollouts, repairs and actions until resumed",
        count(total, "unit", "units")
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
                        let path = targets.get(&p.target).map_or_else(|| format!("host/{}", p.unit), |t| path_on(t, &p.unit));
                        html! {
                            <tr key={format!("{}/{}", p.target, p.unit)} data-unit={p.unit.clone()} data-host={p.target.clone()}
                                data-review={review_due(&p, now).then_some("due")}>
                                <td>
                                    <RouteLink to={Route::path(&path)} query={vec![("target".to_owned(), p.target.clone())]}
                                        classes={classes!("mono", "strong")}>{ path.clone() }</RouteLink>
                                </td>
                                <td>
                                    <RouteLink to={Route::target(&p.target)} classes="mono">{ p.target.clone() }</RouteLink>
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
                if s.state == RolloutState::Paused {
                    { s.standing.message.clone() }
                } else {
                    <strong>{ "Stopped: " }</strong>{ reason.clone() }
                }
            </yewi::Banner>
        }
    </> }
}

/// The states in the order the bar has them: as it should be first.
const BAR: [State; 6] = [
    State::Ok,
    State::Working,
    State::NeedsYou,
    State::Failed,
    State::Waiting,
    State::Off,
];

/// The fleet at a glance: its targets and its units, a row each, by their
/// state now. Each part links to the list of those in that state.
fn fleet_bar(o: &Overview) -> Html {
    let rows = [
        (Route::Targets, &o.targets, "target", "targets"),
        (Route::Units, &o.units, "unit", "units"),
    ];
    html! {
        <section class="fleet-bar" aria-label="Fleet health" data-testid="fleet-bar">
            { for rows.into_iter().map(|(to, counts, one, many)| {
                let of = |state| counts.iter().filter(|c| c.state == state).map(|c| c.count as usize).sum::<usize>();
                let parts: Vec<(usize, State)> = BAR.iter().map(|s| (of(*s), *s)).filter(|(n, _)| *n > 0).collect();
                let total = parts.iter().map(|(n, _)| n).sum::<usize>();
                let segments: Vec<Segment> = parts.iter().map(|(n, state)| Segment::new(*n, *state, state.label())).collect();
                html! {
                    <div class="fleet-bar__row" data-of={many}>
                        <div class="fleet-bar__head">
                            <RouteLink to={to.clone()} classes="fleet-bar__total">{ count(total, one, many) }</RouteLink>
                            <span class="fleet-bar__legend">
                                { for parts.iter().map(|(n, state)| html! {
                                    <RouteLink to={to.clone()} query={vec![("show".to_owned(), slug(*state).to_string())]}
                                        title={format!("{}: {}", state.label(), count(*n, one, many))}
                                        classes="fleet-bar__part" data_state={slug(*state)}>
                                        { state_icon(*state) }{ format!("{n} {}", state.label()) }
                                    </RouteLink>
                                }) }
                            </span>
                        </div>
                        <Meter {segments} {total} rest="other" class="fleet-bar__meter" />
                    </div>
                }
            }) }
        </section>
    }
}
