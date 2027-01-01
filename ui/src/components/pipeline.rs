//! The rollout pipeline (design §10, §12): stages as columns, every host a
//! rounded block with the mark of its state, the gate before
//! each stage drawn as a barrier, and the bake countdown on the stage header.
//! Hover or focus a block for its target's card; press it to open the target
//! (its page, or wherever `on_pick` shows it). A stage's hosts come first,
//! then its Terraform stacks and each cluster's workloads, under a heading.
//!
//! The rollout page and the Overview draw the same pipeline: what either
//! needs of the fleet and of the targets' runs, it hands over whole, and
//! which targets are drawn is decided here.

use std::collections::BTreeMap;
use std::rc::Rc;

use buckle_api::{Fleet, HostRolloutState, HostSummary, RolloutDetail, RolloutHost, State};
use chrono::{DateTime, Utc};
use gloo_timers::callback::Timeout;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement};
use yew::prelude::*;

use super::countdown::Countdown;
use super::icons;
use super::link::RouteLink;
use super::meter::{Meter, stage_segments};
use super::split_button::MenuItem;
use super::stack_actions::use_stack_events;
use super::ui::{Pill, state_icon};
use super::unit_card::unit_card;
use crate::api;
use crate::app::Route;
use crate::hooks::{Fetch, use_changes_that, use_fetch, use_live_value};
use crate::logic::areas::Runs;
use crate::logic::format::config_duration;
use crate::logic::format::count;
use crate::logic::live::apply_fleet;
use crate::logic::moves::target_gone;
use crate::logic::pipeline::{Gate, GateKind, GateState, OUTSIDE_STAGE, Stage, fleet_map, layout};
use crate::logic::run::doing;
use crate::logic::tone::{
    block_look, host_state_label, outside_block_look, phase_state_label, state_class,
};
use crate::logic::units;

/// The fleet, kept current: its hosts and clusters by the updates that
/// follow, its stacks (of which an update only says that one changed) by
/// asking again.
#[hook]
pub fn use_fleet() -> (Fetch<Fleet>, Option<Rc<Fleet>>) {
    let fetch = use_fetch((), |_| api::fleet());
    use_stack_events(&fetch);
    use_changes_that(&fetch, target_gone);
    let fleet = use_live_value(&fetch, apply_fleet).map(Rc::new);
    (fetch, fleet)
}

#[derive(Properties, PartialEq)]
pub struct PipelineProps {
    pub detail: RolloutDetail,
    /// The fleet, for each block's health and connection; `None` until it
    /// is known.
    pub fleet: Option<Rc<Fleet>>,
    /// Every target's run, for how far it is on its card.
    pub runs: Rc<Runs>,
    /// Draws the fleet as it is now: also what the rollout leaves out, but
    /// not what has left the fleet since.
    #[prop_or_default]
    pub whole_fleet: bool,
    /// A key to the blocks' marks below the stages.
    #[prop_or_default]
    pub legend: bool,
    /// The targets to pick out, by key: the others are dimmed.
    #[prop_or_default]
    pub highlight: Option<Vec<String>>,
    #[prop_or_default]
    pub selected: Option<AttrValue>,
    /// Takes the key of a block that is pressed; without it a block is a
    /// link to its target's page.
    #[prop_or_default]
    pub on_pick: Option<Callback<String>>,
    /// A target's own actions, for its card.
    #[prop_or_default]
    pub actions: Option<Callback<RolloutHost, Vec<MenuItem>>>,
    pub now: DateTime<Utc>,
}

/// The card shown: whose, and where in the pipeline.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    key: String,
    left: i32,
    top: i32,
}

/// The most blocks a stage draws.
const MOST_BLOCKS: usize = 100;

/// A card's width, where the pipeline has room for it.
const CARD_WIDTH: f64 = 348.0;
/// Long enough to cross the blocks without each one's card following.
const SHOW_MS: u32 = 140;
/// Long enough to move from a block to its card.
const HIDE_MS: u32 = 260;

