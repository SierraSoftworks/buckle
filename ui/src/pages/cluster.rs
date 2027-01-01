//! A cluster's page: what the host page is for a host, with workloads in
//! place of modules. Its summary (scheduler, API, nodes, its steward: the
//! agent holding its lease, and whether it reaches the cluster); notes and
//! labels beside the agents able to hold the lease, where it can be moved;
//! one Workloads card (how each reads, what the latest run did to it, a
//! link into the cluster's own UI per job, and opened: its checks, that
//! run's steps and its resources); recent runs; and its audit trail.
//! Allocation-level detail stays in the cluster's UI.

use std::collections::BTreeMap;

use crate::components::ui::{Badge, StatusLine};
use buckle_api::{Connection, HostStatus, HostSummary};
use yew::prelude::*;
use yew_router::prelude::*;

use super::clusters::steward_cell;
use super::host::{LabelsEditor, NotesEditor, runs};
use super::modules_card::ModulesPanel;
use crate::api;
use crate::app::{Route, use_auth};
use crate::components::{
    Button, Confirm, DriftPanel, ErrorState, Kind, Loading, PageHead, Panel, Refresh, RouteLink,
    SplitButton, icons, target_items, use_drift_check, use_revision_actions, use_target_actions,
    use_toast, use_unit_changes, use_unit_pause,
};
use crate::hooks::{use_fetch, use_live_value, use_now};
use crate::logic::controls::{TargetAction, TargetStanding, head_actions};
use crate::logic::format::{commit, count, relative, relative_opt, timestamp};
use crate::logic::live::{apply_fleet, apply_host_detail};
use crate::logic::run::newest_run;
use crate::store::use_live;

#[derive(Properties, PartialEq)]
pub struct Props {
    pub id: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Pause,
    Resume,
    Remove,
    MoveSteward,
}

