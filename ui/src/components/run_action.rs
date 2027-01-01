//! Action rollouts, through the stable revision's phases (approvals, waves,
//! baseline and bake, failure budgets), opening the rollout once started:
//! "Run action…" on the Targets page runs a host unit's action on the hosts a
//! selector matches; a unit's own page runs its actions wherever it is
//! ([`use_unit_rollout`]).

use crate::components::ui::Badge;
use buckle_api::{ActionInfo, FleetAction, StartActionRollout};
use yew::prelude::*;
use yew_router::prelude::*;

use super::actions::InstancesPicker;
use super::split_button::{MenuItem, SplitButton};
use super::{Confirm, use_toast};
use crate::api;
use crate::app::Route;
use crate::hooks::{use_debounced, use_fetch};
use crate::logic::actions::{fleet_key, rollout_item_label, rollout_label};
use crate::logic::units::name_of;

#[derive(Properties, PartialEq)]
pub struct RunActionProps {
    pub on_close: Callback<()>,
}

#[function_component(RunAction)]
pub fn run_action(props: &RunActionProps) -> Html {
    let navigator = use_navigator();
    let toast = use_toast();
    let selector = use_state(String::new);
    let settled = use_debounced((*selector).clone(), 300);
    let offered = use_fetch(
        settled.clone(),
        |s| async move { api::fleet_actions(&s).await },
    );
    let picked = use_state(|| None::<String>);
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);

    // Those of clusters' units run from the unit's page.
    let actions: Vec<FleetAction> = offered
        .data
        .as_ref()
        .map(|d| d.1.iter().filter(|f| !f.workload).cloned().collect())
        .unwrap_or_default();
    let current = picked
        .as_ref()
        .and_then(|k| actions.iter().find(|f| &fleet_key(f) == k))
        .or(actions.first())
        .cloned();

    let on_selector = {
        let selector = selector.clone();
        Callback::from(move |value: String| selector.set(value))
    };
    let on_pick = {
        let picked = picked.clone();
        Callback::from(move |value: String| picked.set(Some(value)))
    };
    let on_confirm = {
        let (busy, error, toast, current, selector) = (
            busy.clone(),
            error.clone(),
            toast.clone(),
            current.clone(),
            (*selector).clone(),
        );
        Callback::from(move |note: String| {
            let Some(f) = current.clone() else {
                error.set(Some(
                    "No host the selector matches offers an action.".into(),
                ));
                return;
            };
            let (busy, error, toast, navigator) = (
                busy.clone(),
                error.clone(),
                toast.clone(),
                navigator.clone(),
            );
            let selector = selector.trim().to_owned();
            start(
                StartActionRollout {
                    module: f.action.module.clone(),
                    action: f.action.name.clone(),
                    workload: false,
                    selector: (!selector.is_empty()).then_some(selector),
                    note,
                    instances: None,
                },
                f.action.label.clone(),
                (busy, error, toast, navigator),
            );
        })
    };
    let on_cancel = {
        let on_close = props.on_close.clone();
        Callback::from(move |_| on_close.emit(()))
    };
    let confirm = current.as_ref().is_some_and(|f| f.action.confirm);
    let label = current
        .as_ref()
        .map(rollout_label)
        .unwrap_or_else(|| "Run".into());
    let listed_error = offered.error.as_ref().map(|e| e.to_string());

    html! {
            <Confirm title="Run a unit's action across hosts" confirm_label={label} danger={confirm}
                note=true note_required={confirm} note_placeholder="Why, for the audit log"
                busy={*busy} error={(*error).clone().or(listed_error)} {on_confirm} {on_cancel}>
                <yewi::Field label="Targets">
        <yewi::TextInput mono=true placeholder={"every host offering the action, or a selector: target.labels.role == \"web\""} value={(*selector).clone()} on_input={on_selector} />
    </yewi::Field>
                <yewi::Field label="Action">
                    <yewi::NativeSelect on_change={on_pick} disabled={actions.is_empty()}
                        value={current.as_ref().map(fleet_key).unwrap_or_default()}
                        options={actions.iter().map(|f| (AttrValue::from(fleet_key(f)), AttrValue::from(format!("{} · {}", f.action.module, f.action.label)))).collect::<std::rc::Rc<[_]>>()} />
                </yewi::Field>
                if actions.is_empty() && !offered.loading {
                    <p class="muted">{ "No host the selector matches offers a unit's action." }</p>
                }
                if let Some(f) = &current {
                    if let Some(d) = &f.action.description { <p>{ d.clone() }</p> }
                    <p class="muted small" data-testid="run-action-targets">{ format!("Runs on {}", f.targets.join(", ")) }</p>
                }
                <p class="muted">{ "Each host runs it from the revision it runs, through the stable revision's phases: approvals, waves, baseline and bake, and failure budgets. The actions of clusters' units are on their own pages." }</p>
            </Confirm>
        }
}

type Starting = (
    UseStateHandle<bool>,
    UseStateHandle<Option<String>>,
    super::toast::Toaster,
    Option<Navigator>,
);

/// Starts an action rollout, then opens it.
fn start(body: StartActionRollout, label: String, (busy, error, toast, navigator): Starting) {
    busy.set(true);
    wasm_bindgen_futures::spawn_local(async move {
        let result = api::start_action_rollout(body).await;
        busy.set(false);
        match result {
            Ok(r) => {
                toast.ok(format!("{label} is rolling out."));
                if let Some(n) = &navigator {
                    n.push(&Route::Rollout { id: r.id });
                }
            }
            Err(e) => error.set(Some(e.to_string())),
        }
    });
}