/// Places a block's card beside its stage, so that it does not cover the
/// blocks around it: to the right, else to the left, else underneath.
fn place(root: &HtmlElement, block: &Element, key: String) -> Option<Shown> {
    let stage = block.closest(".stage").ok()??.get_bounding_client_rect();
    let (r, b) = (
        root.get_bounding_client_rect(),
        block.get_bounding_client_rect(),
    );
    let width = CARD_WIDTH.min(r.width());
    let (right, left) = (
        stage.right() - r.left() + 8.0,
        stage.left() - r.left() - width - 8.0,
    );
    let beside = if right + width <= r.width() {
        Some(right)
    } else {
        (left >= 0.0).then_some(left)
    };
    let (left, top) = match beside {
        Some(left) => (left, stage.top() - r.top()),
        None => (
            (b.left() - r.left() - 24.0).clamp(0.0, r.width() - width),
            stage.bottom() - r.top() + 6.0,
        ),
    };
    Some(Shown {
        key,
        left: left.round() as i32,
        top: top.round() as i32,
    })
}

/// The block the keyboard is on; one that was clicked is not.
fn focused(root: &NodeRef) -> On {
    let block = root
        .cast::<Element>()
        .and_then(|r| r.query_selector(".block[data-host]:focus-visible").ok())
        .flatten();
    on(block)
}

/// What the pointer or the focus is on.
enum On {
    Block(Element, String),
    Card,
    Nothing,
}

fn on(target: Option<Element>) -> On {
    let Some(el) = target else { return On::Nothing };
    if el.closest(".pipeline__card").ok().flatten().is_some() {
        return On::Card;
    }
    match el.closest(".block[data-host]").ok().flatten() {
        Some(block) => {
            let key = block.get_attribute("data-key").unwrap_or_default();
            On::Block(block, key)
        }
        None => On::Nothing,
    }
}

#[function_component(Pipeline)]
pub fn pipeline(props: &PipelineProps) -> Html {
    let root = use_node_ref();
    let shown = use_state(|| None::<Shown>);
    let timer = use_mut_ref(|| None::<Timeout>);
    let hide_in = {
        let (shown, timer) = (shown.clone(), timer.clone());
        move |ms: u32| {
            let shown = shown.clone();
            *timer.borrow_mut() = Some(Timeout::new(ms, move || shown.set(None)));
        }
    };
    let over = {
        let (root, shown, timer, hide_in) =
            (root.clone(), shown.clone(), timer.clone(), hide_in.clone());
        Callback::from(move |target: Option<Element>| {
            let on = match on(target) {
                On::Nothing => focused(&root),
                on => on,
            };
            match on {
                On::Card => *timer.borrow_mut() = None,
                On::Nothing => hide_in(HIDE_MS),
                On::Block(_, key) if shown.as_ref().is_some_and(|s| s.key == key) => {
                    *timer.borrow_mut() = None
                }
                On::Block(block, key) => {
                    let (root, shown) = (root.clone(), shown.clone());
                    *timer.borrow_mut() = Some(Timeout::new(SHOW_MS, move || {
                        if let Some(root) = root.cast::<HtmlElement>() {
                            shown.set(place(&root, &block, key));
                        }
                    }));
                }
            }
        })
    };
    // Where the pointer last moved to. A browser also says what is under a
    // pointer that did not move, once the page changes there (a card that
    // was closed): that is no reason to show another card, or to take away
    // the one the keyboard asked for.
    let moved_to = use_mut_ref(|| None::<(i32, i32)>);
    let onmousemove = {
        let moved_to = moved_to.clone();
        Callback::from(move |e: MouseEvent| {
            *moved_to.borrow_mut() = Some((e.client_x(), e.client_y()));
        })
    };
    let onmouseover = {
        let over = over.clone();
        Callback::from(move |e: MouseEvent| {
            if *moved_to.borrow() != Some((e.client_x(), e.client_y())) {
                over.emit(e.target_dyn_into::<Element>());
            }
        })
    };
    let onfocusin = over.reform(|e: FocusEvent| e.target_dyn_into::<Element>());
    let onfocusout = {
        let hide_in = hide_in.clone();
        Callback::from(move |e: FocusEvent| {
            let to = e
                .related_target()
                .and_then(|t| t.dyn_into::<Element>().ok());
            if matches!(on(to), On::Nothing) {
                hide_in(HIDE_MS);
            }
        })
    };
    let onmouseleave = over.reform(|_: MouseEvent| None);
    let onkeydown = {
        let (shown, timer) = (shown.clone(), timer.clone());
        Callback::from(move |e: KeyboardEvent| {
            if e.key() == "Escape" {
                *timer.borrow_mut() = None;
                shown.set(None);
            }
        })
    };
    // A block that is pressed shows its target where the page has it, in
    // place of the card.
    let on_pick = props.on_pick.clone().map(|pick| {
        let (shown, timer) = (shown.clone(), timer.clone());
        Callback::from(move |key: String| {
            *timer.borrow_mut() = None;
            shown.set(None);
            pick.emit(key);
        })
    });

    let mapped = props
        .fleet
        .as_deref()
        .filter(|_| props.whole_fleet)
        .map(|f| fleet_map(&props.detail, f));
    let detail = mapped.as_ref().unwrap_or(&props.detail);
    let p = layout(detail);
    let units = || detail.phases.iter().flat_map(|ph| &ph.hosts);
    let stages = p.stages.iter().enumerate().map(|(i, stage)| {
        html! {
            <div class="pipeline__step" role="listitem">
                if stage.phase.name != OUTSIDE_STAGE { { gate(&stage.gate, i == 0) } }
                { column(stage, props, &on_pick) }
            </div>
        }
    });
    let card = shown.as_ref().and_then(|s| {
        let h = units().find(|h| units::key(h) == s.key)?;
        let actions = props
            .actions
            .as_ref()
            .map(|a| a.emit(h.clone()))
            .unwrap_or_default();
        Some(html! {
            <div class="pipeline__card" role="group" aria-label={units::name(h).to_owned()} data-testid="unit-card"
                key={s.key.clone()} style={format!("left: {}px; top: {}px", s.left, s.top)}>
                { unit_card(detail, h, target(props, h), props.runs.get(&s.key), actions, props.now) }
            </div>
        })
    });
    html! {
        <div class="pipeline" ref={root} {onmousemove} {onmouseover} {onmouseleave} {onfocusin} {onfocusout} {onkeydown}>
            <div class="pipeline__track" role="list" aria-label="Rollout stages">
                { for stages }
            </div>
            { card.unwrap_or_default() }
            if props.legend {
                { legend(units().any(|h| h.removal)) }
            }
            if !p.duplicates.is_empty() {
                <p class="pipeline__note muted">
                    { format!("Listed in more than one stage and drawn once: {}.", p.duplicates.join(", ")) }
                </p>
            }
        </div>
    }
}

