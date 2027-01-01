//! Rollout detail (design §10–§12): the pipeline, what the rollout changes
//! area by area ([`changes`]) with each target's own way through it
//! ([`target`]), and the operator decisions, offered to admins only. Every
//! timeline counts from the rollout's start (`T+2m`).

mod changes;
mod target;

use std::collections::BTreeMap;
use std::rc::Rc;

use buckle_api::{
    ApproveRequest, ContinueRequest, HostRolloutState, PlanGroup, RolloutDetail, RolloutEvent,
    RolloutHost, RolloutPhase, RolloutState, TargetKind,
};
use chrono::{DateTime, Utc};
use yew::prelude::*;
use yew_router::prelude::{use_location, use_navigator};

use crate::api::{self, ApiError};
use crate::app::{Route, use_auth};
use crate::components::revision::RevisionAsk;
use crate::components::ui::{Badge, Copyable, Note, NoteKind, StatusLine};
use crate::components::{
    Button, Changes, Commit, CommitCard, Confirm, ErrorState, Kind, Loading, MenuItem, PageHead,
    Panel, Pipeline, Refresh, RouteLink, SplitButton, TraceLink, secret_text, use_fleet,
    use_revision_actions, use_toast,
};
use crate::hooks::{use_debounced, use_fetch, use_live_value, use_now, use_rollout_runs};
use crate::logic::areas::areas;
use crate::logic::controls::{Decision, Standing, decisions, repairable, replan_label};
use crate::logic::fleet_plan::{fleet_tally, unit_label};
use crate::logic::format::{count, relative, rollout_label, short, since, timestamp};
use crate::logic::live::{apply_rollout, rollout_refetch_at};
use crate::logic::pipeline::{self, GateKind, GateState, layout};
use crate::logic::plan::approval_scope;
use crate::logic::tone::{Tone, rollout_finished};
use crate::logic::units;
use crate::store::use_live;

use changes::{ChangesPane, Shown};
use target::target_menu;

#[derive(Properties, PartialEq)]
pub struct Props {
    pub id: String,
}

/// What an approval is for: a phase, or one target of it alone.
#[derive(Clone, PartialEq)]
pub(crate) struct Scope {
    pub phase: String,
    pub target: Option<String>,
}

impl Scope {
    pub fn phase(phase: &str) -> Self {
        Scope {
            phase: phase.to_owned(),
            target: None,
        }
    }

    /// The approval `phase` wants: of the whole of it, or where all that
    /// waits is one stack, of that stack.
    fn wanted(phase: &RolloutPhase) -> Self {
        let mut waiting = phase
            .hosts
            .iter()
            .filter(|h| h.needs_approval && !finished_state(h.state) && !under_way(h.state));
        let target = match (waiting.next(), waiting.next()) {
            (Some(h), None) if h.kind == TargetKind::Stack => Some(units::key(h)),
            _ => None,
        };
        Scope {
            phase: phase.name.clone(),
            target,
        }
    }

    /// The target's name, else the phase's.
    fn name(&self) -> &str {
        match &self.target {
            Some(t) => units::stack_name(t),
            None => &self.phase,
        }
    }

    /// The hosts of `phase` it is about.
    fn hosts<'a>(&self, phase: &'a RolloutPhase) -> Vec<&'a RolloutHost> {
        let mut hosts = approval_hosts(phase);
        if let Some(t) = &self.target {
            hosts.retain(|h| units::key(h) == *t);
        }
        hosts
    }
}