#[derive(Properties, PartialEq)]
pub struct UnitRolloutProps {
    /// Its path.
    pub unit: String,
    pub action: ActionInfo,
    pub on_close: Callback<()>,
}

/// A unit's action on every target that it is on, one after the other
/// through the stable revision's phases.
#[function_component(UnitRollout)]
pub fn unit_rollout(props: &UnitRolloutProps) -> Html {
    let navigator = use_navigator();
    let toast = use_toast();
    let offered = use_fetch((), |_| async { api::fleet_actions("").await });
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);
    let chosen = use_state(|| props.action.instances);
    let (unit, action) = (props.unit.clone(), props.action.clone());
    let name = name_of(&unit).to_owned();
    let workload = !unit.starts_with("host/");
    let found = offered.value().and_then(|all| {
        let it = |f: &&FleetAction| {
            f.workload == workload && f.action.module == name && f.action.name == action.name
        };
        all.iter().find(it).cloned()
    });

    let on_confirm = {
        let (busy, error, toast, found) =
            (busy.clone(), error.clone(), toast.clone(), found.clone());
        let (unit, action, instances) = (unit.clone(), action.clone(), *chosen);
        Callback::from(move |note: String| {
            if found.is_none() {
                error.set(Some(format!(
                    "No target of {unit} offers {} now.",
                    action.label
                )));
                return;
            }
            start(
                StartActionRollout {
                    module: name.clone(),
                    action: action.name.clone(),
                    workload,
                    selector: None,
                    note,
                    instances,
                },
                format!("{} of {unit}", action.label),
                (
                    busy.clone(),
                    error.clone(),
                    toast.clone(),
                    navigator.clone(),
                ),
            );
        })
    };
    let on_cancel = {
        let on_close = props.on_close.clone();
        Callback::from(move |_| on_close.emit(()))
    };
    let label = found
        .as_ref()
        .map(rollout_label)
        .unwrap_or_else(|| action.label.clone());
    let listed_error = offered.error.as_ref().map(|e| e.to_string());

    html! {
        <Confirm title={format!("{} {unit} on every target", action.label)} confirm_label={label}
            danger={action.confirm} note=true note_required={action.confirm} note_placeholder="Why, for the audit log"
            busy={*busy} error={(*error).clone().or(listed_error)} {on_confirm} {on_cancel}>
            <p>
                <Badge mono=true>{ format!("{unit}: {}", action.name) }</Badge>{ " " }
                <Badge>{ action.kind.clone() }</Badge>
            </p>
            if let Some(d) = &action.description { <p>{ d.clone() }</p> }
            if let Some(value) = *chosen {
                <InstancesPicker {value} on_change={{
                    let chosen = chosen.clone();
                    Callback::from(move |v| chosen.set(Some(v)))
                }} />
            }
            { match &found {
                Some(f) => html! { <p class="muted small" data-testid="unit-rollout-targets">{ format!("Runs on {}", f.targets.join(", ")) }</p> },
                None if !offered.loading => html! { <p class="muted">{ "None of its targets offers this action now: a target has to be active and to have a revision applied." }</p> },
                None => html! {},
            } }
            <p class="muted">{ "Each target runs it from the revision that it is on, in turn through the stable revision's phases: approvals, waves, baseline and bake, and failure budgets." }</p>
        </Confirm>
    }
}

/// What the actions of a unit's page do: a click names the unit and the
/// action, and opens the rollout dialog (render `dialog` on the page).
pub struct UnitRollouts {
    pub on_action: Callback<(String, ActionInfo)>,
    pub dialog: Html,
}

#[hook]
pub fn use_unit_rollout() -> UnitRollouts {
    let open = use_state(|| None::<(String, ActionInfo)>);
    let on_action = {
        let open = open.clone();
        Callback::from(move |picked| open.set(Some(picked)))
    };
    let dialog = match &*open {
        Some((unit, action)) => {
            let on_close = {
                let open = open.clone();
                Callback::from(move |_| open.set(None))
            };
            html! { <UnitRollout unit={unit.clone()} action={action.clone()} {on_close} /> }
        }
        None => html! {},
    };
    UnitRollouts { on_action, dialog }
}

#[derive(Properties, PartialEq)]
pub struct UnitActionsProps {
    /// Its path.
    pub unit: String,
    pub actions: Vec<ActionInfo>,
    pub on_action: Callback<(String, ActionInfo)>,
    /// Set where it can be checked for drift.
    #[prop_or_default]
    pub on_check_drift: Option<Callback<()>>,
    /// What comes before all else, where how it stands calls for it.
    #[prop_or_default]
    pub first: Vec<MenuItem>,
    #[prop_or_default]
    pub testid: Option<AttrValue>,
}

/// What can be done about a unit wherever it is, as one split button: its
/// repair where it drifted, or whatever else is called for, its own actions, then a check for drift.
#[function_component(UnitActions)]
pub fn unit_actions(props: &UnitActionsProps) -> Html {
    let own = props.actions.iter().map(|a| {
        let (on_action, picked) = (props.on_action.clone(), (props.unit.clone(), a.clone()));
        let onclick = Callback::from(move |_: MouseEvent| on_action.emit(picked.clone()));
        let what = a.description.as_deref().unwrap_or("Runs it");
        MenuItem::new(rollout_item_label(a), onclick).title(format!("{what}, on every target"))
    });
    let check = props
        .on_check_drift
        .as_ref()
        .map(|check| super::drift_item(check, "Look for drift on every target that it is on"));
    let items: Vec<MenuItem> = props
        .first
        .clone()
        .into_iter()
        .chain(own)
        .chain(check)
        .collect();
    html! {
        <SplitButton {items} menu_label={format!("More actions for {}", props.unit)}
            testid={props.testid.clone()} />
    }
}
