//! Targets: everywhere that units go, whichever driver puts them there: each
//! on one line with the agent that serves it and how it stands. Registrations
//! come first, so that they are approved rather than forgotten. Beside them,
//! the plugins: the processes that offer the drivers, and who they are.
//! Admins add agents ([`super::add_agent`]) and clusters, run a host unit's
//! action on many hosts, and upgrade every agent behind the server's version.

use buckle_api::{
    Connection, Fleet, HostStatus, HostSummary, Plugin, StackRunner, State, Status, UpgradeState,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use yew::prelude::*;
use yew_router::prelude::*;
use yewi::{Banner, attrs};

use crate::api;
use crate::app::{Route, use_auth};
use crate::components::list::{named_state, open_row, show_more, stale, state_tabs};
use crate::components::ui::{Badge, StatusLine};
use crate::components::{
    Button, Confirm, Empty, ErrorState, HostLink, Kind, Loading, MenuItem, PageHead, Panel,
    Refresh, RouteLink, RunAction, Segmented, SplitButton, icons, use_host_approval,
    use_stack_changes, use_toast,
};
use crate::hooks::{More, use_changes, use_changes_that, use_fetch, use_live_value, use_now};
use crate::logic::fleet::{agents_behind, expected_version, same_version};
use crate::logic::format::{commit, count, relative, relative_opt, timestamp};
use crate::logic::live::apply_fleet;
use crate::logic::moves::{Shows, target_gone};
use crate::logic::tone::slug;
use crate::pages::target::of_terraform;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Query {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    q: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    driver: String,
    /// A state, by its slug.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    show: String,
    /// `plugins`: those in place of the targets.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    view: String,
    /// The Add an agent ticket Tailscale returned with.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    join: String,
}

/// How many rows are drawn at a time: the browser takes seconds for those of
/// a thousand hosts.
const PAGE: usize = 100;

#[derive(Clone, Copy, PartialEq)]
enum Open {
    AddAgent,
    AddCluster,
    Run,
    UpgradeAll,
}

/// A target, as its row says it.
struct Target<'a> {
    id: &'a str,
    driver: &'a str,
    served: String,
    standing: &'a Status,
    /// A host's or a cluster's own record.
    summary: Option<&'a HostSummary>,
}

impl<'a> Target<'a> {
    fn of_host(h: &'a HostSummary) -> Self {
        Self {
            id: &h.id,
            driver: "host",
            served: "served by its own agent".into(),
            standing: &h.standing,
            summary: Some(h),
        }
    }

    fn of_cluster(c: &'a HostSummary) -> Self {
        let status = c.cluster_status.as_ref();
        let mut served = match status.and_then(|s| s.steward.as_ref()) {
            Some(agent) => format!("served by {agent}"),
            None => "no agent serves it".into(),
        };
        let machines = status.map(|s| s.machines.as_slice()).unwrap_or_default();
        let known = machines.iter().filter(|m| m.host.is_some()).count();
        if known < machines.len() {
            served.push_str(&format!(
                ", {known} of its {} in Buckle",
                count(machines.len(), "machine", "machines")
            ));
        }
        Self {
            id: &c.id,
            driver: c
                .cluster
                .as_ref()
                .map_or("cluster", |i| i.spec.kind.as_str()),
            served,
            standing: &c.standing,
            summary: Some(c),
        }
    }

    fn of_runner(r: &'a StackRunner) -> Self {
        let able = r.hosts.iter().filter(|h| h.problem.is_none());
        let able: Vec<&str> = able.map(|h| h.id.as_str()).collect();
        Self {
            id: &r.name,
            driver: "terraform",
            served: match able.is_empty() {
                true => "no agent can serve it".into(),
                false => format!("served by {}", able.join(", ")),
            },
            standing: &r.standing,
            summary: None,
        }
    }

    fn matches(&self, q: &str) -> bool {
        let q = q.trim().to_lowercase();
        let has = |text: &str| text.to_lowercase().contains(&q);
        q.is_empty()
            || has(self.id)
            || has(self.driver)
            || has(&self.served)
            || has(&self.standing.message)
            || self.summary.is_some_and(|h| {
                let labels = h.effective_labels.iter().map(|(k, v)| format!("{k}={v}"));
                h.groups.iter().any(|g| has(g))
                    || h.platform.as_deref().is_some_and(has)
                    || labels.into_iter().any(|l| has(&l))
            })
    }

