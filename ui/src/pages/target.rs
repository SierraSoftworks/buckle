//! A target's page, by what kind of target it is: a host ([`super::host`]), a
//! cluster ([`super::cluster`]), or where Terraform units are planned and
//! applied, which is here: the agents that can, and how its units stand.

use std::collections::BTreeMap;

use buckle_api::{HostSummary, StackRunner, StackSummary, TargetKind};
use chrono::{DateTime, Utc};
use yew::prelude::*;
use yew_router::prelude::*;

use crate::api::{self, ApiError};
use crate::app::{Route, use_auth};
use crate::components::list::{open_row, stale};
use crate::components::ui::{StatusLine, facts_list};
use crate::components::{
    Empty, ErrorState, HostLink, Loading, PageHead, Panel, Refresh, RouteLink, StackButton,
    use_stack_actions, use_stack_changes,
};
use crate::hooks::{Fetch, use_changes, use_changes_that, use_fetch, use_live_value, use_now};
use crate::logic::format::{commit, count, relative, relative_opt, timestamp};
use crate::logic::live::apply_fleet;
use crate::logic::moves::{Shows, target_gone};
use crate::logic::stacks::StackAction;
use crate::logic::tone::slug;

#[derive(Properties, PartialEq)]
pub struct Props {
    pub id: String,
}

#[derive(Clone, Default, serde::Deserialize)]
struct Query {
    #[serde(default)]
    driver: String,
}

/// What a link to a Terraform target asks besides, since a host may have
/// enrolled by the same name.
pub fn of_terraform() -> Vec<(String, String)> {
    vec![("driver".to_owned(), "terraform".to_owned())]
}

#[function_component(TargetPage)]
pub fn target_page(props: &Props) -> Html {
    let id = props.id.clone();
    let query = use_location().and_then(|l| l.query::<Query>().ok());
    match query.is_some_and(|q| q.driver == "terraform") {
        true => html! { <Terraform key={format!("terraform/{id}")} id={id.clone()} /> },
        false => html! { <ById key={id.clone()} id={id.clone()} /> },
    }
}

#[function_component(ById)]
fn by_id(props: &Props) -> Html {
    let detail = use_fetch(props.id.clone(), |id| async move { api::host(&id).await });
    use_changes(&detail, Shows::Target(props.id.clone()));
    let id = props.id.clone();
    match (detail.value(), &detail.error) {
        // Only a host or a cluster has a record of its own. One that had is
        // gone.
        (_, Some(ApiError::NotFound(_))) => html! { <Terraform {id} /> },
        (Some(d), _) if d.summary.kind == TargetKind::Host => {
            html! { <super::host::HostPage {id} {detail} /> }
        }
        (Some(_), _) => html! { <super::cluster::ClusterPage {id} {detail} /> },
        (None, error) => pending(&id, error.as_ref(), &detail),
    }
}

fn pending<T: 'static>(id: &str, error: Option<&ApiError>, fetch: &Fetch<T>) -> Html {
    html! {
        <div class="page">
            <PageHead title={id.to_owned()} />
            { match error {
                Some(e) => html! { <ErrorState error={e.clone()} retry={fetch.reload.clone()} /> },
                None => html! { <Loading label="Loading the target…" /> },
            } }
        </div>
    }
}

type OnAsk = Callback<(StackSummary, StackAction)>;

