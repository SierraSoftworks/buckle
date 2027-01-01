//! A unit's page, the same for every driver: how it stands and what can be
//! done about it, what it needs and what needs it, and a row for each target
//! that it is on, opening to its checks there, what the newest run did to it
//! and its resources. `?target=` opens and scrolls to that target's row. A
//! Terraform unit has state and outputs to show instead of targets
//! ([`super::terraform`]).

use std::cell::Cell;
use std::rc::Rc;

use buckle_api::{
    ActionInfo, HostDetail, HostStatus, HostSummary, PlacementList, PlacementState, RepairScope,
    State, UnitDetail,
};
use yew::prelude::*;
use yew_router::prelude::*;

use super::terraform::TerraformPage;
use super::units_card::PlacementRow;
use crate::api::{self, ApiError};
use crate::app::{Route, use_auth};
use crate::components::list::{show_more, stale};
use crate::components::revision::RevisionAsk;
use crate::components::ui::{StatusLine, facts_list};
use crate::components::{
    Empty, ErrorState, Loading, MenuItem, PageHead, Panel, Refresh, RouteLink, UnitActions,
    UnitLocks, need, use_actions, use_drift_check, use_revision_actions, use_unit_pause,
    use_unit_rollout,
};
use crate::hooks::{Listed, pages_of, use_changes, use_fetch, use_live_value, use_more};
use crate::logic::format::{commit, count, rollout_label};
use crate::logic::live::apply_fleet;
use crate::logic::moves::Shows;
use crate::logic::pause::PauseAsk;
use crate::logic::units::{name_of, reachable};

/// How many targets a unit can be on for the page to ask each of them at
/// once what the unit looks like there; more are asked as they are opened.
const EAGER: usize = 12;

#[derive(Properties, PartialEq)]
pub struct Props {
    pub driver: String,
    pub name: String,
}

#[function_component(UnitPage)]
pub fn unit_page(props: &Props) -> Html {
    match props.driver.as_str() {
        "terraform" => html! { <TerraformPage name={props.name.clone()} /> },
        _ => {
            let path = format!("{}/{}", props.driver, props.name);
            html! { <UnitView key={path.clone()} path={path.clone()} /> }
        }
    }
}

#[derive(Clone, Default, PartialEq, serde::Deserialize)]
struct Query {
    #[serde(default)]
    target: Option<String>,
}

#[derive(Properties, PartialEq)]
struct ViewProps {
    path: String,
}

impl Listed for PlacementList {
    fn next(&self) -> Option<&str> {
        self.next.as_deref()
    }

    fn extend(&mut self, page: Self) {
        let new = page.items.into_iter();
        let new: Vec<_> = new
            .filter(|p| !self.items.iter().any(|held| held.target == p.target))
            .collect();
        self.items.extend(new);
        self.next = page.next;
    }
}

/// The first `pages` pages of where the unit at `path` is, and the target
/// that the page was opened for, however far down the list that is.
async fn placements(
    path: String,
    focus: Option<String>,
    pages: usize,
) -> Result<PlacementList, ApiError> {
    let page = |after: Option<String>| {
        let path = path.clone();
        async move { api::placements(&path, "", after.as_deref()).await }
    };
    let mut all: PlacementList = pages_of(pages, page).await?;
    if let Some(target) = focus
        && all.next.is_some()
        && !all.items.iter().any(|p| p.target == target)
    {
        let found = api::placements(&path, &target, None).await?;
        all.items.extend(found.items);
    }
    Ok(all)
}