/// What the fleet says of a block's target.
fn target<'a>(props: &'a PipelineProps, h: &RolloutHost) -> Option<&'a HostSummary> {
    props.fleet.as_ref()?.targets().find(|t| t.id == h.host)
}

fn legend(has_removal: bool) -> Html {
    let item = |class: Classes, label: &'static str| {
        html! {
            <li class="legend__item">
                <span class={classes!("block", "block--legend", class)} aria-hidden="true" />{ label }
            </li>
        }
    };
    html! {
        <ul class="legend" aria-label="Block marks">
            { for State::ALL.iter().map(|s| item(classes!(state_class(*s)), s.label())) }
            { item(classes!("state--failed", "block--attention"), "rollback failed") }
            if has_removal {
                { item(classes!("state--waiting", "block--removal"), "removing") }
            }
        </ul>
    }
}

fn gate(gate: &Gate, first: bool) -> Html {
    // Only approvals are drawn as gates. The health check between stages is
    // implicit: it shows only when it holds the rollout (paused), otherwise
    // the stages are just spaced apart.
    if gate.kind == GateKind::Auto && gate.state != GateState::Blocked {
        return if first {
            html! {}
        } else {
            html! { <div class="gate gate--plain" aria-hidden="true" /> }
        };
    }
    let state = match gate.state {
        GateState::Waiting => "waiting",
        GateState::Approved => "approved",
        GateState::AwaitingApproval => "awaiting",
        GateState::Open => "open",
        GateState::Blocked => "blocked",
    };
    let icon = match (gate.kind, gate.state) {
        (_, GateState::Blocked) => icons::pause(),
        (_, GateState::Open) | (_, GateState::Approved) => icons::check(),
        (GateKind::Approval, GateState::Waiting) => icons::clock(),
        (GateKind::Approval, _) => icons::lock(),
        (GateKind::Auto, _) => icons::heart(),
    };
    let mut title = gate.label().to_string();
    if gate.because_destructive {
        title.push_str(" (a plan in this stage is destructive)");
    }
    if let Some(by) = &gate.approved_by {
        title.push_str(&format!(" · approved by {by}"));
    }
    html! {
        <div class={classes!("gate", format!("gate--{state}"), (gate.kind == GateKind::Approval).then_some("gate--approval"), gate.closed().then_some("gate--closed"))}
            role="separator" aria-label={title.clone()} title={title}>
            <span class="gate__bar" aria-hidden="true" />
            <span class="gate__icon">{ icon }</span>
            <span class="gate__label">{ gate.label() }</span>
        </div>
    }
}

