//! One target of a rollout in the page's changes section: its way through
//! the rollout and its own actions.

use buckle_api::{
    HostRolloutState, HostSummary, PlanGroup, RolloutDetail, RolloutHost, RolloutPhase, Status,
    TargetKind,
};
use chrono::{DateTime, Utc};
use yew::prelude::*;

use super::{Ask, Scope, baking, earlier_running, failed, finished_state, tone_of_event};
use crate::components::plan::body as plan_body;
use crate::components::ui::StatusLine;
use crate::components::unit_card::{offline, unit_head};
use crate::components::{
    Changes, ErrorBlock, ErrorState, Kind, Loading, MenuItem, Pill, RunReportView, Segmented,
    SplitButton,
};
use crate::hooks::{RunSource, use_run_report};
use crate::logic::card::card;
use crate::logic::controls::replan_label;
use crate::logic::format::{count, relative, short, since, timestamp};
use crate::logic::pipeline::{CheckStanding, host_checks};
use crate::logic::plan::{attempt_options, host_tally};
use crate::logic::ticker::{Ticker, of_target};
use crate::logic::tone::{
    Tone, host_error_headline, host_error_tone, host_state_label, standing_now, tone_of,
};
use crate::logic::units;

/// Whether an operator can force apply a host in this state: it is not
/// planning, applying or baking right now.
fn can_force_apply(s: HostRolloutState) -> bool {
    matches!(
        s,
        HostRolloutState::Held
            | HostRolloutState::Planned
            | HostRolloutState::Failed
            | HostRolloutState::Healthy
            | HostRolloutState::Skipped
            | HostRolloutState::Pending
    )
}

/// Whether a host in this state can be re-planned: its plan is not applied
/// yet (to plan, planned), or it failed, was held, skipped or missed its
/// phase.
fn can_replan(s: HostRolloutState) -> bool {
    matches!(
        s,
        HostRolloutState::PlanPending
            | HostRolloutState::Planned
            | HostRolloutState::Failed
            | HostRolloutState::Held
            | HostRolloutState::Skipped
            | HostRolloutState::Pending
    )
}

/// The approval of `h` by itself, where it waits for one that can be given:
/// a stack's plan is its own, and is approved without the rest of its phase.
pub(super) fn approvable_alone(d: &RolloutDetail, h: &RolloutHost) -> Option<Scope> {
    let phase = d.phases.iter().find(|p| p.name == h.phase)?;
    let waits = h.kind == TargetKind::Stack
        && h.needs_approval
        && h.plan_digest.is_some()
        && h.state == HostRolloutState::Planned;
    (waits && earlier_running(d, phase).is_empty()).then(|| Scope {
        phase: h.phase.clone(),
        target: Some(units::key(h)),
    })
}

/// A target's own actions in a rollout, the most likely first (the split
/// button's face): retry what failed, continue past its failed checks,
/// expedite its bake (or all of its phase's), or redeploy one already done,
/// then the ones that override the rollout. A face that overrides the
/// rollout (Skip on a target still applying) is not drawn red: the dialog
/// says what it does.
pub(super) fn target_menu(
    d: &RolloutDetail,
    h: &RolloutHost,
    on_ask: &Callback<Ask>,
) -> Vec<MenuItem> {
    let item = |label: &str, a: Ask| {
        let on_ask = on_ask.clone();
        MenuItem::new(
            label.to_string(),
            Callback::from(move |_: MouseEvent| on_ask.emit(a.clone())),
        )
    };
    let host = || units::key(h);
    let mut items = Vec::new();
    if units::settled(h) {
        return items;
    }
    if let Some(scope) = approvable_alone(d, h) {
        items.push(item("Approve…", Ask::Approve(scope)));
    }
    if can_replan(h.state) {
        let label = format!("{}…", replan_label(h.state, h.plan_digest.is_some()));
        items.push(item(&label, Ask::Host("retry", host())));
    }
    if h.state == HostRolloutState::Failed && !h.failed_checks.is_empty() {
        items.push(item(
            "Continue with checks waived…",
            Ask::Continue(host(), h.failed_checks.clone()),
        ));
    }
    if h.state == HostRolloutState::Baking {
        items.push(item("Expedite…", Ask::Host("expedite", host())));
        let baking = baking(d).iter().filter(|x| x.phase == h.phase).count();
        if baking > 1 {
            items.push(item(
                &format!("Expedite all {baking} baking in {}…", h.phase),
                Ask::Phase("expedite", h.phase.clone()),
            ));
        }
    }
    if h.state == HostRolloutState::Healthy {
        // Done: applying its plan again is the one thing left to ask.
        items.push(item("Redeploy…", Ask::Host("redeploy", host())));
    } else if can_force_apply(h.state) {
        items.push(item("Force apply…", Ask::Host("force", host())).danger());
    }
    if !finished_state(h.state) {
        items.push(item("Skip…", Ask::Host("skip", host())).danger());
    }
    if let Some(face) = items.first_mut() {
        face.kind = Kind::Default;
    }
    items
}