/// The decision an open dialog is asking about.
#[derive(Clone, PartialEq)]
pub(crate) enum Ask {
    Approve(Scope),
    /// Confirmed: what for, and exactly the digests the dialog showed.
    Bind(Scope, Vec<String>),
    Reject,
    /// A rollout action (the API's), or `skip-phase`: resuming past failures.
    Action(&'static str),
    Host(&'static str, String),
    /// A phase's action (`expedite`) and the phase.
    Phase(&'static str, String),
    Continue(String, Vec<String>),
}

#[function_component(RolloutPage)]
pub fn rollout_page(props: &Props) -> Html {
    let now = use_now(5);
    let auth = use_auth();
    let location = use_location();
    // An address from elsewhere (`?targets=all`, of an earlier version) shows
    // what a bare one does.
    let shown = location
        .and_then(|l| l.query::<Shown>().ok())
        .unwrap_or_default();
    let on_show = {
        let (navigator, id) = (use_navigator(), props.id.clone());
        Callback::from(move |shown: Shown| {
            if let Some(n) = &navigator {
                let _ = n.replace_with_query(&Route::Rollout { id: id.clone() }, &shown);
            }
        })
    };
    let detail = use_fetch(
        props.id.clone(),
        |id| async move { api::rollout(&id).await },
    );
    // The rollout's id, which its live updates are matched on, once known:
    // the URL may name it instead (`/rollouts/word.word.word`).
    let id = detail
        .data
        .as_ref()
        .map(|d| d.1.summary.id.clone())
        .unwrap_or_else(|| props.id.clone());
    // The URL settles on the rollout's name (or its id, without one), once
    // the rollout it names has loaded: right after moving to another
    // rollout, the one before it is still held.
    {
        let navigator = use_navigator();
        let canonical = detail
            .data
            .as_ref()
            .map(|d| &d.1.summary)
            .filter(|s| s.id == props.id || s.name.as_deref() == Some(props.id.as_str()))
            .map(|s| Route::rollout(&s.id))
            .filter(|r| {
                *r != Route::Rollout {
                    id: props.id.clone(),
                }
            });
        let shown = shown.clone();
        use_effect_with(canonical, move |route| {
            if let (Some(route), Some(n)) = (route, navigator) {
                let _ = n.replace_with_query(route, &shown);
            }
            || ()
        });
    }
    // Host entries, the summary and timeline entries arrive on the stream
    // and are applied as they come. Phase states and approvals do not: when
    // the rollout itself changes, its detail is fetched again once the burst
    // of events has settled.
    let live = use_live_value(&detail, apply_rollout);
    let store = use_live();
    // The plans are fetched again with the detail: a host that plans (or
    // re-plans, as a retry does) after the page opened is otherwise missing
    // from the approval pane's scope, leaving nothing to approve.
    let plans = use_fetch(props.id.clone(), |id| async move {
        api::rollout_plans(&id).await
    });
    // Without plans yet (or after their fetch failed), only the rollout's
    // own changes count.
    let wanted = detail.data.as_ref().and_then(|d| {
        let (plans_at, known) = match &plans.data {
            Some(p) => (p.0, p.1.as_slice()),
            None => (store.log.seq, &[][..]),
        };
        rollout_refetch_at(
            &store.log,
            &id,
            d.0,
            plans_at,
            known.iter().map(|g| g.digest.as_str()),
        )
    });
    let settled = use_debounced(wanted, 1_500);
    {
        let (reload, reload_plans) = (detail.reload.clone(), plans.reload.clone());
        use_effect_with(settled, move |at| {
            if at.is_some() {
                reload.emit(());
                reload_plans.emit(());
            }
            || ()
        });
    }
    let (_, fleet) = use_fleet();
    // The rollout's commit as the revisions list has it (author, age).
    let revisions = use_fetch((), |_| async { api::revisions(0).await.map(|p| p.items) });
    let runs = use_rollout_runs(props.id.clone(), id.clone());
    // The area to open of itself: chosen once, so that the page does not
    // move under its reader as the rollout does.
    let first = use_mut_ref(|| None::<String>);
    let actions = use_rollout_actions(id.clone(), detail.set.clone());
    let revision_actions = use_revision_actions();
    let Some(d) = live else {
        return html! {
            <div class="page">
                <PageHead title={format!("Rollout {}", rollout_label(&props.id))} />
                { match &detail.error {
                    Some(e) => html! { <ErrorState error={e.clone()} retry={detail.reload.clone()} /> },
                    None => html! { <Loading label="Loading the rollout…" /> },
                } }
            </div>
        };
    };

    // The plans endpoint is the authority for diffs; the detail's copy stands
    // in until it has answered.
    let plan_groups: Vec<PlanGroup> = plans.value().cloned().unwrap_or_else(|| d.plans.clone());
    let hosts: BTreeMap<String, _> = fleet
        .as_ref()
        .map(|f| f.targets().map(|h| (h.id.clone(), h.clone())).collect())
        .unwrap_or_default();
    let open = actions.open.clone();

    let s = &d.summary;
    let admin = auth.is_admin();
    let finished = rollout_finished(s.state);
    let pipeline = layout(&d);
    let wanting = wanting_approval(&pipeline);
    let next = next_approval(&wanting).filter(|_| !finished);

    let subtitle = html! { <>
        if let Some(a) = &s.action {
            <p class="rollout-action" data-testid="rollout-action">
                <Badge>{ "action" }</Badge>{ " " }
                <span class="strong">{ a.label.clone() }</span>{ " " }
                <Badge mono=true>{ format!("{}/{}", a.module, a.action) }</Badge>
                <span class="muted">{ match &a.selector {
                    Some(sel) => format!(" on the targets {sel} matches, through the phases of {}", short(&s.revision)),
                    None => format!(" on every target offering it, through the phases of {}", short(&s.revision)),
                } }</span>
            </p>
        } else {
            if let Some(scope) = &s.repair {
                <p class="rollout-action" data-testid="rollout-repair">
                    <Badge>{ "repair" }</Badge>{ " " }
                    <span class="strong">{ scope.to_string() }</span>
                    <span class="muted">{ " goes back to what this revision says" }</span>
                </p>
            }
            <CommitCard commit={Commit::of_rollout(s, revisions.value().map(|v| v.as_slice()).unwrap_or(&[]))}
                link=false body=true boxed=true {now} />
        }
        <div class="rollout-meta">
            <StatusLine of={s.standing.clone()} />
            if let Some(f) = &d.fleet { <Changes tally={fleet_tally(f)} /> }
            <span class="muted">{ format!("{} · started {}", s.triggered_by, relative(s.started_at, now)) }</span>
            if let Some(f) = s.finished_at { <span class="muted">{ format!("finished {}", relative(f, now)) }</span> }
            // Where it waits for just this approval, its status says so; whoever
            // cannot give it still learns who can.
            if let Some(p) = next.filter(|_| !admin || s.state != RolloutState::AwaitingApproval) {
                <span class="approval-wanted tone-info" data-testid="approval-wanted"
                    title={(!admin).then_some("Approving needs an administrator (admin_acl).")}>{ approval_wanted(&d, p, &plan_groups) }</span>
            }
            <TraceLink id={s.trace_id.clone()} url={s.trace_url.clone()} />
            if s.name.is_some() { <Copyable text={s.id.clone()} label={format!("{}…", short(&s.id))} /> }
        </div>
    </> };

    let head_actions = html! { <>
        <Refresh loading={detail.loading} reload={{ let (a, b) = (detail.reload.clone(), plans.reload.clone()); Callback::from(move |_| { a.emit(()); b.emit(()); }) }} />
        if admin && let Some(p) = next { { approve_button(&d, p, &plan_groups, &open) } }
        if admin { { controls(&d, None, &open) } }
        if admin { { repair_control(&d.summary, revisions.value().map(|v| v.as_slice()).unwrap_or(&[]), &revision_actions.open) } }
    </> };

    // A link may name a target the rollout does not have.
    let shown = Shown {
        target: shown.target.filter(|t| {
            d.phases
                .iter()
                .flat_map(|p| &p.hosts)
                .any(|h| units::key(h) == *t)
        }),
        ..shown
    };
    let names: Vec<&str> = wanting.iter().map(|p| p.name.as_str()).collect();
    let areas = Rc::new(areas(&d, &runs, &names));
    let opened = shown
        .area
        .clone()
        .filter(|a| areas.get(a).is_some())
        .or_else(|| {
            let mut first = first.borrow_mut();
            if first.as_ref().is_none_or(|a| areas.get(a).is_none()) {
                *first = areas.first().map(|a| a.name.clone());
            }
            first.clone()
        });
    // An area that was picked, or the target that was, stands out in the
    // pipeline from what it does not concern.
    let picked = shown
        .area
        .as_ref()
        .filter(|_| shown.target.is_none())
        .and_then(|a| areas.get(a));
    let highlight = match &shown.target {
        Some(t) => Some(vec![t.clone()]),
        None => picked.map(|a| a.targets.iter().map(|(t, _)| t.clone()).collect()),
    };
    let on_pick = {
        let (on_show, shown) = (on_show.clone(), shown.clone());
        Callback::from(move |key: String| {
            let same = shown.target.as_ref() == Some(&key);
            if !same {
                reveal_changes();
            }
            on_show.emit(Shown {
                target: (!same).then_some(key),
                ..shown.clone()
            });
        })
    };
    let target_actions = (admin && !finished).then(|| {
        let (d, open) = (d.clone(), open.clone());
        Callback::from(move |h: RolloutHost| target_menu(&d, &h, &open))
    });

    let dialog = actions.dialog(&d, &plan_groups);

    html! {
        <div class="page page--wide">
            <PageHead title={format!("Rollout {}", rollout_label(&s.id))} {subtitle} actions={head_actions} />
            // Why it is paused is in its status line above.
            if let Some(reason) = s.pause_reason.as_ref().filter(|_| admin || s.state != RolloutState::Paused) {
                <yewi::Banner tone={if s.state == RolloutState::Paused { yewi::Tone::Warn } else { yewi::Tone::Info }}>
                    if s.state != RolloutState::Paused {
                        <strong>{ "Stopped: " }</strong>{ reason.clone() }
                    } else {
                        <span>{ if failed(&d).is_empty() {
                            "Resume, roll back or abort the rollout."
                        } else {
                            "Retry what failed once its cause is fixed, act on each from its card in the pipeline, or skip this phase, roll back or abort the rollout."
                        } }</span>
                    }
                </yewi::Banner>
            }
            if let Some(by) = s.superseded_by.as_ref().filter(|_| s.state == RolloutState::Skipped) {
                <yewi::Banner>
                    <strong>{ "Skipped: " }</strong>{ "rollout " }<RouteLink to={Route::rollout(by)}>{ rollout_label(by) }</RouteLink>
                    { " of a newer revision superseded this one while it was queued, so it never started." }
                </yewi::Banner>
            }
            <Panel title="Pipeline" subtitle={if let Some(t) = &shown.target {
                format!("{}, selected below", unit_label(t))
            } else if let Some(a) = picked {
                match a.targets.len() {
                    1 => format!("The target {} changes", a.name),
                    n => format!("The {n} targets {} changes", a.name),
                }
            } else {
                let all = || d.phases.iter().flat_map(|p| &p.hosts);
                let workloads = all().filter(|h| units::is_placement(h)).count();
                let clusters = all().filter(|h| h.kind == TargetKind::Cluster && h.workload.is_none()).count();
                let stacks = all().filter(|h| h.kind == TargetKind::Stack).count();
                let hosts = all().count() - workloads - clusters - stacks;
                let mut parts = vec![count(hosts, "host", "hosts")];
                if workloads > 0 { parts.push(count(workloads, "workload", "workloads")); }
                if stacks > 0 { parts.push(count(stacks, "stack", "stacks")); }
                if clusters > 0 { parts.push(count(clusters, "cluster", "clusters")); }
                let unchanged = all().filter(|h| units::unchanged(h)).count();
                let mut line = format!("{} in {} stages · {}/{} done", parts.join(", "), d.phases.len(), s.hosts_done, s.hosts_total);
                if unchanged > 0 { line.push_str(&format!(" · {unchanged} unchanged")); }
                let alone: u32 = d.phases.iter().map(|p| p.unchanged).sum();
                if alone > 0 { line.push_str(&format!(" · {} left alone", count(alone as usize, "unit", "units"))); }
                line
            }}>
                <Pipeline detail={d.clone()} {fleet} runs={runs.clone()} {highlight}
                    selected={shown.target.clone().map(AttrValue::from)} {on_pick} actions={target_actions} {now} />
            </Panel>
            <Panel title="Changes" id="changes">
                <ChangesPane detail={d.clone()} {areas} {runs} {hosts} plans={plan_groups.clone()} {shown} open={opened} {on_show}
                    admin={admin && !finished} on_ask={open.clone()} on_run={actions.now.clone()} {now} />
            </Panel>
            <Panel title="Timeline" subtitle="Rollout and phase transitions">
                { timeline(d.events.iter().filter(|e| e.host.is_none()).collect(), s.started_at) }
            </Panel>
            { dialog }
            { revision_actions.dialog(&[]) }
        </div>
    }
}

/// Repair, for the latest finished rollout of the stable revision: what was
/// changed outside Buckle goes back to it.
fn repair_control(
    s: &buckle_api::RolloutSummary,
    revisions: &[buckle_api::RevisionSummary],
    open: &Callback<RevisionAsk>,
) -> Html {
    let rev = revisions.iter().find(|r| r.id == s.revision);
    if !repairable(s, rev) {
        return html! {};
    }
    let open = open.clone();
    let items = vec![
        MenuItem::new(
            "Repair…",
            Callback::from(move |_: MouseEvent| open.emit(RevisionAsk::Repair(Default::default()))),
        )
        .title("Put everything that was changed outside Buckle back to this revision"),
    ];
    html! {
        <SplitButton {items} menu_label="More rollout actions" testid="rollout-controls" />
    }
}

/// The decisions an operator can take on a rollout, and the dialog that
/// confirms the one asked about: shared by this page and the Overview's
/// latest rollout card.
pub(crate) struct RolloutActions {
    ask: Option<Ask>,
    busy: bool,
    error: Option<String>,
    pub open: Callback<Ask>,
    /// Runs a decision at once, without a dialog (a re-plan from an error).
    pub now: Callback<Ask>,
    close: Callback<()>,
    run: Callback<(Ask, String)>,
}

impl RolloutActions {
    /// The open dialog, if one is.
    pub fn dialog(&self, d: &RolloutDetail, plans: &[PlanGroup]) -> Html {
        self.ask
            .as_ref()
            .map(|a| {
                dialog(
                    a,
                    d,
                    plans,
                    self.busy,
                    self.error.clone(),
                    &self.run,
                    &self.close,
                )
            })
            .unwrap_or_default()
    }
}

/// Runs a confirmed decision on rollout `id`, hands the rollout it answers
/// with to `set`, and says how it went.
#[hook]
pub(crate) fn use_rollout_actions(id: String, set: Callback<RolloutDetail>) -> RolloutActions {
    let toast = use_toast();
    let ask = use_state(|| None::<Ask>);
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);

    let open = {
        let (ask, error) = (ask.clone(), error.clone());
        Callback::from(move |a: Ask| {
            error.set(None);
            ask.set(Some(a));
        })
    };
    let close = {
        let ask = ask.clone();
        Callback::from(move |_| ask.set(None))
    };
    // `in_dialog`: the decision was confirmed in a dialog, which shows how
    // it failed; otherwise a toast does.
    let send = {
        let (busy, error, ask, set, toast) = (
            busy.clone(),
            error.clone(),
            ask.clone(),
            set.clone(),
            toast.clone(),
        );
        let id = id.clone();
        Callback::from(move |(what, note, in_dialog): (Ask, String, bool)| {
            let (busy, error, ask, set, toast, id) = (
                busy.clone(),
                error.clone(),
                ask.clone(),
                set.clone(),
                toast.clone(),
                id.clone(),
            );
            let label = rollout_label(&id);
            busy.set(true);
            wasm_bindgen_futures::spawn_local(async move {
                let (result, done): (Result<RolloutDetail, ApiError>, String) = match &what {
                    Ask::Approve(_) => return,
                    Ask::Bind(scope, digests) => (
                        api::approve(
                            &id,
                            &ApproveRequest {
                                phase: scope.phase.clone(),
                                plan_digests: digests.clone(),
                                target: scope.target.clone(),
                                note,
                            },
                        )
                        .await,
                        format!(
                            "Approved {}: {} bound.",
                            scope.name(),
                            count(digests.len(), "plan", "plans")
                        ),
                    ),
                    Ask::Reject => (
                        api::reject(&id, &note).await,
                        format!("Rollout {label} rejected."),
                    ),
                    Ask::Action(action) => (
                        api::rollout_action(
                            &id,
                            if *action == "skip-phase" {
                                "resume"
                            } else {
                                action
                            },
                            &note,
                        )
                        .await,
                        format!("Rollout {label}: {action} sent."),
                    ),
                    Ask::Host(action, host) => (
                        // Redeploying a host that is done force applies it again.
                        api::rollout_host_action(
                            &id,
                            host,
                            if *action == "redeploy" {
                                "force"
                            } else {
                                action
                            },
                            &note,
                        )
                        .await,
                        format!("{host}: {action} sent."),
                    ),
                    Ask::Phase(action, phase) => (
                        api::rollout_phase_action(&id, phase, action, &note).await,
                        format!("{phase}: {action} sent."),
                    ),
                    Ask::Continue(host, checks) => (
                        api::continue_host(
                            &id,
                            host,
                            &ContinueRequest {
                                waive_checks: checks.clone(),
                                note,
                            },
                        )
                        .await,
                        format!("{host}: continuing with {} waived.", checks.join(", ")),
                    ),
                };
                busy.set(false);
                match result {
                    Ok(detail) => {
                        set.emit(detail);
                        ask.set(None);
                        toast.ok(done);
                    }
                    Err(e) => {
                        let message = e.to_string();
                        if e.is_forbidden() {
                            toast.error(format!("Not permitted: {message}"));
                        } else if !in_dialog {
                            toast.error(message.clone());
                        }
                        error.set(Some(message));
                    }
                }
            });
        })
    };

    let run = send.reform(|(a, note): (Ask, String)| (a, note, true));
    let now = send.reform(|a: Ask| (a, String::new(), false));
    RolloutActions {
        ask: (*ask).clone(),
        busy: *busy,
        error: (*error).clone(),
        open,
        now,
        close,
        run,
    }
}

/// The rollout-wide decisions for its state as one split button: approve
/// the phase waiting for it (`approve`, once it has plans to bind), else
/// pause, retry or resume, with the rest behind its menu. Nothing once it
/// has finished.
pub(crate) fn controls(
    detail: &RolloutDetail,
    approve: Option<&str>,
    open: &Callback<Ask>,
) -> Html {
    let standing = Standing {
        failed: failed(detail).len(),
        baking: baking(detail).len(),
        no_rollback: !detail.summary.of_commit(),
    };
    let Some(d) = decisions(detail.summary.state, approve, standing) else {
        return html! {};
    };
    let ask = |d: &Decision| {
        let (o, a) = (open.clone(), ask_for(d));
        Callback::from(move |_: MouseEvent| o.emit(a.clone()))
    };
    let item = |d: &Decision| {
        let kind = match d {
            Decision::Approve(_) | Decision::Resume | Decision::Retry => Kind::Primary,
            d if d.destructive() => Kind::Danger,
            _ => Kind::Default,
        };
        MenuItem::new(d.label(), ask(d)).kind(kind)
    };
    let items: Vec<MenuItem> = std::iter::once(&d.primary)
        .chain(&d.menu)
        .map(item)
        .collect();
    html! {
        <SplitButton {items} menu_label="More rollout actions" testid="rollout-controls" />
    }
}

/// The active rollout (`active`) when it wants an approval for a phase that
/// holds `target`: a host or cluster page puts reviewing it first.
#[hook]
pub(crate) fn use_approval_wanted(active: Option<String>, target: String) -> Option<String> {
    let rollout = use_fetch(active.clone(), |id| async move {
        match id {
            Some(id) => api::rollout(&id).await.map(Some),
            None => Ok(None),
        }
    });
    let live = use_live_value(&rollout, |d: &mut Option<RolloutDetail>, e| {
        if let Some(d) = d {
            apply_rollout(d, e)
        }
    });
    let d = live
        .flatten()
        .filter(|d| Some(&d.summary.id) == active.as_ref())?;
    let pipeline = layout(&d);
    wanting_approval(&pipeline)
        .iter()
        .any(|p| p.hosts.iter().any(|h| h.host == target))
        .then(|| d.summary.id.clone())
}

fn ask_for(d: &Decision) -> Ask {
    match d {
        Decision::Approve(phase) => Ask::Approve(Scope::phase(phase)),
        Decision::Reject => Ask::Reject,
        Decision::Pause => Ask::Action("pause"),
        Decision::Resume => Ask::Action("resume"),
        Decision::Retry => Ask::Action("retry"),
        Decision::SkipPhase => Ask::Action("skip-phase"),
        Decision::Expedite => Ask::Action("expedite"),
        Decision::Rollback => Ask::Action("rollback"),
        Decision::Abort => Ask::Action("abort"),
    }
}

/// The rollout's units (hosts and placements) in `state`.
fn hosts_in(d: &RolloutDetail, state: HostRolloutState) -> Vec<&RolloutHost> {
    d.phases
        .iter()
        .flat_map(|p| &p.hosts)
        .filter(|h| h.state == state)
        .collect()
}

/// The failed units a rollout-wide retry re-plans.
pub(crate) fn failed(d: &RolloutDetail) -> Vec<&RolloutHost> {
    hosts_in(d, HostRolloutState::Failed)
}

fn baking(d: &RolloutDetail) -> Vec<&RolloutHost> {
    hosts_in(d, HostRolloutState::Baking)
}

/// Phases an approval is wanted for: reached and waiting, or gated and not
/// yet approved, or holding hosts whose plan changed since.
pub(crate) fn wanting_approval<'a>(pipeline: &pipeline::Pipeline<'a>) -> Vec<&'a RolloutPhase> {
    pipeline
        .stages
        .iter()
        .filter(|st| {
            st.gate.kind == GateKind::Approval
                && (st.gate.state == GateState::AwaitingApproval
                    || (st.gate.state == GateState::Waiting && st.phase.approved_by.is_none())
                    || st
                        .hosts()
                        .any(|h| h.needs_approval && !finished_state(h.state)))
                && st.counts.total > 0
        })
        .map(|st| st.phase)
        .collect()
}