fn column(stage: &Stage, props: &PipelineProps, on_pick: &Option<Callback<String>>) -> Html {
    let now = props.now;
    let phase = stage.phase;
    if phase.name == OUTSIDE_STAGE {
        return outside_column(stage, props);
    }
    let c = &stage.counts;
    // "done", not "healthy": the fleet's health is a different reading, and
    // a stage of healthy hosts that has not applied yet is 0 done.
    let mut tally = vec![format!("{}/{} done", c.healthy, c.total)];
    if c.active > 0 {
        tally.push(format!("{} in flight", c.active));
    }
    if c.failed > 0 {
        tally.push(format!("{} failed", c.failed));
    }
    if c.rolled_back > 0 {
        tally.push(format!("{} rolled back", c.rolled_back));
    }
    if c.held > 0 {
        tally.push(format!("{} held", c.held));
    }
    if c.plan_pending > 0 {
        tally.push(format!("{} plan pending", c.plan_pending));
    }
    if c.unchanged > 0 {
        tally.push(format!("{} unchanged", c.unchanged));
    }
    // Units the commit did not change have no block here.
    if phase.unchanged > 0 {
        tally.push(format!(
            "{} left alone",
            count(phase.unchanged as usize, "unit", "units")
        ));
    }
    if c.total == 0 {
        tally.remove(0);
    }
    // The phase's own deadline, or while it has none, the latest of its
    // baking hosts': the stage is baked when its last host is, and a host
    // done baking (or whose bake was skipped) no longer holds it.
    let until = phase.bake_until.or_else(|| {
        stage
            .hosts()
            .filter(|h| h.state == HostRolloutState::Baking)
            .filter_map(|h| h.bake_until)
            .max()
    });
    let bake = match until {
        Some(until) if until > now => html! { <Countdown {until} prefix="bake" /> },
        _ if phase.bake_seconds > 0 => {
            html! { <span title="the minimum: a changed unit's own bake can be longer, and a host whose run changed nothing does not bake">{ format!("bake {}", config_duration(phase.bake_seconds)) }</span> }
        }
        _ => html! {},
    };
    html! {
        <section class={classes!("stage", phase.virtual_stage.then_some("stage--virtual"))}
            data-stage={phase.name.clone()} aria-label={format!("Stage {}", phase.name)}>
            <header class="stage__head">
                <div class="stage__title">
                    <h3 class="stage__name">{ phase.name.clone() }</h3>
                    <Pill state={phase.standing.state} label={phase_state_label(phase.state)} title={phase.standing.message.clone()} />
                </div>
                <div class="stage__meta">
                    <span>{ tally.join(" · ") }</span>
                </div>
                <Meter segments={stage_segments(c)} total={c.total} class="stage__meter" />
                <div class="stage__meta muted">
                    if phase.virtual_stage {
                        <span>{ "virtual · opens after promotion" }</span>
                    } else {
                        <span title="hosts applied at a time">{ format!("parallel {}", phase.parallel) }</span>
                        <span title="approval policy">{ phase.approval.replace('_', " ") }</span>
                    }
                    { bake }
                </div>
            </header>
            if stage.counts.total == 0 {
                <p class="stage__empty muted">{ "Nothing to change" }</p>
            }
            if stage.counts.total > MOST_BLOCKS {
                { state_counts(stage) }
            } else {
                { sections(stage, |h| block(h, props, on_pick)) }
            }
        </section>
    }
}

/// A stage's units by state, where there are too many to draw each.
fn state_counts(stage: &Stage) -> Html {
    let mut counts = BTreeMap::<State, usize>::new();
    for h in stage.hosts() {
        *counts.entry(h.standing.state).or_default() += 1;
    }
    html! {
        <ul class="stage__counts" data-testid="stage-counts">
            { for counts.into_iter().map(|(state, n)| html! {
                <li>{ state_icon(state) }<strong>{ n }</strong>{ state.label() }</li>
            }) }
        </ul>
    }
}