    /// A registration first, then the worst, then by name.
    fn rank(&self) -> (bool, State, &str) {
        let pending = self
            .summary
            .is_some_and(|h| h.status == HostStatus::Pending);
        (!pending, self.standing.state, self.id)
    }
}

fn targets_of<'a>(fleet: &'a Fleet, runners: &'a [StackRunner]) -> Vec<Target<'a>> {
    let hosts = fleet.hosts.iter().map(Target::of_host);
    let clusters = fleet.clusters.iter().map(Target::of_cluster);
    let runners = runners.iter().map(Target::of_runner);
    let mut all: Vec<Target> = hosts.chain(clusters).chain(runners).collect();
    all.sort_by(|a, b| a.rank().cmp(&b.rank()));
    all
}

#[function_component(Targets)]
pub fn targets() -> Html {
    let now = use_now(15);
    let auth = use_auth();
    let toast = use_toast();
    let navigator = use_navigator();
    let query: Query = use_location()
        .and_then(|l| l.query::<Query>().ok())
        .unwrap_or_default();
    let plugins_shown = query.view == "plugins";
    let fleet = use_fetch((), |_| api::fleet());
    use_changes_that(&fleet, target_gone);
    let live = use_live_value(&fleet, apply_fleet);
    let stacks = use_fetch((), |_| api::stacks());
    use_stack_changes(&stacks);
    let approval = use_host_approval(fleet.reload.clone());
    let open = use_state_eq(|| None::<Open>);
    // How many pages of rows are drawn, back to one with another question.
    let pages = use_state_eq(|| 1usize);
    {
        let pages = pages.clone();
        use_effect_with(query.clone(), move |_| pages.set(1));
    }
    let busy = use_state(|| false);
    // Back from Tailscale with a ticket: the wizard stays open on it until closed.
    {
        let open = open.clone();
        use_effect_with(query.join.is_empty(), move |empty| {
            if !*empty {
                open.set(Some(Open::AddAgent));
            }
        });
    }

    let set_query = {
        let navigator = navigator.clone();
        move |q: Query| {
            if let Some(n) = &navigator {
                let _ = n.replace_with_query(&Route::Targets, &q);
            }
        }
    };
    // The version agents converge to, and who is not on it yet.
    let version = live
        .as_ref()
        .and_then(|f| f.desired_agent_version.clone().or(f.server_version.clone()));
    let behind = live
        .as_ref()
        .zip(version.as_deref())
        .map(|(f, v)| agents_behind(&f.hosts, v))
        .unwrap_or_default();
    let upgrade_ids: Vec<String> = behind.upgradable.iter().map(|h| h.id.clone()).collect();
    // Nobody left to upgrade (here or elsewhere): the dialog closes for good.
    {
        let open = open.clone();
        use_effect_with(upgrade_ids.is_empty(), move |empty| {
            if *empty && *open == Some(Open::UpgradeAll) {
                open.set(None);
            }
        });
    }
    let close = {
        let open = open.clone();
        Callback::from(move |()| open.set(None))
    };
    let item = |label: &'static str, what: Open| {
        let open = open.clone();
        MenuItem::new(
            label,
            Callback::from(move |_: MouseEvent| open.set(Some(what))),
        )
    };

    let upgrade_all = {
        let (close, busy, reload) = (close.clone(), busy.clone(), fleet.reload.clone());
        let (ids, version) = (upgrade_ids.clone(), version.clone().unwrap_or_default());
        Callback::from(move |_note: String| {
            let (close, busy, toast, reload) =
                (close.clone(), busy.clone(), toast.clone(), reload.clone());
            let (ids, version) = (ids.clone(), version.clone());
            busy.set(true);
            wasm_bindgen_futures::spawn_local(async move {
                let asks = ids
                    .iter()
                    .map(|id| api::upgrade_host(id, Some(version.clone())));
                let failed: Vec<String> = futures::future::join_all(asks)
                    .await
                    .into_iter()
                    .filter_map(|r| r.err().map(|e| e.to_string()))
                    .collect();
                let asked = ids.len() - failed.len();
                if asked > 0 {
                    toast.ok(format!(
                        "{} will upgrade to {version} once idle.",
                        count(asked, "agent", "agents")
                    ));
                }
                if !failed.is_empty() {
                    toast.error(format!("Not upgraded: {}", failed.join(" ")));
                }
                busy.set(false);
                close.emit(());
                reload.emit(());
            });
        })
    };

    let runners = stacks
        .value()
        .map(|l| l.runners.as_slice())
        .unwrap_or_default();
    let all = live.as_ref().map(|f| targets_of(f, runners));
    let body = match (&all, &fleet.error) {
        _ if plugins_shown => {
            html! { <Panel><Plugins q={query.q.clone()} clusters={live.iter().flat_map(|f| &f.clusters).map(|c| c.id.clone()).collect::<Vec<_>>()} /></Panel> }
        }
        (None, Some(e)) => html! { <ErrorState error={e.clone()} retry={fleet.reload.clone()} /> },
        (None, None) => html! { <Loading label="Loading targets…" /> },
        (Some(all), _) if all.is_empty() => html! {
            <Empty title="No targets yet"
                message="Add an agent to get the one command that installs Buckle on a host and enrols it. Clusters and Terraform targets are declared under fleet.targets in buckle.yaml.">
                if auth.is_admin() {
                    <Button kind={Kind::Primary} onclick={{ let o = open.clone(); Callback::from(move |_| o.set(Some(Open::AddAgent))) }}>{ "Add an agent…" }</Button>
                }
            </Empty>
        },
        (Some(all), _) => {
            let pending: Vec<&HostSummary> = all
                .iter()
                .filter_map(|t| t.summary)
                .filter(|h| h.status == HostStatus::Pending)
                .collect();
            let mut drivers: Vec<&str> = all.iter().map(|t| t.driver).collect();
            drivers.sort_unstable();
            drivers.dedup();
            let found: Vec<&Target> = all
                .iter()
                .filter(|t| query.driver.is_empty() || t.driver == query.driver)
                .filter(|t| t.matches(&query.q))
                .collect();
            let counts: Vec<(State, usize)> = State::ALL
                .into_iter()
                .map(|s| (s, found.iter().filter(|t| t.standing.state == s).count()))
                .collect();
            let show = named_state(&query.show);
            let others = [("q", query.q.clone()), ("driver", query.driver.clone())];
            let rows: Vec<&&Target> = found
                .iter()
                .filter(|t| show.is_none_or(|s| t.standing.state == s))
                .collect();
            let on_driver = {
                let (set_query, query) = (set_query.clone(), query.clone());
                Callback::from(move |v: AttrValue| {
                    let driver = match v.as_str() {
                        "all" => String::new(),
                        v => v.to_owned(),
                    };
                    set_query(Query {
                        driver,
                        ..query.clone()
                    });
                })
            };
            let hosts = live
                .as_ref()
                .map(|f| f.hosts.as_slice())
                .unwrap_or_default();
            let expect = Expect {
                stable: live.as_ref().and_then(|f| f.stable_revision.as_deref()),
                agent: expected_version(hosts, version.as_deref()),
            };
            html! { <>
                if !pending.is_empty() {
                    <Banner tone={yewi::Tone::Warn} class="pending" attrs={attrs! { "data-testid" => "pending-registrations" }}>
                        <div class="pending__body">
                        <strong>{ format!("{} awaiting registration approval: ", pending.len()) }</strong>
                        { for pending.iter().map(|h| {
                            let ask = approval.on_ask.reform({ let h = (*h).clone(); move |_: MouseEvent| h.clone() });
                            html! {
                                <span class="banner__item">
                                    <RouteLink to={Route::target(&h.id)} classes="mono">{ h.id.clone() }</RouteLink>
                                    <span class="muted small">{ format!(" enrolled {}", relative(h.first_seen, now)) }</span>
                                    if auth.is_admin() {
                                        <Button small=true kind={Kind::Primary} onclick={ask}>{ "Approve…" }</Button>
                                    }
                                </span>
                            }
                        }) }
                        </div>
                    </Banner>
                }
                { stale(&fleet) }
                if let Some(e) = &stacks.error {
                    <p class="text-warn" role="alert">{ format!("The Terraform targets could not be loaded: {e}") }</p>
                }
                <div class="toolbar">
                    if drivers.len() > 1 {
                        <Segmented label="Driver" testid="target-drivers"
                            value={if query.driver.is_empty() { "all".to_owned() } else { query.driver.clone() }}
                            options={std::iter::once("all").chain(drivers).map(|d| (d.to_owned().into(), d.to_owned().into())).collect::<Vec<_>>()}
                            on_change={on_driver} />
                    }
                    { state_tabs(&Route::Targets, &counts, show, &others) }
                </div>
                if rows.is_empty() {
                    <Empty title="No targets match" message="Clear the search or choose another filter." />
                } else {
                    <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true class="table--stacks" attrs={yewi::attrs! { "data-testid" => "targets-table" }}>
                        <thead><tr>
                            <th scope="col">{ "Target" }</th>
                            <th scope="col">{ "Status" }</th>
                            <th scope="col">{ "Labels" }</th>
                            <th scope="col">{ "Revision" }</th>
                            <th scope="col">{ "Last seen" }</th>
                        </tr></thead>
                        <tbody>{ for rows.iter().take(*pages * PAGE).map(|t| row(t, &expect, navigator.clone(), now)) }</tbody>
                    </yewi::SimpleTable>
                    { show_more(&More {
                        onclick: (rows.len() > *pages * PAGE).then(|| {
                            let pages = pages.clone();
                            Callback::from(move |_: MouseEvent| pages.set(*pages + 1))
                        }),
                        loading: false,
                        error: None,
                    }, *pages * PAGE, rows.len()) }
                }
            </> }
        }
    };
    let on_view = {
        let set_query = set_query.clone();
        Callback::from(move |v: AttrValue| {
            set_query(Query {
                view: if v == "plugins" {
                    v.to_string()
                } else {
                    String::new()
                },
                ..Query::default()
            });
        })
    };
    let dialog = match (*open).filter(|_| auth.is_admin()) {
        Some(Open::Run) => html! { <RunAction on_close={close.clone()} /> },
        Some(Open::AddCluster) => {
            let (close, reload) = (close.clone(), fleet.reload.clone());
            html! {
                <super::add_cluster::AddCluster on_close={Callback::from(move |()| { close.emit(()); reload.emit(()); })} />
            }
        }
        Some(Open::AddAgent) => {
            let (close, set_query, query) = (close.clone(), set_query.clone(), query.clone());
            let resume = (!query.join.is_empty()).then(|| query.join.clone());
            let on_close = Callback::from(move |()| {
                close.emit(());
                if !query.join.is_empty() {
                    set_query(Query {
                        join: String::new(),
                        ..query.clone()
                    });
                }
            });
            let hosts = live.as_ref().map(|f| f.hosts.clone()).unwrap_or_default();
            html! { <super::add_agent::AddAgent {hosts} {resume} {on_close} /> }
        }
        Some(Open::UpgradeAll) if !upgrade_ids.is_empty() => html! {
            <Confirm title={format!("Upgrade agents to {}", version.clone().unwrap_or_default())}
                confirm_label={format!("Upgrade {}", count(upgrade_ids.len(), "agent", "agents"))}
                busy={*busy} on_confirm={upgrade_all} on_cancel={close.clone()}>
                <p>{ "Each agent downloads the release from GitHub, verifies its digest and swaps its binary once nothing else is queued, then restarts into it." }</p>
                <ul class="confirm__facts" data-testid="upgrade-all-hosts">
                    { for behind.upgradable.iter().map(|h| html! {
                        <li><span class="mono">{ h.id.clone() }</span>{ format!(" from {}", h.agent_version.as_deref().unwrap_or("an unknown version")) }</li>
                    }) }
                </ul>
                if !behind.offline.is_empty() {
                    <p class="muted">{ format!(
                        "Skipped while offline: {}. Upgrade all again once they reconnect.",
                        behind.offline.iter().map(|h| h.id.as_str()).collect::<Vec<_>>().join(", "),
                    ) }</p>
                }
            </Confirm>
        },
        _ => html! {},
    };
    // Agents left behind are the likeliest next step.
    let mut items: Vec<MenuItem> = (!upgrade_ids.is_empty())
        .then(|| item("Upgrade all agents…", Open::UpgradeAll))
        .into_iter()
        .chain([
            item("Add an agent…", Open::AddAgent),
            item("Add a cluster…", Open::AddCluster),
            item("Run action…", Open::Run),
        ])
        .collect();
    items[0].kind = Kind::Primary;

    html! {
        <div class="page page--wide">
            <PageHead title="Targets" subtitle={html! { { if plugins_shown {
                    "The processes that offer drivers, and who they proved to be."
                } else {
                    "Where units go, and the agent that puts them there."
                } } }}
                actions={html! { <>
                    <Segmented label="Show" testid="targets-view" value={if plugins_shown { "plugins" } else { "targets" }}
                        options={vec![("targets".into(), "Targets".into()), ("plugins".into(), "Plugins".into())]}
                        on_change={on_view} />
                    <Refresh loading={fleet.loading || stacks.loading} reload={{
                        let (fleet, stacks) = (fleet.reload.clone(), stacks.reload.clone());
                        Callback::from(move |()| { fleet.emit(()); stacks.emit(()); })
                    }} />
                    if auth.is_admin() {
                        <SplitButton menu_label="More actions" testid="targets-actions" {items} />
                    }
                </> }} />
            { body }
            { approval.dialog }
            { dialog }
        </div>
    }
}