fn finished_state(s: HostRolloutState) -> bool {
    matches!(
        s,
        HostRolloutState::Healthy | HostRolloutState::Skipped | HostRolloutState::RolledBack
    )
}

/// The hosts of a phase an approval concerns: before the first approval,
/// every host not yet finished nor under way; after it, those whose plan
/// changed since, those held at a failing baseline and those still without a
/// plan. Unchanged hosts count too: the approval gates the phase, not only
/// its changes, and must cover every plan in it.
fn approval_hosts(phase: &RolloutPhase) -> Vec<&RolloutHost> {
    let approved = phase.approved_by.is_some();
    phase
        .hosts
        .iter()
        .filter(|h| !finished_state(h.state) && !under_way(h.state))
        .filter(|h| !approved || h.needs_approval || h.plan_digest.is_none())
        .collect()
}

/// Applying or past it: nothing left to approve.
fn under_way(s: HostRolloutState) -> bool {
    matches!(
        s,
        HostRolloutState::Applying | HostRolloutState::Rebooting | HostRolloutState::Baking
    )
}

/// The targets an approval covers that already fail checks before the
/// rollout touches them, with those checks: approving accepts them as their
/// starting state, so they proceed and only regressions hold them.
fn failing_baselines(hosts: &[&RolloutHost]) -> Vec<String> {
    hosts
        .iter()
        .filter(|h| !h.baseline_failing.is_empty())
        .map(|h| format!("{} ({})", units::key(h), h.baseline_failing.join(", ")))
        .collect()
}