/// A stage's blocks: its hosts, then its Terraform units and each cluster's
/// under a heading, which is what tells them apart.
fn sections(stage: &Stage, block: impl Fn(&RolloutHost) -> Html) -> Html {
    let style = format!("--per-row: {}", stage.per_row);
    html! {
        <>
            if !stage.targets.is_empty() {
                <div class="stage__blocks" style={style.clone()} role="list">
                    { for stage.targets.iter().map(|h| block(h)) }
                </div>
            }
            if !stage.stacks.is_empty() {
                <div class="stage__cluster" data-testid="stage-stacks">
                    <RouteLink to={Route::Units} query={vec![("driver".to_owned(), "terraform".to_owned())]} classes={classes!("stage__cluster-label")}>{ "terraform" }</RouteLink>
                    <div class="stage__blocks" style={style.clone()} role="list" aria-label="Terraform units">
                        { for stage.stacks.iter().map(|h| block(h)) }
                    </div>
                </div>
            }
            { for stage.clusters.iter().map(|c| html! {
                <div class="stage__cluster" data-cluster={c.cluster.to_owned()}>
                    <RouteLink to={Route::target(c.cluster)} classes={classes!("stage__cluster-label")}>
                        { c.cluster.to_owned() }
                    </RouteLink>
                    <div class="stage__blocks" style={style.clone()} role="list" aria-label={format!("Units on {}", c.cluster)}>
                        { for c.units.iter().map(|h| block(h)) }
                    </div>
                </div>
            }) }
        </>
    }
}

/// The fleet map's trailing stage: targets the rollout did not include
/// (registered since, or not selected by any phase), by their own health.
fn outside_column(stage: &Stage, props: &PipelineProps) -> Html {
    html! {
        <section class="stage stage--virtual stage--outside" data-stage={OUTSIDE_STAGE} aria-label="Not in this rollout">
            <header class="stage__head">
                <div class="stage__title">
                    <h3 class="stage__name">{ "Not in this rollout" }</h3>
                </div>
                <div class="stage__meta">
                    <span>{ units::tally(&stage.hosts().collect::<Vec<_>>(), "", false) }</span>
                </div>
                <div class="stage__meta muted">
                    <span>{ "nothing new for them, or in no phase" }</span>
                </div>
            </header>
            { sections(stage, |h| {
                let look = outside_block_look(h, target(props, h));
                html! {
                    <RouteLink to={Route::unit(h)} query={on_target(h)}
                        classes={classes!(look.classes)}
                        label={format!("{}: {}", units::name(h), look.label)}
                        data_host={h.host.clone()} data_state="outside" />
                }
            }) }
        </section>
    }
}

/// What opens a unit's page at the row's own target.
fn on_target(entry: &RolloutHost) -> Vec<(String, String)> {
    match units::is_placement(entry) {
        true => vec![("target".to_owned(), entry.host.clone())],
        false => Vec::new(),
    }
}

fn block(entry: &RolloutHost, props: &PipelineProps, on_pick: &Option<Callback<String>>) -> Html {
    let key = units::key(entry);
    let mut look = block_look(entry, target(props, entry));
    let selected = props.selected.as_deref() == Some(key.as_str());
    if selected {
        look.classes.push("block--selected");
    } else if props.highlight.as_ref().is_some_and(|h| !h.contains(&key)) {
        look.classes.push("block--dim");
    }
    let doing = props
        .runs
        .get(&key)
        .filter(|_| entry.state == HostRolloutState::Applying)
        .and_then(|r| doing(&r.report));
    let name = units::name(entry);
    let label = match doing {
        Some(now) => format!("{name}: {}, running {now}", look.label),
        None => format!("{name}: {}", look.label),
    };
    let classes = classes!(look.classes);
    let state = host_state_label(entry.state).replace(' ', "-");
    match on_pick {
        Some(pick) => html! {
            <button type="button" class={classes} aria-label={label} aria-pressed={selected.to_string()}
                onclick={pick.reform({ let key = key.clone(); move |_: MouseEvent| key.clone() })}
                data-host={entry.host.clone()} data-unit={entry.unit.clone()} data-key={key.clone()} data-state={state} />
        },
        None => html! {
            <RouteLink to={Route::unit(entry)} query={on_target(entry)} {classes} {label}
                data_host={entry.host.clone()} data_unit={entry.unit.clone()} data_key={key.clone()} data_state={state} />
        },
    }
}