/// What a row is compared against: anything else is called out.
struct Expect<'a> {
    stable: Option<&'a str>,
    agent: Option<&'a str>,
}

fn row(t: &Target, expect: &Expect<'_>, navigator: Option<Navigator>, now: DateTime<Utc>) -> Html {
    let to = Route::target(t.id);
    let query = match t.driver {
        "terraform" => of_terraform(),
        _ => Vec::new(),
    };
    html! {
        <tr key={format!("{}/{}", t.driver, t.id)} data-host={t.id.to_owned()} data-driver={t.driver.to_owned()} data-state={slug(t.standing.state)}
            class="yi-table__row yi-table__row--clickable" onclick={open_row(navigator, to.clone(), query.clone())}>
            <td class="unit-name">
                if let Some(h) = t.summary {
                    <HostLink id={h.id.clone()} host={h.clone()} {now} />
                } else {
                    <RouteLink {to} {query} classes={classes!("mono", "strong")}>{ t.id.to_owned() }</RouteLink>
                }
                <span class="cell-sub">{ format!("{}, {}", t.driver, t.served) }</span>
                { for t.summary.and_then(|h| agent_note(h, expect.agent)) }
            </td>
            <td class="cell-state"><StatusLine of={t.standing.clone()} /></td>
            <td class="cell-labels">
                { for t.summary.iter().flat_map(|h| h.effective_labels.iter().map(|(k, v)| (k, v, h.labels.contains_key(k)))).map(|(k, v, set)| html! {
                    <span class={classes!("label", set.then_some("label--server"))}
                        title={if set { "set by an operator" } else { "reported by the agent" }}>
                        { format!("{k}={v}") }
                    </span>
                }) }
            </td>
            <td class="nowrap">
                { match t.summary.and_then(|h| h.applied_revision.as_ref()) {
                    // The stable revision is the norm: shown quietly, so a
                    // target on anything else stands out.
                    Some(r) if Some(r.as_str()) == expect.stable => html! {
                        <span class="mono muted" title={format!("{r} (stable)")}>{ commit(r) }{ " " }<span class="stable-mark">{ icons::check() }</span></span>
                    },
                    Some(r) => html! { <span class="mono revision-other" title={format!("{r} (not the stable revision)")}>{ commit(r) }</span> },
                    None => html! { <span class="muted">{ "—" }</span> },
                } }
            </td>
            <td class="nowrap">{ seen(t.summary, now) }</td>
        </tr>
    }
}

