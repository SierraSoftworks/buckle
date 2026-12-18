//! A target's card, shown beside its stage while its block in the pipeline
//! is hovered or focused: where it stands and why, what to do about it, how
//! far it is through what it changes, and its own actions.

use buckle_api::{
    HostRolloutState, HostSummary, RolloutDetail, RolloutHost, TargetKind, TargetRun,
};
use chrono::{DateTime, Utc};
use yew::prelude::*;

use super::countdown::Countdown;
use super::diff::secret_text;
use super::icons;
use super::link::RouteLink;
use super::split_button::{MenuItem, SplitButton};
use super::ui::Pill;
use crate::app::Route;
use crate::logic::areas::Mark;
use crate::logic::card::card;
use crate::logic::clusters::tally;
use crate::logic::format::{relative, since};
use crate::logic::pipeline::OUTSIDE_STAGE;
use crate::logic::ticker::{Ticker, of_target};
use crate::logic::tone::{
    Tone, awaited_reboot, health_label, health_tone, host_state_label, host_state_tone,
};
use crate::logic::units;

/// Where a step or module stands, as an icon.
pub fn mark(m: Mark) -> Html {
    let (tone, icon) = match m {
        Mark::Done => ("ok", icons::check()),
        Mark::Running => ("active", icons::refresh()),
        Mark::Failed => ("danger", icons::close()),
        Mark::Blocked => ("warn", icons::pause()),
        Mark::Back => ("mute", icons::back()),
        Mark::Wait => ("neutral", icons::dash()),
        Mark::None => return html! {},
    };
    html! {
        <span class={classes!("standing", format!("tone-{tone}"))} title={m.label()}>
            { icon }<span class="visually-hidden">{ m.label() }</span>
        </span>
    }
}

/// A placement's link opens its workload at the cluster it runs on.
pub fn unit_query(entry: &RolloutHost) -> Vec<(String, String)> {
    units::cluster(entry)
        .map(|c| vec![("cluster".to_owned(), c.to_owned())])
        .unwrap_or_default()
}

/// A target's name, with the cluster a workload runs on, its state and
/// since when, and the way to its own page.
pub fn unit_head(h: &RolloutHost, target: Option<&HostSummary>, now: DateTime<Utc>) -> Html {
    let outside = h.phase == OUTSIDE_STAGE;
    let kind = match (h.workload.is_some(), h.kind) {
        (true, _) => "workload",
        (_, TargetKind::Cluster) => "cluster",
        (_, TargetKind::Stack) => "stack",
        _ => "host",
    };
    let baking = h
        .bake_until
        .filter(|u| h.state == HostRolloutState::Baking && *u > now);
    html! {
        <div class="unit-card__head">
            <span>
                <strong class="unit-card__name">{ units::name(h).to_owned() }</strong>
                if let Some(c) = units::cluster(h) { <span class="muted">{ format!(" on {c}") }</span> }
            </span>
            if outside {
                if let Some(t) = target { <Pill tone={health_tone(t.health)} label={health_label(t.health)} /> }
            } else {
                <Pill tone={host_state_tone(h.state)} label={host_state_label(h.state)} />
            }
            <span class="muted">
                if let Some(until) = baking {
                    <Countdown {until} />{ " left" }
                } else if let Some(r) = awaited_reboot(h, now) {
                    { "back within " }<Countdown until={r.until} />
                } else {
                    { relative(h.updated_at, now) }
                }
            </span>
            <RouteLink to={Route::unit(h)} query={unit_query(h)} classes={classes!("unit-card__open")}>
                { format!("Open {kind}") }
            </RouteLink>
        </div>
    }
}

/// What the fleet says of the target itself, where it differs from how the
/// rollout has it.
fn fleet_says(h: &RolloutHost, target: Option<&HostSummary>) -> Option<(Tone, String)> {
    let look = crate::logic::tone::block_look(h, target);
    if look.classes.contains(&"block--regressed") {
        return Some((Tone::Danger, "Failing its health checks now.".into()));
    }
    if look.classes.contains(&"block--offline") {
        return Some((Tone::Warn, "Offline.".into()));
    }
    None
}

