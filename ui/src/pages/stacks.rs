//! Terraform stacks: each on one line with the one thing to know about it
//! (awaiting approval, locked, drifted, …), what it manages, when it last
//! applied and was last compared with what exists; then the runners that
//! plan and apply them.

use std::collections::BTreeMap;

use buckle_api::{HostSummary, StackList, StackRunner, StackSummary};
use serde::{Deserialize, Serialize};
use yew::prelude::*;
use yew_router::prelude::*;

use crate::api;
use crate::app::{Route, use_auth};
use crate::components::{
    Empty, ErrorState, HostLink, Loading, PageHead, Panel, Pill, Refresh, RouteLink, Segmented,
    StackButton, use_stack_actions, use_stack_changes,
};
use crate::hooks::{use_fetch, use_live_value, use_now};
use crate::logic::format::{commit, count, relative, relative_opt, rollout_label, timestamp};
use crate::logic::live::apply_fleet;
use crate::logic::stacks::{StackAction, search_matches, standing};

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Query {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    q: String,
    /// `attention`: only the stacks that need a look.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    show: String,
}

type OnAsk = Callback<(StackSummary, StackAction)>;

#[function_component(Stacks)]
pub fn stacks() -> Html {
    let now = use_now(15);
    let auth = use_auth();
    let navigator = use_navigator();
    let query: Query = use_location()
        .and_then(|l| l.query::<Query>().ok())
        .unwrap_or_default();
    let data = use_fetch((), |_| api::stacks());
    use_stack_changes(&data);
    let fleet = use_fetch((), |_| api::fleet());
    let fleet = use_live_value(&fleet, apply_fleet);
    let actions = use_stack_actions(data.reload.clone());
    let on_ask = auth.is_admin().then(|| actions.on_ask.clone());

    let on_show = {
        let (navigator, q) = (navigator.clone(), query.clone());
        Callback::from(move |v: AttrValue| {
            let show = match v.as_str() {
                "all" => String::new(),
                v => v.to_owned(),
            };
            if let Some(n) = &navigator {
                let _ = n.replace_with_query(&Route::Stacks, &Query { show, ..q.clone() });
            }
        })
    };
    let on_open = Callback::from(move |(e, name): (MouseEvent, String)| {
        let own = e
            .target_dyn_into::<web_sys::Element>()
            .and_then(|t| t.closest("a, button").ok().flatten())
            .is_some();
        if let (false, Some(n)) = (own, &navigator) {
            n.push(&Route::Stack { name });
        }
    });

    let body = match (data.value(), &data.error) {
        (None, Some(e)) => {
            html! { <ErrorState error={e.clone()} retry={data.reload.clone()} /> }
        }
        (None, None) => html! { <Loading label="Loading stacks…" /> },
        (Some(list), _) if list.stacks.is_empty() => html! {
            <Empty title="No stacks"
                message="A Terraform root module becomes a stack with a stack.yaml beside it, under stacks/NAME." />
        },
        (Some(list), _) => {
            let rows: Vec<&StackSummary> = list
                .stacks
                .iter()
                .filter(|s| search_matches(s, &query.q))
                .filter(|s| query.show != "attention" || standing(s).attention())
                .collect();
            html! { <>
                <div class="toolbar">
                    <Segmented label="Stacks shown" testid="stacks-view"
                        value={if query.show == "attention" { "attention" } else { "all" }}
                        options={vec![("all".into(), "All".into()), ("attention".into(), "Needs attention".into())]}
                        on_change={on_show} />
                </div>
                if rows.is_empty() {
                    <Empty title="No stacks match" message="Clear the search or show all." />
                } else {
                    <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true attrs={yewi::attrs! { "data-testid" => "stacks-table" }}>
                        <thead><tr>
                            <th scope="col">{ "Stack" }</th>
                            <th scope="col">{ "Status" }</th>
                            <th scope="col">{ "Resources" }</th>
                            <th scope="col">{ "Applied" }</th>
                            <th scope="col">{ "Drift checked" }</th>
                            if on_ask.is_some() { <th scope="col"><span class="visually-hidden">{ "Actions" }</span></th> }
                        </tr></thead>
                        <tbody>{ for rows.into_iter().map(|s| row(s, &on_open, on_ask.as_ref(), now)) }</tbody>
                    </yewi::SimpleTable>
                }
            </> }
        }
    };
    let runners = data.value().filter(|l| !l.runners.is_empty()).map(|l| {
        let hosts: BTreeMap<&str, &HostSummary> = fleet
            .iter()
            .flat_map(|f| &f.hosts)
            .map(|h| (h.id.as_str(), h))
            .collect();
        html! {
            <Panel title="Runners" subtitle="The agents that plan and apply stacks">
                <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true attrs={yewi::attrs! { "data-testid" => "runners-table" }}>
                    <thead><tr>
                        <th scope="col">{ "Runner" }</th>
                        <th scope="col">{ "Hosts" }</th>
                        <th scope="col">{ "Applying" }</th>
                        <th scope="col">{ "Chosen from" }</th>
                    </tr></thead>
                    <tbody>{ for l.runners.iter().map(|r| runner_row(r, &hosts, now)) }</tbody>
                </yewi::SimpleTable>
            </Panel>
        }
    });

    html! {
        <div class="page page--wide">
            <PageHead title="Stacks"
                subtitle={html! { { data.value().filter(|l| !l.stacks.is_empty()).map(tally).unwrap_or_else(|| "The Terraform that Buckle plans and applies.".into()) } }}
                actions={html! { <Refresh loading={data.loading} reload={data.reload.clone()} /> }} />
            <Panel>{ body }</Panel>
            { runners.unwrap_or_default() }
            { actions.dialog }
        </div>
    }
}