/// When a host's agent was last heard from; a cluster is read, not heard.
fn seen(h: Option<&HostSummary>, now: DateTime<Utc>) -> Html {
    let Some(h) = h else {
        return html! { <span class="muted">{ "—" }</span> };
    };
    let (at, late) = match h.cluster {
        Some(_) => (h.health_at, false),
        None => (h.last_seen, h.connection == Connection::Offline),
    };
    html! {
        <span class={classes!(late.then_some("text-warn"))} title={at.map(timestamp)}>{ relative_opt(at, now) }</span>
    }
}

/// What there is to say of a host's agent, where it is not the one that
/// agents converge to.
fn agent_note(h: &HostSummary, expected: Option<&str>) -> Option<Html> {
    if let Some(u) = &h.upgrade {
        let text = match u.state {
            UpgradeState::Requested => format!("upgrading to {}", u.version),
            UpgradeState::Failed => format!("upgrade to {} failed", u.version),
        };
        return Some(html! { <span class="cell-sub" title={u.error.clone()}>{ text }</span> });
    }
    let running = h.agent_version.as_deref()?;
    let expected = expected.filter(|e| !same_version(e, running))?;
    Some(html! {
        <span class="cell-sub text-warn" title={format!("expected {expected}")}>{ format!("agent {running}") }</span>
    })
}