#[function_component(ClusterPage)]
pub fn cluster_page(props: &Props) -> Html {
    let now = use_now(15);
    let auth = use_auth();
    let toast = use_toast();
    let navigator = use_navigator();
    let detail = use_fetch(props.id.clone(), |id| async move { api::host(&id).await });
    use_unit_changes(&detail);
    let live = use_live_value(&detail, apply_host_detail);
    let fleet = use_fetch((), |_| api::fleet());
    let fleet = use_live_value(&fleet, apply_fleet);
    let review = super::rollout::use_approval_wanted(
        fleet.as_ref().and_then(|f| f.active_rollout.clone()),
        props.id.clone(),
    );
    let ask = use_state(|| None::<Ask>);
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);
    let picked = use_state_eq(|| None::<String>);
    // The host "Move stewardship…" moves the lease to.
    let steward_to = use_state_eq(|| None::<String>);
    {
        let picked = picked.clone();
        use_effect_with(props.id.clone(), move |_| {
            picked.set(None);
            || ()
        });
    }
    // An action that started: follow the newest run, its own.
    let target_actions = {
        let (picked, reload) = (picked.clone(), detail.reload.clone());
        use_target_actions(
            props.id.clone(),
            Callback::from(move |_| {
                picked.set(None);
                reload.emit(());
            }),
        )
    };
    let check_drift = use_drift_check(detail.reload.clone());
    let unit_pause = use_unit_pause(detail.reload.clone());
    let repairs = use_revision_actions();
    let store = use_live();
    let newest = live.as_ref().and_then(|d| {
        let events = detail
            .data
            .as_ref()
            .and_then(|f| store.log.since(f.0))
            .unwrap_or_default();
        newest_run(
            d.latest_run.as_ref().map(|r| r.id.as_str()),
            &d.summary.id,
            events.iter().map(|e| &**e),
        )
    });

    let Some(d) = live else {
        return html! {
            <div class="page">
                <PageHead title={props.id.clone()} />
                { match &detail.error {
                    Some(e) => html! { <ErrorState error={e.clone()} retry={detail.reload.clone()} /> },
                    None => html! { <Loading label="Loading the cluster…" /> },
                } }
            </div>
        };
    };
    let c = &d.summary;
    // A host has a page of its own.
    if c.kind != buckle_api::TargetKind::Cluster {
        return html! { <Redirect<Route> to={Route::Host { id: c.id.clone() }} /> };
    }
    let admin = auth.is_admin();
    let info = c.cluster.clone();
    let declared = info.as_ref().is_some_and(|i| i.declared);
    let status = c.cluster_status.clone().unwrap_or_default();
    let hosts: Vec<HostSummary> = fleet.as_ref().map(|f| f.hosts.clone()).unwrap_or_default();
    let by_id: BTreeMap<&str, &HostSummary> = hosts.iter().map(|h| (h.id.as_str(), h)).collect();
    let active = fleet.as_ref().and_then(|f| f.active_rollout.clone());
    // Actions run on an active cluster through its steward, while it is
    // connected, and only for admins.
    let steward_online = status
        .steward
        .as_deref()
        .and_then(|e| by_id.get(e))
        .is_some_and(|h| h.connection == Connection::Online);
    let can_act = admin && c.status == HostStatus::Active && steward_online;
    // Where the lease may move: a connected agent able to hold it, other
    // than the steward.
    let candidates: Vec<String> = d
        .executors
        .iter()
        .filter(|e| status.steward.as_deref() != Some(e.as_str()))
        .filter(|e| {
            by_id
                .get(e.as_str())
                .is_some_and(|h| h.connection == Connection::Online)
        })
        .cloned()
        .collect();
    let on_action = can_act.then(|| target_actions.on_action.clone());
    // A placement's drift check, on its row, while the steward is online.
    let on_check_drift = (admin && steward_online && c.applied_revision.is_some()).then(|| {
        let (check, id) = (check_drift.clone(), c.id.clone());
        Callback::from(move |w: String| check.emit((vec![id.clone()], Some(w))))
    });

    let open = |a: Ask| {
        let (ask, error) = (ask.clone(), error.clone());
        Callback::from(move |_: MouseEvent| {
            error.set(None);
            ask.set(Some(a));
        })
    };
    let run = {
        let (ask, busy, error, toast, reload, id) = (
            ask.clone(),
            busy.clone(),
            error.clone(),
            toast.clone(),
            detail.reload.clone(),
            c.id.clone(),
        );
        let navigator = navigator.clone();
        let to = (*steward_to)
            .clone()
            .or_else(|| candidates.first().cloned());
        Callback::from(move |note: String| {
            let Some(what) = *ask else { return };
            let to = to.clone().unwrap_or_default();
            let (ask, busy, error, toast, reload, id, navigator) = (
                ask.clone(),
                busy.clone(),
                error.clone(),
                toast.clone(),
                reload.clone(),
                id.clone(),
                navigator.clone(),
            );
            busy.set(true);
            wasm_bindgen_futures::spawn_local(async move {
                let result = match what {
                    Ask::Pause => api::host_action(&id, "pause")
                        .await
                        .map(|_| format!("{id} paused: excluded from rollouts.")),
                    Ask::Resume => api::host_action(&id, "resume")
                        .await
                        .map(|_| format!("{id} resumed.")),
                    Ask::Remove => api::remove_target(&id)
                        .await
                        .map(|_| format!("{id} removed.")),
                    Ask::MoveSteward => api::move_steward(&id, &to, note)
                        .await
                        .map(|_| format!("{to} now holds {id}'s lease.")),
                };
                busy.set(false);
                match result {
                    Ok(message) => {
                        toast.ok(message);
                        ask.set(None);
                        if what == Ask::Remove {
                            if let Some(n) = navigator {
                                n.push(&Route::Clusters);
                            }
                        } else {
                            reload.emit(());
                        }
                    }
                    Err(e) => error.set(Some(e.to_string())),
                }
            });
        })
    };

    let actions = html! { <>
        <Refresh loading={detail.loading} reload={detail.reload.clone()} />
        // The cluster's own actions; each workload's are on its row.
        if admin {
            <SplitButton items={{
                // A declared cluster follows the repository: it goes when
                // buckle.yaml stops declaring it.
                let (own, primary) = head_actions(TargetStanding {
                    paused: c.status == HostStatus::Paused,
                    approval_wanted: review.is_some(),
                    checkable: steward_online && c.applied_revision.is_some(),
                    removable: !declared,
                    ..Default::default()
                });
                target_items(&own, primary, vec![crate::components::actions::audit_item(navigator.clone(), &c.id)], |a| match a {
                    TargetAction::ApproveRollout => {
                        let (navigator, id) = (navigator.clone(), review.clone().unwrap_or_default());
                        Callback::from(move |_: MouseEvent| {
                            if let Some(n) = &navigator {
                                n.push(&Route::rollout(&id));
                            }
                        })
                    }
                    TargetAction::CheckDrift => {
                        let (check, id) = (check_drift.clone(), c.id.clone());
                        Callback::from(move |_: MouseEvent| check.emit((vec![id.clone()], None)))
                    }
                    TargetAction::Resume => open(Ask::Resume),
                    TargetAction::Remove => open(Ask::Remove),
                    TargetAction::Pause => open(Ask::Pause),
                    // Clusters have no registration or agent of their own.
                    TargetAction::ApproveRegistration | TargetAction::UpgradeAgent => Callback::noop(),
                })
            }} menu_label="More cluster actions" testid="cluster-actions" />
        } else {
            { crate::components::actions::audit_link(&c.id) }
        }
    </> };
    let kind = info
        .as_ref()
        .map(|i| i.spec.kind.as_str())
        .unwrap_or("cluster");
    let subtitle = html! {
        <div class="rollout-meta">
            <Badge title={if declared { "declared in buckle.yaml" } else { "Not in buckle.yaml: it was taken out of it, or created through the API. Remove it once nothing uses it." }}>{ format!("{kind} cluster") }</Badge>
            <StatusLine of={c.standing.clone()} />
            <span class="muted">
                { match &status.steward {
                    Some(e) => html! { <>{ "steward " }<span class="mono">{ e.clone() }</span></> },
                    None => html! { "no steward yet" },
                } }
                { format!(" · health read {}", relative_opt(c.health_at, now)) }
            </span>
        </div>
    };

    let dialog = ask.as_ref().map(|a| {
        let (title, body, danger, typed): (String, Html, bool, Option<AttrValue>) = match a {
            Ask::Pause => (format!("Pause {}", c.id), html! {
                <p>{ "A paused cluster stays listed but rollouts leave it out until it is resumed. Its workloads keep running." }</p>
            }, false, None),
            Ask::Resume => (format!("Resume {}", c.id), html! {
                <p>{ "The cluster rejoins rollouts." }</p>
            }, false, None),
            Ask::Remove => (format!("Remove {}", c.id), html! { <>
                <p>{ "Removes the cluster and everything recorded about it: its state, changes, plans, runs and health. This cannot be undone. Nothing in the cluster changes, and its workloads keep running." }</p>
            </> }, true, Some(AttrValue::from(c.id.clone()))),
            Ask::MoveSteward => {
                let chosen = (*steward_to).clone().or_else(|| candidates.first().cloned()).unwrap_or_default();
                let onchange = {
                    let steward_to = steward_to.clone();
                    Callback::from(move |value: String| steward_to.set(Some(value)))
                };
                ("Move stewardship".to_owned(), html! { <>
                    <p>{ format!("The agent holding {}'s lease watches it and runs its workloads and actions. Moving it lets the current steward finish what it is applying first.", c.id) }</p>
                    <yewi::Field label="Move the lease to">
                        <yewi::NativeSelect on_change={onchange} value={chosen.clone()} attrs={yewi::attrs! { "data-testid" => "steward-to" }}
                            options={candidates.iter().map(|h| (AttrValue::from(h.clone()), AttrValue::from(h.clone()))).collect::<std::rc::Rc<[_]>>()} />
                    </yewi::Field>
                </> }, false, None)
            }
        };
        html! {
            <Confirm title={title.clone()} confirm_label={title} {danger} type_to_confirm={typed} note=true busy={*busy}
                error={(*error).clone()} on_confirm={run.clone()} on_cancel={{ let ask = ask.clone(); Callback::from(move |_| ask.set(None)) }}>
                { body }
            </Confirm>
        }
    });

    let spec = info.as_ref().map(|i| i.spec.clone());
    let summary = crate::components::ui::facts_list(vec![
        (
            "Cluster",
            html! { <>
                { kind.to_string() }
                if let Some(d) = spec.as_ref().map(|s| s.description.clone()).filter(|d| !d.is_empty()) {
                    <span class="muted">{ format!(" · {d}") }</span>
                }
            </> },
        ),
        (
            "API",
            match spec.as_ref().and_then(|s| s.api.clone()) {
                Some(api) => html! { <span class="mono">{ api }</span> },
                None => html! { <span class="muted">{ "the executor's local default" }</span> },
            },
        ),
        (
            "Hosts",
            match spec.as_ref().and_then(|s| s.nodes.clone()) {
                Some(n) => html! { <code class="mono small">{ n }</code> },
                None => match spec.as_ref().and_then(|s| s.cluster.clone()) {
                    Some(parent) => {
                        html! { <>{ "part of " }<RouteLink to={Route::Cluster { id: parent.clone() }} classes="mono">{ parent }</RouteLink></> }
                    }
                    None if !status.machines.is_empty() => {
                        html! { <span>{ count(status.machines.len(), "machine", "machines") }{ ", as the cluster lists them" }</span> }
                    }
                    None => html! { <span class="muted">{ "none selected" }</span> },
                },
            },
        ),
        (
            "Steward",
            html! { <span data-testid="cluster-steward">
                { steward_cell(&status, &by_id, now) }
                { match (status.steward.is_some(), status.reachable) {
                    (true, Some(true)) => html! {
                        <span class="cell-sub muted" title={status.watched_at.map(timestamp)}>
                            { match status.watched_at {
                                Some(at) => format!("reaches the cluster · watched {}", relative(at, now)),
                                None => "reaches the cluster".to_owned(),
                            } }
                        </span>
                    },
                    // The cell says so already.
                    (true, Some(false)) => html! {
                        if let Some(e) = &status.reachable_error { <span class="cell-sub muted">{ e.clone() }</span> }
                    },
                    (true, None) => html! { <span class="cell-sub muted">{ "has not reported the cluster yet" }</span> },
                    (false, _) => html! {},
                } }
                if let Some(sel) = spec.as_ref().and_then(|s| s.executors.clone()) {
                    <span class="cell-sub">{ "chosen from " }<code class="mono small">{ sel }</code></span>
                }
            </span> },
        ),
        (
            "Applied",
            match &c.applied_revision {
                Some(r) => html! { <span class="mono" title={r.clone()}>{ commit(r) }</span> },
                None => html! { <span class="muted">{ "nothing yet" }</span> },
            },
        ),
        (
            "Groups",
            html! { <>{ for c.groups.iter().map(|g| html! { <Badge>{ g.clone() }</Badge> }) }</> },
        ),
        (
            "Workloads",
            html! { <>
                { format!("{} managed", status.workloads) }
                if let Some(ui) = spec.as_ref().and_then(|s| s.ui_base().map(str::to_owned)) {
                    { " · " }
                    <a href={ui} target="_blank" rel="noopener noreferrer">{ format!("open {kind}") }{ icons::external() }</a>
                }
            </> },
        ),
        (
            "Health read",
            html! { <span title={c.health_at.map(timestamp)}>{ relative_opt(c.health_at, now) }</span> },
        ),
        (
            "Drift checked",
            html! { <span title={c.drift_at.map(timestamp)} data-testid="drift-at">{ relative_opt(c.drift_at, now) }</span> },
        ),
    ]);

    let executors = html! {
        <div class="cluster-executors" data-testid="cluster-executors">
            <h3 class="subhead">{ "Can run its operations" }</h3>
            if d.executors.is_empty() {
                <p class="muted small">{ match spec.as_ref().and_then(|s| s.executors.clone()) {
                    Some(sel) => html! { <>{ "No active agent matches " }<code class="mono">{ sel }</code>{ ": nothing can apply its workloads or run its actions." }</> },
                    None => html! { "It declares no served_by selector: nothing can apply its workloads or run its actions." },
                } }</p>
            } else {
                <p class="muted small">{ "The agents its served_by selector matches. One holds its lease at a time: it watches the cluster and runs its workloads and actions." }</p>
                <ul class="cluster-executors__list">
                    { for d.executors.iter().map(|e| {
                        let host = by_id.get(e.as_str()).copied();
                        let online = host.is_some_and(|h| h.connection == Connection::Online);
                        let current = status.steward.as_deref() == Some(e.as_str());
                        html! {
                            <li data-host={e.clone()} data-online={online.to_string()}>
                                <crate::components::HostLink id={e.clone()} host={host.cloned()} {now} classes={classes!("mono")} />
                                if current { <Badge>{ "steward" }</Badge> }
                                if !online { <span class="muted small">{ "offline" }</span> }
                            </li>
                        }
                    }) }
                </ul>
                if admin && !candidates.is_empty() {
                    <Button small=true kind={Kind::Subtle} onclick={open(Ask::MoveSteward)}>{ "Move stewardship…" }</Button>
                }
            }
        </div>
    };
    let show_run = {
        let (picked, newest) = (picked.clone(), newest.clone());
        Callback::from(move |run: String| {
            picked.set((Some(&run) != newest.as_ref()).then_some(run));
            if let Some(el) = crate::util::window()
                .document()
                .and_then(|d| d.get_element_by_id("workloads"))
            {
                el.scroll_into_view();
            }
        })
    };
    let shown = (*picked).clone().or(newest.clone());

    html! {
        <div class="page page--wide" data-testid="cluster-page">
            <PageHead title={c.id.clone()} {subtitle} {actions} />
            <div class="grid grid--host">
                <Panel title="Summary" class="panel--sections">
                    { summary }
                    <NotesEditor id={c.id.clone()} notes={c.notes.clone()} admin={admin} on_saved={detail.reload.clone()} embedded=true />
                </Panel>
                <LabelsEditor detail={d.clone()} admin={admin} rollout_active={active.is_some()} on_saved={detail.reload.clone()}
                    aside={executors} />
            </div>
            if !d.drift.is_empty() {
                <DriftPanel target={c.id.clone()} drift={d.drift.clone()} {now} on_repair={admin.then(|| repairs.open.clone())}
                    subtitle="What differs from the revision applied here" />
            }
            if d.partial {
                <p class="muted" data-testid="partial">{ "This cluster has too many workloads to show what each one manages here. Open one under Workloads for that." }</p>
            }
            <ModulesPanel detail={d.clone()} cluster=true on_action={on_action.clone()} on_check_drift={on_check_drift.clone()} newest={newest.clone()} picked={(*picked).clone()}
                on_pause={admin.then(|| unit_pause.on_ask.clone())} reachable={can_act}
                on_pick={{ let picked = picked.clone(); Callback::from(move |run| picked.set(run)) }} />
            <Panel title="Recent runs">{ runs(&d, now, shown, &show_run) }</Panel>
            { dialog.unwrap_or_default() }
            { target_actions.dialog }
            { unit_pause.dialog }
            { repairs.dialog(&[]) }
        </div>
    }
}
