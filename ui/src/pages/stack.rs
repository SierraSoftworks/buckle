//! A Terraform stack's page: where it stands (and what keeps it there, as a
//! banner), who runs it, where its state is, what it needs and what needs
//! it; what it publishes, each output with what reads it; what it manages,
//! by module, with what the rollout in progress would do to each; the runs
//! that changed its state; and its recent runs, each opening to its report.

use std::collections::BTreeMap;

use buckle_api::{
    DriftItem, HostDetail, StackDetail, StackOutputView, StackReader, StackReaderKind,
    StackRemoval, StackState, StackSummary,
};
use chrono::{DateTime, Utc};
use yew::prelude::*;

use super::host::{NotesEditor, check_row, runs};
use super::stacks::rollout_link;
use crate::api::{self, ApiError};
use crate::app::{Route, use_auth};
use crate::components::ui::{Badge, HoverTip, Note, NoteKind, facts_list};
use crate::components::{
    DiffView, Empty, ErrorState, HostLink, Loading, PageHead, Panel, Pill, Refresh, RouteLink,
    RunReportView, StackButton, icons, secret_text, use_stack_actions, use_stack_changes,
};
use crate::hooks::{RunSource, use_fetch, use_live_value, use_now, use_run_report};
use crate::logic::format::{commit, config_duration, count, relative, timestamp};
use crate::logic::live::{apply_fleet, apply_host_detail};
use crate::logic::stacks::{
    ModuleResources, What, by_module, drift_text, hcl, planned, published, reader_kind,
    readers_text, standing,
};
use crate::logic::tone::{Tone, health_label, health_tone};
use crate::logic::units::stack_target;

#[derive(Properties, PartialEq)]
pub struct Props {
    pub name: String,
}

#[function_component(StackPage)]
pub fn stack_page(props: &Props) -> Html {
    let now = use_now(15);
    let auth = use_auth();
    let target = stack_target(&props.name);
    let data = use_fetch(
        props.name.clone(),
        |name| async move { api::stack(&name).await },
    );
    use_stack_changes(&data);
    let record = use_fetch(target.clone(), |id| async move { api::host(&id).await });
    use_stack_changes(&record);
    let record = use_live_value(&record, apply_host_detail);
    let fleet = use_fetch((), |_| api::fleet());
    let fleet = use_live_value(&fleet, apply_fleet);
    // Its plan in the rollout in progress, fetched again with a new one.
    let entry = data.value().and_then(|d| d.summary.rollout.as_ref());
    let plan = entry.and_then(|r| Some((r.id.clone(), r.entry.plan_digest.clone()?)));
    let plans = use_fetch(plan, |plan| async move {
        match plan {
            Some((rollout, _)) => api::rollout_plans(&rollout).await,
            None => Ok::<_, ApiError>(Vec::new()),
        }
    });
    let actions = use_stack_actions(data.reload.clone());
    let picked = use_state_eq(|| None::<String>);
    {
        let picked = picked.clone();
        use_effect_with(target.clone(), move |_| {
            picked.set(None);
            || ()
        });
    }

    let Some(d) = data.value() else {
        return html! {
            <div class="page">
                <PageHead title={props.name.clone()} />
                { match &data.error {
                    Some(e) => html! { <ErrorState error={e.clone()} retry={data.reload.clone()} /> },
                    None => html! { <Loading label="Loading the stack…" /> },
                } }
            </div>
        };
    };
    let s = &d.summary;
    let st = standing(s);
    let admin = auth.is_admin();
    let host = s
        .host
        .as_ref()
        .and_then(|id| fleet.as_ref()?.hosts.iter().find(|h| h.id == *id).cloned());

    let subtitle = html! {
        <div class="rollout-meta">
            <Pill tone={Tone::Info} label="stack" />
            if let (Some(tone), true) = (st.tone, st.what != What::Failing) { <Pill {tone} label={st.label.clone()} /> }
            if s.health != buckle_api::HealthSummary::Unknown {
                <Pill tone={health_tone(s.health)} label={health_label(s.health)} />
            }
            <span class="muted">
                if s.rollout.is_some() { { rollout_link(s) }{ " · " } }
                { format!("runs on {}", s.info.runner) }
            </span>
        </div>
    };
    let page_actions = html! { <>
        <Refresh loading={data.loading} reload={data.reload.clone()} />
        if admin {
            <StackButton stack={s.clone()} on_ask={actions.on_ask.clone()} testid="stack-actions" />
        } else {
            { crate::components::actions::audit_link(&target) }
        }
    </> };
    let checks = record
        .as_ref()
        .map(|r| r.health_checks.clone())
        .unwrap_or_default();

    html! {
        <div class="page page--wide stack-page" data-testid="stack-page">
            <PageHead title={s.name.clone()} {subtitle} actions={page_actions} />
            { banner(s, st.what, now) }
            if !s.drift.is_empty() { { drift(s, now) } }
            <div class="grid grid--host">
                <Panel title="Summary" class="panel--sections">
                    { summary(d, host, now) }
                    <NotesEditor id={target.clone()} notes={s.notes.clone()} {admin} on_saved={data.reload.clone()} embedded=true />
                </Panel>
                <div>
                    <Panel title="Outputs" subtitle="What other stacks, modules and workloads can read">
                        { outputs(&d.outputs) }
                    </Panel>
                    if !checks.is_empty() {
                        <Panel title="Health">
                            <ul class="checks">{ for checks.iter().map(|c| check_row(c, now)) }</ul>
                        </Panel>
                    }
                </div>
            </div>
            <Resources addresses={d.addresses.clone()} planned={planned(s, plans.value().map(Vec::as_slice).unwrap_or_default())}
                rollout={s.rollout.as_ref().map(|r| r.id.clone())} />
            { states(d, now) }
            if let Some(record) = record {
                <Runs {record} {target} picked={(*picked).clone()} on_pick={Callback::from(move |run| picked.set(run))} {now} />
            }
            { actions.dialog }
        </div>
    }
}