#[derive(Properties, PartialEq)]
struct PluginsProps {
    q: String,
    /// The clusters, by name: what else a plugin serves is for Terraform.
    clusters: Vec<String>,
}

#[function_component(Plugins)]
fn plugins(props: &PluginsProps) -> Html {
    let now = use_now(15);
    let data = use_fetch((), |_| api::plugins());
    use_changes(&data, Shows::Everything);
    let q = props.q.trim().to_lowercase();
    let matches = |p: &&Plugin| {
        q.is_empty()
            || p.name.to_lowercase().contains(&q)
            || p.drivers.iter().any(|d| d.name.contains(&q))
            || p.subject
                .as_deref()
                .is_some_and(|s| s.to_lowercase().contains(&q))
    };
    match (data.value(), &data.error) {
        (None, Some(e)) => html! { <ErrorState error={e.clone()} retry={data.reload.clone()} /> },
        (None, None) => html! { <Loading label="Loading plugins…" /> },
        (Some(all), _) => {
            let rows: Vec<&Plugin> = all.iter().filter(matches).collect();
            if rows.is_empty() {
                return html! {
                    <Empty title={if all.is_empty() { "No plugins yet" } else { "No plugins match" }}
                        message="An agent is a plugin too: each appears here once it has connected." />
                };
            }
            html! {
                <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true attrs={yewi::attrs! { "data-testid" => "plugins-table" }}>
                    <thead><tr>
                        <th scope="col">{ "Plugin" }</th>
                        <th scope="col">{ "Status" }</th>
                        <th scope="col">{ "Drivers" }</th>
                        <th scope="col">{ "Serves" }</th>
                        <th scope="col">{ "Identity" }</th>
                        <th scope="col">{ "Last seen" }</th>
                    </tr></thead>
                    <tbody>{ for rows.into_iter().map(|p| plugin_row(p, &props.clusters, now)) }</tbody>
                </yewi::SimpleTable>
            }
        }
    }
}