/// Whether there is a plan an approval of `scope` would bind.
fn has_plans(scope: &Scope, phase: &RolloutPhase, plans: &[PlanGroup]) -> bool {
    !approval_scope(&scope.hosts(phase), plans)
        .digests
        .is_empty()
}

/// The phases before `phase` that have not finished: an approval gate keeps
/// a change from rolling out blind, so a phase is approved only once these
/// are done (the server refuses it until then).
pub(crate) fn earlier_running<'a>(d: &'a RolloutDetail, phase: &RolloutPhase) -> Vec<&'a str> {
    let index = d
        .phases
        .iter()
        .position(|p| p.name == phase.name)
        .unwrap_or(0);
    d.phases[..index]
        .iter()
        .filter(|p| {
            !matches!(
                p.state,
                buckle_api::PhaseState::Done | buckle_api::PhaseState::Skipped
            )
        })
        .map(|p| p.name.as_str())
        .collect()
}

/// The phase an approval is for next: the one the rollout waits on, else
/// the first that wants one.
pub(crate) fn next_approval<'a>(wanting: &[&'a RolloutPhase]) -> Option<&'a RolloutPhase> {
    wanting
        .iter()
        .find(|p| p.state == buckle_api::PhaseState::AwaitingApproval)
        .or(wanting.first())
        .copied()
}