/// What keeps the stack where it is, where that calls for someone.
fn banner(s: &StackSummary, what: What, now: DateTime<Utc>) -> Html {
    match (what, &s.lock, &s.waiting) {
        (What::Stranded, Some(lock), _) => html! {
            <Note kind={NoteKind::Danger} testid="stack-locked">
                <strong>{ format!("{} went offline during an {}.", lock.host, lock.operation) }</strong>
                { format!(" It took the lock {}, and no other host runs the stack until that is released. When the host returns, it hands over the state it kept and the lock is released. Unlock the stack only if the host is gone for good.", relative(lock.since, now)) }
            </Note>
        },
        (What::NoRunner, _, Some(why)) => html! {
            <Note kind={NoteKind::Warn} testid="stack-waiting">
                <strong>{ "No host can run it." }</strong>{ format!(" {why}.") }
            </Note>
        },
        _ => html! {},
    }
}

fn drift(s: &StackSummary, now: DateTime<Utc>) -> Html {
    let checked = s
        .drift_at
        .map(|at| format!("found {}", relative(at, now)))
        .unwrap_or_default();
    html! {
        <Panel title="Drift" subtitle={checked}>
            <Note kind={NoteKind::Warn} testid="stack-drift">
                <strong>{ format!("{}.", drift_text(s.drift.len())) }</strong>
                { format!(" Buckle does not correct stacks by itself. A re-apply puts it back; or change stacks/{} to match.", s.name) }
            </Note>
            { for s.drift.iter().map(drift_item) }
        </Panel>
    }
}

fn drift_item(item: &DriftItem) -> Html {
    html! {
        <div class="drift">
            <p class="drift__head">
                <span class="mono">{ item.key.clone() }</span>
                <span class="muted">{ secret_text(&item.summary) }</span>
            </p>
            if let Some(u) = &item.unified { <DiffView unified={u.clone()} bare=true /> }
        </div>
    }
}

/// `items`, separated by commas.
fn listed(items: impl IntoIterator<Item = Html>) -> Html {
    let mut items = items.into_iter().peekable();
    if items.peek().is_none() {
        return html! { <span class="muted">{ "nothing" }</span> };
    }
    html! { { for items.enumerate().map(|(i, item)| html! { <>if i > 0 { { ", " } }{ item }</> }) } }
}

/// What reads or needs a stack: a link where it has a page.
fn reader(r: &StackReader) -> Html {
    named(r.kind, &r.name)
}