fn plugin_row(p: &Plugin, clusters: &[String], now: DateTime<Utc>) -> Html {
    // What its machine is called, then what else it works on.
    let own = p.machine.then(|| (&p.name, Vec::new()));
    let others = p.serves.iter().map(|t| match clusters.contains(t) {
        true => (t, Vec::new()),
        false => (t, of_terraform()),
    });
    let serves: Vec<_> = own.into_iter().chain(others).collect();
    html! {
        <tr key={p.name.clone()} data-plugin={p.name.clone()} data-state={slug(p.status.state)}>
            <td>
                // One that nothing asked for has no record, so no page.
                if p.machine || p.serves.is_empty() && p.status.state == State::Waiting {
                    <span class="mono strong">{ p.name.clone() }</span>
                } else {
                    <RouteLink to={Route::target(&p.name)} classes="mono strong">{ p.name.clone() }</RouteLink>
                }
                if let Some(v) = &p.version { <span class="cell-sub nowrap">{ v.clone() }</span> }
            </td>
            <td class="cell-state"><StatusLine of={p.status.clone()} /></td>
            <td>
                if p.drivers.is_empty() { <span class="muted">{ "not said yet" }</span> }
                <span class="chips">{ for p.drivers.iter().map(|d| html! {
                    <Badge mono=true title={(!d.version.is_empty()).then(|| AttrValue::from(format!("version {}", d.version)))}>{ d.name.clone() }</Badge>
                }) }</span>
            </td>
            <td>
                if serves.is_empty() {
                    <span class="muted">{ "nothing" }</span>
                    <span class="cell-sub">{ "a target selects it with " }<code class="mono small">{ format!("served_by: {}", p.selector) }</code></span>
                } else {
                    <span class="chips">{ for serves.into_iter().map(|(t, query)| html! {
                        <RouteLink to={Route::target(t)} {query} classes="mono">{ t.clone() }</RouteLink>
                    }) }</span>
                }
            </td>
            <td>
                { match &p.subject {
                    Some(subject) => html! { <>
                        <span class="mono small">{ subject.clone() }</span>
                        if let Some(issuer) = &p.issuer { <span class="cell-sub">{ format!("from {issuer}") }</span> }
                    </> },
                    None => html! { <span class="muted">{ "its own credential" }</span> },
                } }
            </td>
            <td class="nowrap" title={p.last_seen.map(timestamp)}>{ relative_opt(p.last_seen, now) }</td>
        </tr>
    }
}