#[function_component(Terraform)]
fn terraform(props: &Props) -> Html {
    let now = use_now(15);
    let auth = use_auth();
    let navigator = use_navigator();
    let data = use_fetch((), |_| api::stacks());
    use_stack_changes(&data);
    let fleet = use_fetch((), |_| api::fleet());
    use_changes_that(&fleet, target_gone);
    let fleet = use_live_value(&fleet, apply_fleet);
    let actions = use_stack_actions(data.reload.clone());
    let on_ask = auth.is_admin().then(|| actions.on_ask.clone());

    let Some(list) = data.value() else {
        return pending(&props.id, data.error.as_ref(), &data);
    };
    let Some(target) = list.runners.iter().find(|r| r.name == props.id) else {
        return html! {
            <div class="page">
                <PageHead title={props.id.clone()} />
                <Empty title="No such target" message="No host or cluster has enrolled by this name, and buckle.yaml declares no target by it." />
            </div>
        };
    };
    let hosts: BTreeMap<&str, &HostSummary> = fleet
        .iter()
        .flat_map(|f| &f.hosts)
        .map(|h| (h.id.as_str(), h))
        .collect();
    let mut units: Vec<&StackSummary> = list
        .stacks
        .iter()
        .filter(|s| s.info.runner == target.name)
        .collect();
    units.sort_by_key(|s| (s.standing.state, &s.name));
    html! {
        <div class="page page--wide" data-testid="terraform-target">
            <PageHead title={target.name.clone()}
                subtitle={html! {
                    <div class="rollout-meta">
                        <StatusLine of={target.standing.clone()} />
                        <span class="muted">{ "terraform target" }</span>
                    </div>
                }}
                actions={html! { <Refresh loading={data.loading} reload={data.reload.clone()} /> }} />
            { stale(&data) }
            <div class="grid grid--host">
                <Panel title="Details">{ details(target) }</Panel>
                <Panel title="Agents" subtitle="Those that its served_by selects; any that can takes the next run">
                    { agents(target, &hosts, now) }
                </Panel>
            </div>
            <Panel title="Units" id="units" subtitle={count(units.len(), "Terraform unit", "Terraform units")}>
                if units.is_empty() {
                    <Empty title="No units" message="A Terraform root module becomes a unit with a unit.yaml beside it, under terraform/NAME." />
                } else {
                    <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true attrs={yewi::attrs! { "data-testid" => "units" }}>
                        <thead><tr>
                            <th scope="col">{ "Unit" }</th>
                            <th scope="col">{ "Status" }</th>
                            <th scope="col">{ "Resources" }</th>
                            <th scope="col">{ "Applied" }</th>
                            <th scope="col">{ "Drift checked" }</th>
                            if on_ask.is_some() { <th scope="col"><span class="visually-hidden">{ "Actions" }</span></th> }
                        </tr></thead>
                        <tbody>{ for units.into_iter().map(|s| row(s, navigator.clone(), on_ask.as_ref(), now)) }</tbody>
                    </yewi::SimpleTable>
                }
            </Panel>
            { actions.dialog }
        </div>
    }
}

fn details(t: &StackRunner) -> Html {
    let mut rows = vec![
        (
            "Served by",
            html! { <code class="mono small">{ t.selector.clone() }</code> },
        ),
        (
            "At once",
            html! { <>
                { count(t.parallel as usize, "unit", "units") }
                if !t.applying.is_empty() { <span class="cell-sub">{ format!("now {}", t.applying.join(", ")) }</span> }
            </> },
        ),
    ];
    if !t.description.is_empty() {
        rows.insert(0, ("About", html! { { t.description.clone() } }));
    }
    facts_list(rows)
}

fn agents(t: &StackRunner, hosts: &BTreeMap<&str, &HostSummary>, now: DateTime<Utc>) -> Html {
    if t.hosts.is_empty() {
        return html! { <p class="text-warn">{ "No agent matches it, so its units wait." }</p> };
    }
    html! {
        <ul class="serving__list" data-testid="serving">
            { for t.hosts.iter().map(|h| html! {
                <li data-host={h.id.clone()}>
                    <HostLink id={h.id.clone()} host={hosts.get(h.id.as_str()).map(|h| (*h).clone())} {now} classes={classes!("mono")} />
                    { match (&h.problem, &h.opentofu) {
                        (Some(p), _) => html! { <span class="text-warn small">{ p.clone() }</span> },
                        (None, Some(v)) => html! { <span class="muted small">{ format!("OpenTofu {v}") }</span> },
                        (None, None) => html! {},
                    } }
                </li>
            }) }
        </ul>
    }
}

fn row(
    s: &StackSummary,
    navigator: Option<Navigator>,
    on_ask: Option<&OnAsk>,
    now: DateTime<Utc>,
) -> Html {
    let path = format!("terraform/{}", s.name);
    let to = Route::path(&path);
    html! {
        <tr key={path.clone()} data-unit={path.clone()} data-state={slug(s.standing.state)}
            class="yi-table__row yi-table__row--clickable" onclick={open_row(navigator, to.clone(), Vec::new())}>
            <td>
                <RouteLink {to} classes={classes!("mono", "strong")}>{ path }</RouteLink>
                if !s.info.description.is_empty() { <span class="cell-sub">{ s.info.description.clone() }</span> }
            </td>
            <td class="cell-state"><StatusLine of={s.standing.clone()} /></td>
            <td>{ s.resources.map_or("—".into(), |n| n.to_string()) }</td>
            <td class="nowrap">
                { match &s.applied_revision {
                    Some(r) => html! { <>
                        <span class="mono" title={r.clone()}>{ commit(r) }</span>
                        if let Some(at) = s.applied_at { <span class="cell-sub" title={timestamp(at)}>{ relative(at, now) }</span> }
                    </> },
                    None => html! { <span class="muted">{ "nothing yet" }</span> },
                } }
            </td>
            <td class="nowrap" title={s.drift_at.map(timestamp)}>{ relative_opt(s.drift_at, now) }</td>
            if let Some(on_ask) = on_ask {
                <td class="row-controls">
                    <StackButton stack={s.clone()} on_ask={on_ask.clone()} small=true testid={format!("actions-{}", s.name)} />
                </td>
            }
        </tr>
    }
}