/// Whether `phase` can be approved now: the phases before it have finished
/// and it has plans to bind.
pub(crate) fn phase_approvable(
    d: &RolloutDetail,
    phase: &RolloutPhase,
    plans: &[PlanGroup],
) -> bool {
    why_not_approvable(d, phase, &Scope::phase(&phase.name), plans).is_none()
}

/// Why `phase` cannot be approved yet, or `None` when it can.
fn why_not_approvable(
    d: &RolloutDetail,
    phase: &RolloutPhase,
    scope: &Scope,
    plans: &[PlanGroup],
) -> Option<String> {
    let running = earlier_running(d, phase);
    if !running.is_empty() {
        Some(format!(
            "{} can be approved once {} {} finished.",
            scope.name(),
            running.join(", "),
            if running.len() == 1 { "has" } else { "have" }
        ))
    } else if !has_plans(scope, phase, plans) {
        Some("No plans to approve yet.".to_string())
    } else {
        None
    }
}

/// The approval that `phase` wants, beside the rollout's other actions:
/// disabled, and saying why, until it can be given.
fn approve_button(
    d: &RolloutDetail,
    phase: &RolloutPhase,
    plans: &[PlanGroup],
    open: &Callback<Ask>,
) -> Html {
    let scope = Scope::wanted(phase);
    let why_not = why_not_approvable(d, phase, &scope, plans);
    let title = why_not
        .clone()
        .unwrap_or_else(|| format!("Review what {} binds and approve it", scope.name()));
    let label = format!("Approve {}…", scope.name());
    let open = open.clone();
    html! {
        <span {title} data-testid="approve-phase">
            <Button kind={Kind::Primary} disabled={why_not.is_some()}
                onclick={Callback::from(move |_: MouseEvent| open.emit(Ask::Approve(scope.clone())))}>
                { label }
            </Button>
        </span>
    }
}