#[derive(Properties, PartialEq)]
pub(super) struct TargetPaneProps {
    pub detail: RolloutDetail,
    pub host: RolloutHost,
    /// The target as the fleet last reported it.
    pub target: Option<HostSummary>,
    /// The rollout's distinct plans: its own is shown until it has a run.
    pub plans: Vec<PlanGroup>,
    pub admin: bool,
    pub on_ask: Callback<Ask>,
    /// Runs a decision without a dialog.
    pub on_run: Callback<Ask>,
    pub now: DateTime<Utc>,
}

/// One target's way through the rollout: what went wrong and what to do
/// about it, the states it was in, and its run (its earlier attempts' too),
/// or before it has one, its plan.
#[function_component(TargetPane)]
pub(super) fn target_pane(props: &TargetPaneProps) -> Html {
    let h = &props.host;
    let rollout_id = props.detail.summary.id.clone();
    let started = props.detail.summary.started_at;
    // The host's run in this rollout, once it has one.
    let has_run = h.run_id.is_some()
        || !units::settled(h)
            && matches!(
                h.state,
                HostRolloutState::Applying
                    | HostRolloutState::Rebooting
                    | HostRolloutState::Baking
                    | HostRolloutState::Healthy
                    | HostRolloutState::Failed
                    | HostRolloutState::RolledBack
            );
    let run = use_run_report(
        has_run.then(|| RunSource::Rollout {
            rollout: rollout_id.clone(),
            host: units::key(h),
            run: h.run_id.clone(),
        }),
        None,
    );
    // A target planned again (a retry, a force apply, its next step) keeps
    // what its earlier attempts applied: each one's run can be shown in
    // place of the latest.
    let attempts = attempt_options(h);
    let chosen = use_state(|| AttrValue::from("latest"));
    let earlier = chosen.parse::<usize>().ok().and_then(|i| h.earlier.get(i));
    let earlier_run = use_run_report(
        earlier
            .and_then(|a| a.run_id.clone())
            .map(|run| RunSource::Host {
                host: h.host.clone(),
                run,
            }),
        None,
    );
    // A host with an error is retried (or re-planned) from it: this one, or
    // (when it failed) every failed host of the rollout at once.
    let replan = (props.admin && can_replan(h.state)).then(|| {
        let others = failed(&props.detail).len();
        let label = replan_label(h.state, h.plan_digest.is_some());
        let run = |a: Ask| {
            let on_run = props.on_run.clone();
            Callback::from(move |_: MouseEvent| on_run.emit(a.clone()))
        };
        html! {
            <div class="error-block__actions">
                <SplitButton small=true testid="host-replan" menu_label="More ways to retry" items={
                    std::iter::once(MenuItem::new(label, run(Ask::Host("retry", units::key(h)))).kind(Kind::Primary))
                        .chain((others > 1 && h.state == HostRolloutState::Failed).then(||
                            MenuItem::new(format!("Retry all {others} failed"), run(Ask::Action("retry")))))
                        .collect::<Vec<_>>()
                } />
            </div>
        }
    });
    let lifecycle = of_target(&props.detail, h, run.report.as_ref(), props.now);
    let phase = props.detail.phases.iter().find(|p| p.name == h.phase);
    // What it is to do, until its run says how that went.
    let plan = props
        .plans
        .iter()
        .find(|g| units::in_group(g, h))
        .and_then(|g| g.plan.as_ref())
        .filter(|_| run.report.is_none() && earlier.is_none());
    html! {
        <div class="target-pane" data-testid="rollout-target" data-target={units::key(h)}>
            <div class="target-pane__head">
                { unit_head(h, props.now) }
                if props.admin && !units::settled(h) {
                    <SplitButton items={target_menu(&props.detail, h, &props.on_ask)} small=true
                        menu_label={format!("More actions for {}", units::name(h))} testid="host-actions" />
                }
            </div>
            <StatusLine of={beside_error(h, props.target.as_ref())} />
            <ErrorBlock error={h.error_detail.clone()} raw={h.error.clone().map(AttrValue::from)} tone={host_error_tone(h)}
                actions={replan.unwrap_or_default()} />
            { for standing(h).into_iter().chain(offline(h, props.target.as_ref())).map(|(tone, text)| html! {
                <p class={classes!("target-pane__why", tone.class())}>{ text }</p>
            }) }
            { phase.map(|p| checks(p, h)).unwrap_or_default() }
            if !units::settled(h) {
                <div>
                    <h4 class="subhead">{ "Through this rollout" }</h4>
                    { match &lifecycle {
                        Some(t) => ticker_view(t, started, props.now),
                        None => html! { <p class="muted">{ "Nothing has happened to this target in this rollout yet." }</p> },
                    } }
                </div>
                <div data-testid="rollout-host-run">
                    <div class="target-pane__run-head">
                        <h4 class="subhead">{ if !has_run { "Its plan" } else if attempts.is_empty() { "Run in this rollout" } else { "Runs in this rollout" } }</h4>
                        if !has_run {
                            if let Some(tally) = host_tally(h, &props.plans) { <Changes {tally} /> }
                            if let Some(digest) = &h.plan_digest {
                                <span class="mono muted small plan-digest" title={format!("plan {digest}")}>{ short(digest) }</span>
                            }
                        }
                        if !attempts.is_empty() {
                            <Segmented label="Attempt shown" testid="host-attempts" value={(*chosen).clone()}
                                options={attempts.iter().map(|(v, l)| (AttrValue::from(v.clone()), AttrValue::from(l.clone()))).collect::<Vec<_>>()}
                                on_change={{ let chosen = chosen.clone(); Callback::from(move |v| chosen.set(v)) }} />
                        }
                    </div>
                    if let Some(a) = earlier {
                        <p class="small muted" data-testid="host-attempt">
                            { format!("{} · planned again {} · ", host_state_label(a.state), relative(a.at, props.now)) }
                            { attempt_changes(a) }
                            <span class="mono plan-digest" title={format!("plan {}", a.digest)}>{ short(&a.digest) }</span>
                        </p>
                        if let Some(e) = &a.error { <p class="small" data-testid="host-attempt-error">{ e.clone() }</p> }
                        { match (&earlier_run.report, &earlier_run.error) {
                            (Some(report), _) => html! { <RunReportView report={report.clone()} in_rollout=true workloads={props.host.kind != buckle_api::TargetKind::Host} /> },
                            (None, Some(e)) => html! { <ErrorState error={e.clone()} retry={earlier_run.reload.clone()} /> },
                            (None, None) if a.run_id.is_none() || earlier_run.settled => html! { <p class="muted">{ "The server has no run report for this attempt." }</p> },
                            (None, None) => html! { <Loading label="Loading the run…" /> },
                        } }
                    } else {
                    { match (&run.report, &run.error) {
                        (Some(report), _) => html! { <RunReportView report={report.clone()} in_rollout=true workloads={props.host.kind != buckle_api::TargetKind::Host} /> },
                        (None, Some(e)) => html! { <ErrorState error={e.clone()} retry={run.reload.clone()} /> },
                        (None, None) if !has_run => match plan {
                            Some(plan) => plan_body(plan),
                            None => html! { <p class="muted">{ "Not planned yet." }</p> },
                        },
                        (None, None) if run.settled => html! { <p class="muted">{ "The server has no run report for this target in this rollout." }</p> },
                        (None, None) => html! { <Loading label="Loading the run…" /> },
                    } }
                    }
                </div>
            }
        </div>
    }
}