#[function_component(UnitView)]
fn unit_view(props: &ViewProps) -> Html {
    let auth = use_auth();
    let focus = use_location()
        .and_then(|l| l.query::<Query>().ok())
        .and_then(|q| q.target);
    let data = use_fetch(props.path.clone(), |path| async move {
        let (driver, name) = path.split_once('/').unwrap_or((&path, ""));
        api::unit(driver, name).await
    });
    use_changes(&data, Shows::Unit(props.path.clone()));
    let pages = use_memo((), |_| Rc::new(Cell::new(1)));
    let on = {
        let pages = pages.clone();
        let asked = (props.path.clone(), focus.clone());
        use_fetch(asked, move |(path, focus)| {
            placements(path, focus, pages.get())
        })
    };
    use_changes(&on, Shows::Unit(props.path.clone()));
    let more = {
        let path = props.path.clone();
        use_more(&on, (*pages).clone(), move |after| {
            let path = path.clone();
            async move { api::placements(&path, "", after.as_deref()).await }
        })
    };
    let navigator = use_navigator();
    let fleet = use_fetch((), |_| api::fleet());
    let fleet = use_live_value(&fleet, apply_fleet);
    let reload = {
        let (unit, on) = (data.reload.clone(), on.reload.clone());
        Callback::from(move |()| {
            unit.emit(());
            on.emit(());
        })
    };
    let rollouts = use_unit_rollout();
    let repairs = use_revision_actions();
    let check_drift = use_drift_check(reload.clone());

    // Also once it is gone for good while the page is open.
    let missing = matches!(&data.error, Some(ApiError::NotFound(_)));
    let Some(u) = data.value().filter(|_| !missing) else {
        return html! {
            <div class="page">
                <PageHead title={props.path.clone()} />
                { match &data.error {
                    Some(_) if missing => html! {
                        <Empty title="No such unit" message="The repository has no unit at this path, and it is on no target." />
                    },
                    Some(e) => html! { <ErrorState error={e.clone()} retry={data.reload.clone()} /> },
                    None => html! { <Loading label="Loading the unit…" /> },
                } }
            </div>
        };
    };
    let targets: Rc<Vec<HostSummary>> = Rc::new(
        fleet
            .as_ref()
            .map(|f| f.hosts.iter().chain(&f.clusters).cloned().collect())
            .unwrap_or_default(),
    );
    let hosts: Rc<Vec<HostSummary>> = Rc::new(fleet.map(|f| f.hosts).unwrap_or_default());
    let placed: &[PlacementState] = on.value().map(|l| l.items.as_slice()).unwrap_or_default();
    // Where it can be looked at now.
    let checkable: Vec<String> = placed
        .iter()
        .filter(|p| p.applied_at.is_some())
        .filter(|p| {
            let target = targets.iter().find(|t| t.id == p.target);
            target.is_some_and(|t| reachable(t, &hosts))
        })
        .map(|p| p.target.clone())
        .collect();
    let on_check_drift = (!checkable.is_empty()).then(|| {
        let (check, name) = (check_drift.clone(), name_of(&u.unit).to_owned());
        Callback::from(move |()| check.emit((checkable.clone(), Some(name.clone()))))
    });
    let repair = (u.drifted > 0).then(|| {
        let (ask, unit) = (repairs.open.clone(), u.unit.clone());
        let onclick = Callback::from(move |_: MouseEvent| {
            ask.emit(RevisionAsk::Repair(RepairScope {
                target: None,
                units: vec![unit.clone()],
            }));
        });
        MenuItem::new("Repair…", onclick)
            .title("Plan what puts it back to the revision that it runs, wherever it drifted")
    });
    // It failed in a rollout: what can be done about that is there.
    let failed = u
        .rollout
        .clone()
        .filter(|_| u.standing.state == State::Failed);
    let to_rollout = failed.map(|id| {
        let onclick = Callback::from(move |_: MouseEvent| {
            if let Some(n) = &navigator {
                n.push(&Route::rollout(&id));
            }
        });
        MenuItem::new("Open the rollout", onclick).title("See what failed there, and retry it")
    });

    html! {
        <div class="page page--wide" data-testid="unit-page">
            <PageHead title={u.unit.clone()}
                subtitle={html! {
                    <div class="rollout-meta">
                        <StatusLine of={u.standing.clone()} />
                        <span class="muted">
                            { on_text(u) }
                            if let Some(id) = &u.rollout {
                                { ", in " }<RouteLink to={Route::rollout(id)}>{ format!("rollout {}", rollout_label(id)) }</RouteLink>
                            }
                        </span>
                    </div>
                }}
                actions={html! { <>
                    <Refresh loading={data.loading} reload={reload.clone()} />
                    if auth.is_admin() {
                        <UnitActions unit={u.unit.clone()} actions={u.actions.clone()} first={to_rollout.into_iter().chain(repair).collect::<Vec<_>>()}
                            on_action={rollouts.on_action.clone()} {on_check_drift} testid="unit-actions" />
                    }
                </> }} />
            { stale(&data) }
            if !u.declared {
                <p class="muted page__note" data-testid="not-declared">{ "The newest revision no longer has it. It stays where it is until a rollout removes it." }</p>
            }
            <UnitLocks unit={u.unit.clone()} locks={u.locks.clone()} admin={auth.is_admin()} on_done={reload.clone()} />
            <Panel title="Details">{ details(u) }</Panel>
            { match (on.value(), &on.error) {
                (None, Some(e)) => html! { <ErrorState error={e.clone()} retry={on.reload.clone()} /> },
                (None, None) => html! { <Loading label="Loading where it is…" /> },
                (Some(l), _) if l.items.is_empty() => html! {
                    <Panel title="Targets">
                        <Empty title="On no target" message="No target matches its `when`, or no rollout has put it on one yet." />
                    </Panel>
                },
                (Some(l), _) => html! {
                    <Placements unit={u.unit.clone()} total={u.targets} items={l.items.clone()} {focus}
                        admin={auth.is_admin()} {hosts} {reload}
                        on_repair={auth.is_admin().then(|| repairs.open.clone())}
                        more={show_more(&more, l.items.len(), u.targets as usize)} stale={stale(&on)} />
                },
            } }
            { rollouts.dialog }
            { repairs.dialog(&[]) }
        </div>
    }
}