fn named(kind: StackReaderKind, name: &str) -> Html {
    let name = name.to_owned();
    let to = match kind {
        StackReaderKind::Stack => Route::Stack { name: name.clone() },
        StackReaderKind::Workload => Route::Workload { name: name.clone() },
        StackReaderKind::Module => {
            return html! { <span class="mono" title="a module">{ name }</span> };
        }
    };
    html! { <RouteLink {to} classes="mono" title={reader_kind(kind)}>{ name }</RouteLink> }
}

/// A `needs` entry: `stack:dns`, `workload:grey`, `module:nomad`,
/// `group:core`, or a stack's bare name.
fn need(entry: &str) -> Html {
    match entry.split_once(':') {
        Some(("workload", name)) => named(StackReaderKind::Workload, name),
        Some(("module", name)) => named(StackReaderKind::Module, name),
        Some(("stack", name)) => named(StackReaderKind::Stack, name),
        Some(_) => html! { <span class="mono">{ entry.to_owned() }</span> },
        None => named(StackReaderKind::Stack, entry),
    }
}

fn summary(d: &StackDetail, host: Option<buckle_api::HostSummary>, now: DateTime<Utc>) -> Html {
    let s = &d.summary;
    let sub = |text: String| html! { <span class="cell-sub">{ text }</span> };
    let mut rows = vec![
        (
            "Runner",
            html! { <>
                <span class="mono">{ s.info.runner.clone() }</span>
                { match &s.host {
                    Some(id) => html! { <>{ " · " }<HostLink id={id.clone()} {host} {now} classes={classes!("mono")} /></> },
                    None if s.waiting.is_some() => html! { <span class="muted">{ " · no host can run it now" }</span> },
                    None => html! { <span class="muted">{ " · not run yet" }</span> },
                } }
                if !s.info.runner_hosts.is_empty() {
                    <span class="cell-sub">{ "chosen from " }<code class="mono small">{ s.info.runner_hosts.clone() }</code></span>
                }
            </> },
        ),
        (
            "Applied",
            match &s.applied_revision {
                Some(r) => html! { <>
                    <span class="mono" title={r.clone()}>{ commit(r) }</span>
                    if let Some(at) = s.applied_at { <span class="muted" title={timestamp(at)}>{ format!(" · {}", relative(at, now)) }</span> }
                </> },
                None => html! { <span class="muted">{ "nothing yet" }</span> },
            },
        ),
        (
            "State",
            match &s.state {
                Some(state) => html! { <>
                    { format!("version {}", state.serial) }
                    if let Some(n) = s.resources { <span class="muted">{ format!(" · {}", count(n as usize, "resource", "resources")) }</span> }
                    { for d.store.as_ref().map(|store| sub(format!("encrypted, in {store}"))) }
                </> },
                None => html! { <span class="muted">{ "none yet" }</span> },
            },
        ),
        (
            "Lock",
            match &s.lock {
                Some(l) => html! { <span title={timestamp(l.since)}>
                    { format!("held by {}, taken {}", l.host, relative(l.since, now)) }
                    if l.finished { { sub(format!("its {} is over; its state is still to reach the store", l.operation)) } }
                </span> },
                None => html! { <span class="muted">{ "free" }</span> },
            },
        ),
        ("Needs", listed(d.needs.iter().map(|n| need(n)))),
        ("Needed by", listed(d.needed_by.iter().map(reader))),
        (
            "Drift",
            html! { <span title={s.drift_at.map(timestamp)} data-testid="drift-at">
                if s.drift_at.is_none() { <span class="muted">{ "not checked yet" }</span> }
                if s.drift.is_empty() && s.drift_at.is_some() { { "none" } }
                if !s.drift.is_empty() { { count(s.drift.len(), "resource", "resources") } }
                <span class="muted">
                    if let Some(at) = s.drift_at { { format!(" · checked {}", relative(at, now)) } }
                    if s.info.drift_seconds > 0 { { format!(", every {}", config_duration(s.info.drift_seconds)) } }
                </span>
            </span> },
        ),
        (
            "If removed",
            html! { { match s.info.removal {
                StackRemoval::Keep => "its resources are kept",
                StackRemoval::Destroy => "its resources are destroyed, once approved",
            } } },
        ),
    ];
    if !s.info.description.is_empty() {
        rows.insert(0, ("Stack", html! { { s.info.description.clone() } }));
    }
    if !s.info.tags.is_empty() {
        let tags = html! { <>{ for s.info.tags.iter().map(|t| html! { <Badge>{ t.clone() }</Badge> }) }</> };
        rows.push(("Tags", tags));
    }
    facts_list(rows)
}