/// How the target stands on the checks of its phase's health gate it was
/// held to, once one of them is in question.
fn checks(phase: &RolloutPhase, h: &RolloutHost) -> Html {
    let checks = host_checks(phase, h);
    if h.failed_checks.is_empty() && h.waived_checks.is_empty() {
        return html! {};
    }
    html! {
        <ul class="tip-checks target-pane__checks" data-testid="target-checks" aria-label={format!("Health gate of {}", phase.name)}>
            { for checks.into_iter().filter(|(_, s)| *s != CheckStanding::Pending).map(|(check, standing)| html! {
                <li data-check={check.clone()}>
                    <Pill state={standing.state()} label={standing.label()} />
                    <span class="mono">{ check }</span>
                </li>
            }) }
        </ul>
    }
}

/// How the target stands, less its error, which has a block of its own.
fn beside_error(h: &RolloutHost, target: Option<&HostSummary>) -> Status {
    let repeats = |e: String| h.standing.message.contains(e.trim_end_matches('.'));
    let message = match h.state {
        _ if !host_error_headline(h).is_some_and(repeats) => return standing_now(h, target),
        HostRolloutState::RolledBack => "Rolled back",
        HostRolloutState::Held => "Held",
        _ => "",
    };
    Status::new(h.standing.state, message)
}