/// `5 stacks · 43 resources`.
fn tally(list: &StackList) -> String {
    let resources: u32 = list.stacks.iter().filter_map(|s| s.resources).sum();
    format!(
        "{} · {}",
        count(list.stacks.len(), "stack", "stacks"),
        count(resources as usize, "resource", "resources")
    )
}

/// The rollout a stack is in, as a link.
pub fn rollout_link(s: &StackSummary) -> Html {
    let Some(r) = &s.rollout else {
        return html! {};
    };
    html! { <>
        { "in " }
        <RouteLink to={Route::rollout(&r.id)}>{ format!("rollout {}", rollout_label(&r.id)) }</RouteLink>
    </> }
}

fn row(
    s: &StackSummary,
    on_open: &Callback<(MouseEvent, String)>,
    on_ask: Option<&OnAsk>,
    now: chrono::DateTime<chrono::Utc>,
) -> Html {
    let onclick = {
        let (on_open, name) = (on_open.clone(), s.name.clone());
        Callback::from(move |e: MouseEvent| on_open.emit((e, name.clone())))
    };
    let st = standing(s);
    html! {
        <tr data-stack={s.name.clone()} data-state={st.label.replace(' ', "-")} class="yi-table__row yi-table__row--clickable" {onclick}>
            <td class="stack-name">
                <RouteLink to={Route::Stack { name: s.name.clone() }} classes={classes!("mono", "strong")}>{ s.name.clone() }</RouteLink>
                if !s.info.description.is_empty() { <span class="cell-sub">{ s.info.description.clone() }</span> }
            </td>
            <td>
                { match st.tone {
                    Some(tone) => html! { <Pill {tone} label={st.label.clone()} /> },
                    None => html! { <span class="muted">{ st.label.clone() }</span> },
                } }
                if let Some(d) = &st.detail { <span class="cell-sub">{ d.clone() }</span> }
                if s.rollout.is_some() { <span class="cell-sub">{ rollout_link(s) }</span> }
            </td>
            <td>{ s.resources.map(|n| n.to_string()).unwrap_or_else(|| "—".into()) }</td>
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
                    <StackButton stack={s.clone()} on_ask={on_ask.clone()} small=true testid={format!("stack-actions-{}", s.name)} />
                </td>
            }
        </tr>
    }
}

fn runner_row(
    r: &StackRunner,
    hosts: &BTreeMap<&str, &HostSummary>,
    now: chrono::DateTime<chrono::Utc>,
) -> Html {
    html! {
        <tr data-runner={r.name.clone()}>
            <td>
                <span class="mono strong">{ r.name.clone() }</span>
                if !r.description.is_empty() { <span class="cell-sub">{ r.description.clone() }</span> }
            </td>
            <td>
                if r.hosts.is_empty() { <span class="text-warn">{ "none: its stacks wait" }</span> }
                { for r.hosts.iter().map(|h| html! {
                    <div>
                        <HostLink id={h.id.clone()} host={hosts.get(h.id.as_str()).map(|h| (*h).clone())} {now} classes={classes!("mono")} />
                        { match (&h.problem, &h.opentofu) {
                            (Some(p), _) => html! { <span class="text-warn small">{ format!(" {p}") }</span> },
                            (None, Some(v)) => html! { <span class="muted small">{ format!(" OpenTofu {v}") }</span> },
                            (None, None) => html! {},
                        } }
                    </div>
                }) }
            </td>
            <td>
                { format!("{} of {}", r.applying.len(), r.parallel) }
                if !r.applying.is_empty() { <span class="cell-sub mono">{ r.applying.join(", ") }</span> }
            </td>
            <td><code class="mono small">{ r.selector.clone() }</code></td>
        </tr>
    }
}