/// Brings what opened into view where little of it shows, so that a
/// target picked in the pipeline is seen to open (on a phone, say).
fn reveal_changes() {
    let window = crate::util::window();
    let height = window
        .inner_height()
        .ok()
        .and_then(|h| h.as_f64())
        .unwrap_or_default();
    if let Some(el) = window
        .document()
        .and_then(|d| d.get_element_by_id("changes-pane"))
        && height - el.get_bounding_client_rect().top() < 220.0
    {
        el.scroll_into_view();
    }
}

/// What the rollout wants of its operator, for its status line.
fn approval_wanted(d: &RolloutDetail, phase: &RolloutPhase, plans: &[PlanGroup]) -> String {
    let running = earlier_running(d, phase);
    let scope = Scope::wanted(phase);
    let name = scope.name();
    if !running.is_empty() {
        let is = if running.len() == 1 { "is" } else { "are" };
        format!(
            "{name} needs approval once {} {is} done",
            running.join(", ")
        )
    } else if !has_plans(&scope, phase, plans) {
        format!("{name} needs approval once it has planned")
    } else {
        format!("{name} needs approval")
    }
}

/// The most warnings an approval lists.
const MAX_WARNINGS: usize = 5;

/// What the plans an approval binds warn of, each said once.
fn plan_warnings<'a>(plans: impl Iterator<Item = &'a PlanGroup>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in plans
        .filter_map(|g| g.plan.as_ref())
        .flat_map(|p| &p.warnings)
    {
        if !out.contains(w) {
            out.push(w.clone());
        }
    }
    out
}