fn outputs(outputs: &[StackOutputView]) -> Html {
    if outputs.is_empty() {
        return html! { <p class="muted">{ "It publishes nothing, and nothing reads from it." }</p> };
    }
    html! {
        <dl class="outputs" data-testid="stack-outputs">
            { for outputs.iter().map(|o| html! {
                <div class="outputs__row" data-output={o.name.clone()}>
                    <dt class="outputs__name">{ o.name.clone() }</dt>
                    <span class="outputs__eq" aria-hidden="true">{ "=" }</span>
                    <dd class="outputs__value">
                        if !published(o) {
                            <span class="outputs__unknown">{ "known after apply" }</span>
                        } else if let Some(fp) = &o.fingerprint {
                            <span class="secret" title="Sensitive: only a fingerprint of the value is shown.">
                                { icons::key() }<span class="secret__name">{ "sensitive" }</span><span class="secret__fp">{ format!("@{fp}") }</span>
                            </span>
                        } else if let Some(v) = &o.value {
                            <pre>{ hcl(v) }</pre>
                        }
                    </dd>
                    if !o.readers.is_empty() {
                        <HoverTip label={format!("Read by {}", readers_text(&o.readers))} tip={html! { <>
                            <span class="muted small">{ "Read by" }</span>
                            <ul class="outputs__readers">
                                { for o.readers.iter().map(|r| html! { <li><span class="muted">{ reader_kind(r.kind) }</span>{ " " }<span class="mono">{ r.name.clone() }</span></li> }) }
                            </ul>
                        </> }}>
                            <span class="outputs__link">{ icons::link() }<span class="visually-hidden">{ format!("read by {}", readers_text(&o.readers)) }</span></span>
                        </HoverTip>
                    }
                </div>
            }) }
        </dl>
    }
}

#[derive(Properties, PartialEq)]
struct ResourcesProps {
    addresses: Vec<String>,
    /// What the rollout in progress does to each address.
    planned: BTreeMap<String, String>,
    rollout: Option<String>,
}

#[function_component(Resources)]
fn resources(props: &ResourcesProps) -> Html {
    let find = use_state(String::new);
    // What the plan would create is not managed yet, but belongs with it.
    let mut addresses = props.addresses.clone();
    let new = props
        .planned
        .keys()
        .filter(|a| !props.addresses.contains(a));
    addresses.extend(new.cloned());
    let modules = by_module(&addresses, &find);
    let subtitle = format!(
        "{} in {}{}",
        props.addresses.len(),
        count(by_module(&props.addresses, "").len(), "module", "modules"),
        match props.planned.len() {
            0 => String::new(),
            1 => " · 1 changes in the rollout in progress".into(),
            n => format!(" · {n} change in the rollout in progress"),
        }
    );
    if addresses.is_empty() {
        return html! {
            <Panel title="Resources">
                <p class="muted">{ "What it manages is listed once it has applied." }</p>
            </Panel>
        };
    }
    let on_input = {
        let find = find.clone();
        Callback::from(move |text: String| find.set(text))
    };
    let searching = !find.trim().is_empty();
    html! {
        <Panel title="Resources" {subtitle} actions={html! {
            <yewi::TextInput value={(*find).clone()} {on_input} placeholder="Find a resource"
                attrs={yewi::attrs! { "aria-label" => "Find a resource" }} />
        }}>
            if modules.is_empty() { <p class="muted">{ "No resource matches." }</p> }
            <div class="stack-resources" data-testid="stack-resources">
                { for modules.into_iter().map(|m| {
                    let key = format!("{}/{searching}", m.module);
                    let open = searching || m.resources.iter().any(|r| props.planned.contains_key(&r.address));
                    html! { <Module {key} planned={props.planned.clone()} rollout={props.rollout.clone()} {open} module={m} /> }
                }) }
            </div>
        </Panel>
    }
}

#[derive(Properties, PartialEq)]
struct ModuleProps {
    module: ModuleResources,
    planned: BTreeMap<String, String>,
    rollout: Option<String>,
    open: bool,
}