/// Why the target stands where it does, apart from its error, which has a
/// block of its own.
fn standing(h: &RolloutHost) -> Vec<(Tone, String)> {
    let error = h.error.as_deref().unwrap_or_default();
    card(h, None, None, h.updated_at)
        .why
        .into_iter()
        .filter(|(_, text)| !error.contains(text.trim_end_matches('.')))
        .collect()
}

/// What an earlier attempt's plan changed, as its host counted it.
fn attempt_changes(a: &buckle_api::RolloutAttempt) -> String {
    match (a.changes, a.removals.unwrap_or(0)) {
        (Some(0), 0) => "no changes · ".to_owned(),
        (Some(c), _) => format!("{} · ", count(c as usize, "change", "changes")),
        (None, _) => String::new(),
    }
}

/// A host's lifecycle ticker: its states as segments of a bar, a dashed
/// remainder for a bake or reboot still under way, and its events as markers above
/// the bar, each with the whole event in a popover.
fn ticker_view(t: &Ticker<'_>, t0: DateTime<Utc>, now: DateTime<Utc>) -> Html {
    let segments = t.segments.iter().map(|seg| {
        let (left, right) = (t.pct(seg.from), t.pct(seg.until));
        let label = host_state_label(seg.state);
        let span = format!("{label}: {} to {}", since(seg.from, t0), if seg.ongoing { "now".to_string() } else { since(seg.until, t0) });
        html! {
            <span class={classes!("ticker__seg", tone_of(seg.state).class(), seg.ongoing.then_some("ticker__seg--ongoing"))}
                style={format!("left: {left:.2}%; width: {:.2}%", (right - left).max(0.4))}
                data-state={label.replace(' ', "-")} title={span}>
                <span class="ticker__label">{ label }</span>
            </span>
        }
    });
    let planned = t.planned.map(|(state, until)| {
        let (left, right) = (t.pct(now), t.pct(until));
        let title = match state {
            HostRolloutState::Rebooting => format!("must be back by {}", since(until, t0)),
            _ => format!("bake ends at {}", since(until, t0)),
        };
        html! {
            <span class={classes!("ticker__seg", "ticker__seg--planned", tone_of(state).class())}
                style={format!("left: {left:.2}%; width: {:.2}%", right - left)}
                {title} />
        }
    });
    let markers = t.markers.iter().map(|m| {
        let e = m.event;
        let at = t.pct(e.at);
        // The popover opens away from the nearer edge, so it stays in view.
        let side = if at < 35.0 { "start" } else if at > 65.0 { "end" } else { "middle" };
        html! {
            <span class={classes!("ticker__marker", format!("ticker__marker--{side}"), m.transition.is_some().then_some("ticker__marker--transition"), tone_of_event(&e.kind).class())}
                style={format!("left: {at:.2}%; --lane: {}", m.lane)} tabindex="0" role="listitem"
                data-kind={e.kind.clone()} aria-label={format!("{} at {}: {}", e.kind, since(e.at, t0), e.message)}>
                <span class="ticker__pop" role="tooltip">
                    <span class="ticker__pop-head">
                        <span class="mono ticker__kind">{ e.kind.clone() }</span>
                        <time class="mono muted" datetime={e.at.to_rfc3339()}>{ since(e.at, t0) }</time>
                    </span>
                    <span class="ticker__message">{ e.message.clone() }</span>
                    <span class="muted small">
                        { timestamp(e.at) }
                        if let Some(p) = &e.phase { { format!(" · phase {p}") } }
                        if let Some(a) = &e.actor { { format!(" · {a}") } }
                    </span>
                </span>
            </span>
        }
    });
    html! {
        <div class="ticker" data-testid="host-ticker" style={format!("--lanes: {}", t.lanes().max(1))}>
            <div class="ticker__markers" role="list" aria-label="Events">{ for markers }</div>
            <div class="ticker__bar" aria-hidden="true">
                { for segments }
                { planned.unwrap_or_default() }
            </div>
            <div class="ticker__axis muted small">
                <time class="mono" datetime={t.from.to_rfc3339()} title={timestamp(t.from)}>{ since(t.from, t0) }</time>
                <time class="mono" datetime={t.until.to_rfc3339()} title={timestamp(t.until)}>{ since(t.until, t0) }</time>
            </div>
        </div>
    }
}