fn dialog(
    ask: &Ask,
    d: &RolloutDetail,
    plans: &[PlanGroup],
    busy: bool,
    error: Option<String>,
    run: &Callback<(Ask, String)>,
    close: &Callback<()>,
) -> Html {
    let confirm = {
        let (run, ask) = (run.clone(), ask.clone());
        Callback::from(move |note: String| run.emit((ask.clone(), note)))
    };
    let name = rollout_label(&d.summary.id);
    match ask {
        Ask::Bind(..) => html! {},
        Ask::Approve(what) => {
            let Some(phase) = d.phases.iter().find(|p| p.name == what.phase) else {
                return html! {};
            };
            let concerned = what.hosts(phase);
            let scope = approval_scope(&concerned, plans);
            // What is sent is what this dialog shows: if the plans change
            // while it is open, it redraws with the new digests.
            let confirm = {
                let (run, bind) = (run.clone(), Ask::Bind(what.clone(), scope.digests.clone()));
                Callback::from(move |note: String| run.emit((bind.clone(), note)))
            };
            let covered: Vec<&RolloutHost> = concerned
                .iter()
                .copied()
                .filter(|h| scope.hosts.contains(&units::key(h)))
                .collect();
            let targets = units::tally(&covered, "", false);
            let phase_name = &phase.name;
            let (confirm_label, approves) = match &what.target {
                Some(_) => (
                    format!("Approve {}", what.name()),
                    format!("This approves the plan of {} in {phase_name}.", what.name()),
                ),
                None => (
                    format!("Approve {targets}"),
                    format!(
                        "This approves {} on {targets} in {phase_name}.",
                        count(scope.digests.len(), "distinct plan", "distinct plans")
                    ),
                ),
            };
            let names: Vec<String> = scope.hosts.iter().map(|t| unit_label(t)).collect();
            let failing = failing_baselines(&concerned);
            let warnings = plan_warnings(scope.groups.iter().filter_map(|i| plans.get(*i)));
            // A stack has none: what it deletes is in its plan.
            let removals = match scope.removals {
                0 => String::new(),
                n => format!(", including {}", count(n, "removal", "removals")),
            };
            let ack = (scope.destructive > 0).then(|| {
                AttrValue::from(format!(
                    "I have reviewed the {} destructive {}{}.",
                    scope.destructive,
                    if scope.destructive == 1 {
                        "step"
                    } else {
                        "steps"
                    },
                    removals,
                ))
            });
            html! {
                <Confirm title={format!("Approve {} of rollout {name}", what.name())} {confirm_label}
                    acknowledge={ack} note=true note_placeholder="Why this is safe to go ahead"
                    {busy} {error} on_confirm={confirm} on_cancel={close.clone()}>
                    <p>{ approves }</p>
                    <ul class="confirm__facts" data-testid="approval-summary">
                        <li><strong>{ targets }</strong>{ ": " }<span class="mono">{ names.join(", ") }</span></li>
                        <li><strong>{ scope.changes }</strong>{ if scope.digests.len() == 1 { " changes" } else { " changes across the distinct plans" } }</li>
                        <li class={classes!((scope.destructive > 0).then_some("text-danger"))}>
                            <strong>{ scope.destructive }</strong>{ if scope.destructive == 1 { " destructive step" } else { " destructive steps" } }{ removals.clone() }
                        </li>
                        <li>{ "Binds digests " }{ for scope.digests.iter().map(|g| html! { <code class="mono">{ format!("{} ", short(g)) }</code> }) }</li>
                    </ul>
                    if !failing.is_empty() {
                        <Note kind={NoteKind::Warn} testid="approval-baseline">
                            { format!("Already failing before this rollout: {}. Approving accepts these checks as {} starting state: {} instead of being held, and only checks that start failing count against {}.",
                                failing.join("; "),
                                if failing.len() == 1 { "its" } else { "their" },
                                if failing.len() == 1 { "it proceeds" } else { "they proceed" },
                                if failing.len() == 1 { "it" } else { "them" }) }
                        </Note>
                    }
                    if !warnings.is_empty() {
                        <Note kind={NoteKind::Warn} testid="approval-warnings">
                            { for warnings.iter().take(MAX_WARNINGS).map(|w| html! { <span class="confirm__warning">{ secret_text(w) }</span> }) }
                            if warnings.len() > MAX_WARNINGS { <span class="muted">{ format!("and {} more", warnings.len() - MAX_WARNINGS) }</span> }
                        </Note>
                    }
                    if !scope.without_plan.is_empty() {
                        <p class="muted">{ format!("Not covered (no plan yet): {}.", scope.without_plan.join(", ")) }</p>
                    }
                    <p class="muted small">{ "The approval binds these digests: an agent refuses to apply any other plan, and a target whose plan changes asks again." }</p>
                </Confirm>
            }
        }
        Ask::Reject => html! {
            <Confirm title={format!("Reject rollout {name}")} confirm_label="Reject rollout" danger=true note_required=true
                note_placeholder="What is wrong with these plans"
                type_to_confirm={AttrValue::from(name.clone())} {busy} {error} on_confirm={confirm} on_cancel={close.clone()}>
                <p>{ "Rejecting ends the rollout here: nothing in the waiting phase is applied, and the rollout is recorded as aborted with your reason. Hosts updated in earlier phases keep the new revision until a later rollout or a rollback changes them." }</p>
            </Confirm>
        },
        Ask::Action(action) => {
            let (failed, baking) = (failed(d), baking(d));
            let phase = d
                .summary
                .current_phase
                .clone()
                .unwrap_or_else(|| "the phase".into());
            let (title, label, danger, body, typed) = match *action {
                "pause" => ("Pause", "Pause rollout", false, "Nothing new starts while paused; hosts mid-apply finish their apply.".to_string(), None),
                "resume" => ("Resume", "Resume rollout", false, "The rollout carries on from where it paused.".to_string(), None),
                "retry" => ("Retry", "Retry", false, format!(
                    "Re-plans and re-applies {}; the same checks apply, and anything whose plan changed asks for approval again. A rollout paused on these failures carries on once they are cleared.",
                    units::tally(&failed, "failed", true)), None),
                "skip-phase" => ("Skip this phase of", "Skip this phase", true, format!(
                    "Accepts {} in {phase} as failures and carries on to the next phase without them. They stay failed in this rollout until each is retried.",
                    units::tally(&failed, "failed", false)), None),
                "expedite" => ("Expedite", "Expedite rollout", true, format!(
                    "Counts {} as baked now, without waiting out the rest of the bake window. Anything whose checks are failing keeps baking.",
                    units::tally(&baking, "baking", true)), None),
                "rollback" => ("Roll back", "Roll back", true, format!(
                    "Applies the previous stable revision to everything this rollout updated ({}), newest phase first. Rolling back is applying, including removal of what this revision added; an irreversible task rolls back only as far as its kind can.",
                    units::tally(&updated(d), "", false)), Some(name.clone())),
                _ => ("Abort", "Abort rollout", true, "Stops the rollout where it is, with its state recorded. Hosts already updated keep the new revision.".to_string(), Some(name.clone())),
            };
            html! {
                <Confirm title={format!("{title} rollout {name}")} confirm_label={label} {danger} note=true
                    type_to_confirm={typed.map(AttrValue::from)} {busy} {error} on_confirm={confirm} on_cancel={close.clone()}>
                    <p>{ body }</p>
                </Confirm>
            }
        }
        Ask::Host(action, host) => {
            let retry_label = d
                .phases
                .iter()
                .flat_map(|p| &p.hosts)
                .find(|h| units::key(h) == *host)
                .map(|h| replan_label(h.state, h.plan_digest.is_some()))
                .unwrap_or("Re-plan");
            let (label, danger, body) = match *action {
                "retry" => (
                    retry_label,
                    false,
                    "Plans the host again as it stands. A host that failed, was held or skipped is then re-applied with the same checks; one still waiting to apply keeps its place and its plan asks for approval again if it changed.",
                ),
                "expedite" => (
                    "Expedite",
                    true,
                    "Counts the host as baked now, without waiting out the rest of its bake window. Refused while one of its checks is failing.",
                ),
                "redeploy" => (
                    "Redeploy",
                    false,
                    "Applies the host's plan again now, without approval or a digest check, then bakes it like any other host. Use it to re-run a deploy that already finished. Your note is recorded in the audit log.",
                ),
                "force" => (
                    "Force apply",
                    true,
                    "Applies whatever the host plans right now, without approval, a digest check or a passing baseline. Use it to re-run a plan, to run one on a host that failed it, or when the plan keeps changing between attempts. Your note is recorded in the audit log.",
                ),
                _ => (
                    "Skip",
                    true,
                    "Excludes the host from this rollout; it converges later as a straggler or with the next rollout.",
                ),
            };
            let confirm_label = format!("{label} {host}");
            html! {
                <Confirm title={format!("{label} {host}")} {confirm_label} {danger} note=true
                    note_placeholder={if *action == "skip" { "Reason (recorded with the skip)" } else { "" }}
                    {busy} {error} on_confirm={confirm} on_cancel={close.clone()}>
                    <p>{ body }</p>
                </Confirm>
            }
        }
        Ask::Phase(_, phase) => {
            let baking: Vec<String> = d
                .phases
                .iter()
                .filter(|p| p.name == *phase)
                .flat_map(|p| &p.hosts)
                .filter(|h| h.state == HostRolloutState::Baking)
                .map(units::key)
                .collect();
            html! {
                <Confirm title={format!("Expedite {phase}")} confirm_label={format!("Expedite {phase}")} danger=true note=true
                    {busy} {error} on_confirm={confirm} on_cancel={close.clone()}>
                    <p>{ format!(
                        "Counts {} in {phase} ({}) as baked now, without waiting out the rest of their bake windows. A host whose checks are failing keeps baking.",
                        count(baking.len(), "baking host", "baking hosts"), baking.join(", ")) }</p>
                </Confirm>
            }
        }
        Ask::Continue(host, checks) => html! {
            <Confirm title={format!("Continue {host} with checks waived")} confirm_label={format!("Waive {} and continue", count(checks.len(), "check", "checks"))}
                danger=true note=true acknowledge={AttrValue::from("I understand these checks still run and report, but no longer count for this host in this rollout.")}
                {busy} {error} on_confirm={confirm} on_cancel={close.clone()}>
                <p>{ "Retries the host with these failing checks waived, so the run proceeds past the unit and finishes the rest:" }</p>
                <ul class="confirm__facts">{ for checks.iter().map(|c| html! { <li class="mono">{ c.clone() }</li> }) }</ul>
            </Confirm>
        },
    }
}