fn on_text(u: &UnitDetail) -> String {
    let n = u.targets as usize;
    match u.unit.starts_with("host/") {
        true => format!("on {}", count(n, "host", "hosts")),
        false => format!("on {}", count(n, "target", "targets")),
    }
}

/// Links and words in a row, or what to say when there are none.
fn chips(items: Vec<Html>, none: &str) -> Html {
    if items.is_empty() {
        return html! { <span class="muted">{ none.to_owned() }</span> };
    }
    html! { <span class="chips">{ for items }</span> }
}

fn details(u: &UnitDetail) -> Html {
    let mut rows = Vec::new();
    if !u.description.is_empty() {
        rows.push(("About", html! { { u.description.clone() } }));
    }
    rows.push((
        "Needs",
        chips(u.needs.iter().map(|n| need(n)).collect(), "nothing"),
    ));
    let everything = u.needed_by_targets.iter().map(|t| {
        html! { <span>{ "everything on " }<RouteLink to={Route::target(t)} classes="mono">{ t.clone() }</RouteLink></span> }
    });
    rows.push((
        "Needed by",
        chips(
            u.needed_by
                .iter()
                .map(|n| need(n))
                .chain(everything)
                .collect(),
            "nothing",
        ),
    ));
    if !u.manages.is_empty() {
        rows.push((
            "Manages",
            html! { <span class="mono">{ u.manages.join(", ") }</span> },
        ));
    }
    if let Some(removal) = &u.removal {
        rows.push(("If removed", html! { { removal.clone() } }));
    }
    facts_list(rows)
}

#[derive(Properties, PartialEq)]
struct PlacementsProps {
    unit: String,
    /// On how many targets it is, of which `items` may be the first.
    total: u32,
    items: Vec<PlacementState>,
    focus: Option<String>,
    admin: bool,
    hosts: Rc<Vec<HostSummary>>,
    reload: Callback<()>,
    on_repair: Option<Callback<RevisionAsk>>,
    /// What to show under the list, and over it.
    more: Html,
    stale: Html,
}

/// A row for each target that the unit is on.
#[function_component(Placements)]
fn placements_card(props: &PlacementsProps) -> Html {
    // How often something was asked of a target here: each asks again what
    // it has of the unit.
    let asked = use_state(|| 0u32);
    let actions = {
        let (reload, asked) = (props.reload.clone(), asked.clone());
        use_actions(Callback::from(move |_| {
            asked.set(*asked + 1);
            reload.emit(());
        }))
    };
    let check_drift = use_drift_check(props.reload.clone());
    let unit_pause = use_unit_pause(props.reload.clone());
    // The worst first, as the list of units has them.
    let mut items: Vec<&PlacementState> = props.items.iter().collect();
    items.sort_by(|a, b| (a.standing.state, &a.target).cmp(&(b.standing.state, &b.target)));
    let eager = items.len() <= EAGER;
    html! {
        <Panel title="Targets" id="placements"
            subtitle={format!("How it stands on {}{}", count(props.total as usize, "target", "targets"),
                if eager { ", and what the latest run there did" } else { ": open one for its latest run and resources" })}>
            { props.stale.clone() }
            <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true
                class={classes!("table--units", (!eager).then_some("table--brief"))} attrs={yewi::attrs! { "data-testid" => "placements" }}>
                <thead><tr>
                    <th scope="col">{ "Target" }</th>
                    <th scope="col">{ "Status" }</th>
                    <th scope="col">{ "Latest run" }</th>
                    <th scope="col">{ "Resources" }</th>
                    <th scope="col">{ "Applied" }</th>
                    <th scope="col"><span class="visually-hidden">{ "Details" }</span></th>
                </tr></thead>
                <tbody>
                    { for items.iter().map(|p| html! {
                        <Placement key={p.target.clone()} placement={(*p).clone()} {eager}
                            focus={items.len() == 1 || props.focus.as_deref() == Some(p.target.as_str())}
                            scroll={props.focus.as_deref() == Some(p.target.as_str())}
                            asked={*asked} admin={props.admin} hosts={props.hosts.clone()}
                            on_action={actions.on_action.clone()} check_drift={check_drift.clone()}
                            on_pause={unit_pause.on_ask.clone()} on_repair={props.on_repair.clone()} />
                    }) }
                </tbody>
            </yewi::SimpleTable>
            { props.more.clone() }
            { actions.dialog }
            { unit_pause.dialog }
        </Panel>
    }
}