/// A module's resources, in the page only while it is open: a stack can
/// have thousands.
#[function_component(Module)]
fn module(props: &ModuleProps) -> Html {
    let toggled = use_state(|| None::<bool>);
    let open = toggled.unwrap_or(props.open);
    let on_toggle = {
        let toggled = toggled.clone();
        Callback::from(move |_: MouseEvent| toggled.set(Some(!open)))
    };
    let m = &props.module;
    html! {
        <section class="stack-module" data-module={m.module.clone()}>
            <button type="button" class="stack-module__head" aria-expanded={open.to_string()} onclick={on_toggle}>
                <span class="mono strong">{ if m.module.is_empty() { "root module".to_owned() } else { m.module.clone() } }</span>
                <span class="muted">{ m.kinds() }</span>
                <span class="stack-module__chevron">{ icons::chevron() }</span>
            </button>
            if open {
                <ul class="stack-module__resources">
                    { for m.resources.iter().map(|r| html! {
                        <li data-address={r.address.clone()}>
                            <span class="mono">{ r.name.clone() }</span>
                            if let (Some(what), Some(rollout)) = (props.planned.get(&r.address), &props.rollout) {
                                <RouteLink to={Route::rollout(rollout)}>{ what.clone() }</RouteLink>
                            }
                        </li>
                    }) }
                </ul>
            }
        </section>
    }
}

fn states(d: &StackDetail, now: DateTime<Utc>) -> Html {
    if d.states.is_empty() {
        return html! {};
    }
    let row = |v: &StackState| {
        let current = d.summary.state == Some(v.state);
        let older = d
            .summary
            .state
            .is_some_and(|c| c.generation != v.state.generation);
        html! {
            <tr data-serial={v.state.serial.to_string()}>
                <td>
                    { v.state.serial }
                    if current { { " " }<Badge>{ "current" }</Badge> }
                    if older { <span class="cell-sub">{ "of a state that was replaced" }</span> }
                </td>
                <td title={timestamp(v.at)}>{ relative(v.at, now) }</td>
                <td class="nowrap">{ format!("{} on ", v.operation) }<span class="mono">{ v.host.clone() }</span></td>
                <td class="mono" title={v.revision.clone()}>{ commit(&v.revision) }</td>
                <td>{ v.resources.map(|n| n.to_string()).unwrap_or_else(|| "—".into()) }</td>
            </tr>
        }
    };
    html! {
        <Panel title="State versions" subtitle="Every version is kept in the store">
            <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true compact=true attrs={yewi::attrs! { "data-testid" => "stack-states" }}>
                <thead><tr>
                    <th scope="col">{ "Version" }</th>
                    <th scope="col">{ "Written" }</th>
                    <th scope="col">{ "By" }</th>
                    <th scope="col">{ "Revision" }</th>
                    <th scope="col">{ "Resources" }</th>
                </tr></thead>
                <tbody>{ for d.states.iter().map(row) }</tbody>
            </yewi::SimpleTable>
        </Panel>
    }
}

#[derive(Properties, PartialEq)]
struct RunsProps {
    record: HostDetail,
    target: String,
    picked: Option<String>,
    on_pick: Callback<Option<String>>,
    now: DateTime<Utc>,
}

/// Its recent runs, and under them the report of the one picked.
#[function_component(Runs)]
fn stack_runs(props: &RunsProps) -> Html {
    let source = props.picked.clone().map(|run| RunSource::Host {
        host: props.target.clone(),
        run,
    });
    let feed = use_run_report(source, props.record.latest_run.clone());
    let show = {
        let (picked, on_pick) = (props.picked.clone(), props.on_pick.clone());
        Callback::from(move |run: String| {
            on_pick.emit((picked.as_ref() != Some(&run)).then_some(run));
        })
    };
    html! {
        <Panel title="Recent runs">
            { runs(&props.record, props.now, props.picked.clone(), &show) }
            if props.picked.is_some() {
                <div class="stack-run" data-testid="stack-run">
                    { match (&feed.report, &feed.error) {
                        (Some(report), _) => html! { <RunReportView report={report.clone()} /> },
                        (None, Some(e)) => html! { <ErrorState error={e.clone()} retry={feed.reload.clone()} /> },
                        (None, None) if feed.settled => html! { <Empty title="No report" /> },
                        (None, None) => html! { <Loading label="Loading the run…" /> },
                    } }
                </div>
            }
        </Panel>
    }
}