fn updated(d: &RolloutDetail) -> Vec<&RolloutHost> {
    d.phases
        .iter()
        .flat_map(|p| &p.hosts)
        .filter(|h| {
            matches!(
                h.state,
                HostRolloutState::Healthy
                    | HostRolloutState::Baking
                    | HostRolloutState::Rebooting
                    | HostRolloutState::Applying
                    | HostRolloutState::Failed
            )
        })
        .collect()
}

/// The rollout's own events, newest first, each at its time from the start.
fn timeline(events: Vec<&RolloutEvent>, t0: DateTime<Utc>) -> Html {
    if events.is_empty() {
        return html! { <p class="muted">{ "No events yet." }</p> };
    }
    html! {
        <ol class="timeline">
            { for events.into_iter().rev().map(|e| html! {
                <li class={classes!("timeline__item", tone_of_event(&e.kind).class())}>
                    <time class="timeline__at mono" datetime={e.at.to_rfc3339()} title={timestamp(e.at)}>{ since(e.at, t0) }</time>
                    <span class="timeline__kind mono">{ e.kind.clone() }</span>
                    <span class="timeline__message">{ e.message.clone() }</span>
                    if let Some(a) = &e.actor { <span class="timeline__actor muted">{ a.clone() }</span> }
                </li>
            }) }
        </ol>
    }
}

fn tone_of_event(kind: &str) -> Tone {
    if kind.contains("fail") || kind.contains("abort") || kind.contains("rollback") {
        Tone::Danger
    } else if kind.contains("held")
        || kind.contains("paused")
        || kind.contains("check_failing")
        || kind.contains("lost")
        || kind.contains("skip")
        || kind.contains("left_drained")
    {
        Tone::Warn
    } else if kind.contains("healthy")
        || kind.contains("done")
        || kind.contains("approved")
        || kind.contains("complete")
    {
        Tone::Ok
    } else {
        Tone::Neutral
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phase(hosts: &[(&str, u32)]) -> RolloutPhase {
        serde_json::from_value(serde_json::json!({
            "name": "prod", "state": "awaiting_approval", "parallel": "1", "approval": "required",
            "bake_seconds": 60, "max_failures": "0", "virtual_stage": false,
            "hosts": hosts.iter().map(|(h, changes)| serde_json::json!({
                "host": h, "phase": "prod", "state": "planned", "updated_at": "2026-11-05T00:00:00Z",
                "plan_digest": format!("d-{h}"), "plan_changes": changes, "plan_removals": 0,
                "needs_approval": true,
            })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn plans(p: &RolloutPhase) -> Vec<PlanGroup> {
        p.hosts
            .iter()
            .map(|h| {
                serde_json::from_value(serde_json::json!({
                    "digest": h.plan_digest, "hosts": [h.host], "changes": h.plan_changes,
                    "removals": 0, "destructive": false,
                }))
                .unwrap()
            })
            .collect()
    }

    /// The approval gates the phase, so it binds every plan in it, including
    /// those that change nothing (the server refuses one that leaves any out).
    #[test]
    fn an_approval_binds_unchanged_plans() {
        for hosts in [&[("a", 0), ("b", 0)][..], &[("a", 0), ("b", 2)]] {
            let p = phase(hosts);
            let scope = approval_scope(&approval_hosts(&p), &plans(&p));
            assert_eq!(
                scope.digests.len(),
                hosts.len(),
                "{hosts:?}: {:?}",
                scope.digests
            );
            assert!(scope.without_plan.is_empty(), "{hosts:?}");
        }
    }

    /// After the phase's approval, a target held at a failing baseline asks
    /// again (and is named with its failing checks), while one under way has
    /// nothing left to approve.
    #[test]
    fn a_held_target_is_approved_with_its_failing_baseline() {
        let mut p = phase(&[("a", 1), ("b", 1), ("c", 1)]);
        p.approved_by = Some("ben".into());
        for h in &mut p.hosts {
            h.needs_approval = false;
        }
        p.hosts[0].state = HostRolloutState::Held;
        p.hosts[0].needs_approval = true;
        p.hosts[0].baseline_failing = vec!["web/http".into()];
        p.hosts[1].state = HostRolloutState::Baking;
        p.hosts[1].needs_approval = true;
        let scope = approval_scope(&approval_hosts(&p), &plans(&p));
        assert_eq!(scope.hosts, vec!["a".to_string()]);
        let failing = failing_baselines(&approval_hosts(&p));
        assert_eq!(failing.len(), 1);
        assert!(failing[0].contains('a') && failing[0].contains("web/http"));
    }

    /// One stack is approved by itself where nothing else waits for it,
    /// whatever else its phase holds.
    #[test]
    fn a_lone_waiting_stack_is_approved_alone() {
        for (others_wait, want) in [(false, "dns"), (true, "p")] {
            let mut p = phase(&[("a", 1), ("stack:dns", 1)]);
            p.name = "p".into();
            p.hosts[0].needs_approval = others_wait;
            p.hosts[1].kind = TargetKind::Stack;
            p.hosts[1].needs_approval = true;
            let scope = Scope::wanted(&p);
            assert_eq!(scope.name(), want);
            assert_eq!(scope.hosts(&p).len(), if others_wait { 2 } else { 1 });
        }
    }
}