#[derive(Properties, PartialEq)]
struct PlacementProps {
    placement: PlacementState,
    /// Ask its target for all there is of it, and not only once opened.
    eager: bool,
    /// Opened at first.
    focus: bool,
    /// Brought into view: the page was opened for it.
    scroll: bool,
    asked: u32,
    admin: bool,
    hosts: Rc<Vec<HostSummary>>,
    on_action: Callback<(String, ActionInfo)>,
    check_drift: Callback<(Vec<String>, Option<String>)>,
    on_pause: Callback<PauseAsk>,
    on_repair: Option<Callback<RevisionAsk>>,
}

/// One target's row: what the list says of it, until the target has said
/// more.
#[function_component(Placement)]
fn placement(props: &PlacementProps) -> Html {
    let p = &props.placement;
    let opened = use_state_eq(|| false);
    let wanted = props.eager || props.focus || *opened;
    // Asked again with each change of how it stands.
    let detail = use_fetch(
        (p.clone(), wanted, props.asked),
        |(p, wanted, _)| async move {
            match wanted {
                true => api::target_unit(&p.target, name_of(&p.unit))
                    .await
                    .map(Some),
                false => Ok(None),
            }
        },
    );
    {
        let (loaded, id) = (detail.value().is_some(), format!("on-{}", p.target));
        use_effect_with(loaded && props.scroll, move |now| {
            let row = crate::util::window()
                .document()
                .and_then(|d| d.get_element_by_id(&id));
            if let (true, Some(row)) = (*now, row) {
                row.scroll_into_view();
            }
        });
    }
    if let Some(Some(d)) = detail.value() {
        return loaded(props, d, *opened);
    }
    let onclick = {
        let opened = opened.clone();
        Callback::from(move |_: MouseEvent| opened.set(true))
    };
    html! {
        <tr id={format!("on-{}", p.target)} data-host={p.target.clone()} data-unit={p.unit.clone()}
            class="yi-table__row yi-table__row--clickable" {onclick}>
            <td><RouteLink to={Route::target(&p.target)} classes={classes!("mono", "strong")}>{ p.target.clone() }</RouteLink></td>
            <td class="cell-state">
                <StatusLine of={p.standing.clone()} />
                if let Some(e) = &detail.error { <span class="cell-sub text-warn">{ e.to_string() }</span> }
            </td>
            <td class="muted">{ if wanted && detail.loading { "Loading…" } else { "—" } }</td>
            <td class="muted">{ "—" }</td>
            <td>
                if p.applied_at.is_some() { <span class="mono" title={p.revision.clone()}>{ commit(&p.revision) }</span> }
                else { <span class="muted">{ "—" }</span> }
            </td>
            <td class="row-controls">
                <yewi::IconButton icon={yewi::icons::CHEVRON_RIGHT} class="row-toggle" size={yewi::Size::Small}
                    variant={yewi::ButtonVariant::Subtle} label={format!("Details on {}", p.target)}
                    attrs={yewi::attrs! { "aria-expanded" => "false", "title" => "Show health, run and resources" }} />
            </td>
        </tr>
    }
}

fn loaded(props: &PlacementProps, d: &HostDetail, opened: bool) -> Html {
    let (id, name) = (
        d.summary.id.clone(),
        name_of(&props.placement.unit).to_owned(),
    );
    // The list follows the events; the detail is as old as its last change.
    let now = props.hosts.iter().find(|h| h.id == id);
    let now = now.unwrap_or(&d.summary);
    let here = reachable(now, &props.hosts);
    let can_act = props.admin && now.status == HostStatus::Active && here;
    let on_action = can_act.then(|| {
        let id = id.clone();
        props.on_action.reform(move |a| (id.clone(), a))
    });
    let on_check_drift = (props.admin && here && d.summary.applied_revision.is_some()).then(|| {
        let (id, name) = (id.clone(), name.clone());
        props
            .check_drift
            .reform(move |()| (vec![id.clone()], Some(name.clone())))
    });
    html! {
        <PlacementRow detail={d.clone()} unit={name} {on_action} {on_check_drift}
            on_pause={props.admin.then(|| props.on_pause.clone())} reachable={can_act}
            on_repair={props.on_repair.clone()}
            focus={props.focus || opened} />
    }
}