pub fn unit_card(
    d: &RolloutDetail,
    h: &RolloutHost,
    target: Option<&HostSummary>,
    run: Option<&TargetRun>,
    actions: Vec<MenuItem>,
    now: DateTime<Utc>,
) -> Html {
    if h.phase == OUTSIDE_STAGE {
        return html! {
            <div class="unit-card">
                { unit_head(h, target, now) }
                <p>{ "Not in this rollout: registered since it started, or in no phase." }</p>
            </div>
        };
    }
    let c = card(h, d.fleet.as_ref(), run, now);
    let life = of_target(d, h, run.map(|r| &r.report), now);
    let reboot = awaited_reboot(h, now).filter(|r| !r.requested_by.is_empty());
    let baking = h
        .bake
        .as_ref()
        .and_then(|b| b.module.as_ref())
        .filter(|_| h.state == HostRolloutState::Baking);
    let workloads = (h.kind == TargetKind::Cluster && h.workload.is_none())
        .then(|| target.and_then(|t| t.cluster_status.as_ref()))
        .flatten();
    html! {
        <div class="unit-card">
            { unit_head(h, target, now) }
            { for c.why.iter().cloned().chain(fleet_says(h, target)).map(|(tone, text)| html! {
                <p class={classes!("unit-card__why", matches!(tone, Tone::Danger | Tone::Warn).then(|| tone.class()))}>{ secret_text(&text) }</p>
            }) }
            if let Some(r) = reboot { <p>{ format!("Rebooting for {}.", r.requested_by.join(", ")) }</p> }
            if let Some(m) = baking { <p>{ format!("Baking for {m}.") }</p> }
            if let Some(s) = workloads { <p>{ tally(s).join(" · ") }</p> }
            if h.kind != TargetKind::Host && let Some(e) = &h.executor {
                <p class="muted">{ if h.kind == TargetKind::Stack { "Runs on " } else { "Applied by " } }<span class="mono">{ e.clone() }</span></p>
            }
            if let Some(fix) = &c.fix {
                <p class="muted" data-testid="unit-fix"><strong>{ "To fix: " }</strong>{ secret_text(fix) }</p>
            }
            if !c.modules.is_empty() {
                <ul class="unit-card__modules">
                    { for c.modules.iter().map(|l| html! {
                        <li data-module={l.name.clone()}>
                            { mark(l.mark) }
                            <span>{ l.name.clone() }</span>
                            <span class="muted">{ l.note.clone() }</span>
                            <span class="unit-card__time">{ l.time.clone() }</span>
                        </li>
                    }) }
                    if c.more > 0 { <li class="muted small">{ format!("and {} more", c.more) }</li> }
                </ul>
            }
            { life.map(|t| life_bar(&t, h, d.summary.started_at)).unwrap_or_default() }
            if !actions.is_empty() || !h.failed_checks.is_empty() {
                <div class="unit-card__foot">
                    if !actions.is_empty() {
                        <SplitButton items={actions} small=true menu_label={format!("More actions for {}", units::name(h))} testid="host-actions" />
                    }
                    if !h.failed_checks.is_empty() {
                        <span class="muted"><span class="mono text-danger">{ h.failed_checks.join(", ") }</span>{ " failing" }</span>
                    }
                </div>
            }
        </div>
    }
}

/// The states a target went through, by how long it was in each.
fn life_bar(t: &Ticker<'_>, h: &RolloutHost, t0: DateTime<Utc>) -> Html {
    // How it ended, once it has.
    let end = t
        .segments
        .last()
        .is_some_and(|s| !s.ongoing && s.state != h.state)
        .then_some(h.state);
    let seconds =
        |from: DateTime<Utc>, until: DateTime<Utc>| (until - from).num_seconds().max(0) as f64;
    // About what a label needs of a card's width, by its length.
    let fits =
        |label: &str, from, until| t.pct(until) - t.pct(from) > 6.0 + 2.1 * label.len() as f64;
    html! {
        <div class="life" data-testid="unit-life">
            <div class="life__bar" aria-hidden="true">
                { for t.segments.iter().map(|s| {
                    let label = host_state_label(s.state);
                    let until = if s.ongoing { "now".to_owned() } else { since(s.until, t0) };
                    html! {
                        <span class={classes!("life__seg", host_state_tone(s.state).class())}
                            style={format!("flex-grow: {}", seconds(s.from, s.until))}
                            title={format!("{label}: {} to {until}", since(s.from, t0))}>
                            if fits(label, s.from, s.until) { { label } }
                        </span>
                    }
                }) }
                if let Some(state) = end {
                    <span class={classes!("life__seg", "life__seg--end", host_state_tone(state).class())} title={host_state_label(state)} />
                }
                if let Some((_, until)) = t.planned {
                    <span class="life__seg life__seg--left"
                        style={format!("flex-grow: {}", t.segments.last().map_or(0.0, |s| seconds(s.until, until)))}
                        title={format!("until {}", since(until, t0))} />
                }
            </div>
            <div class="life__axis"><span>{ since(t.from, t0) }</span><span>{ since(t.until, t0) }</span></div>
        </div>
    }
}
