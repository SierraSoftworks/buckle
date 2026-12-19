//! A Terraform stack's actions behind one split button, the same on the
//! list and on its page, with the dialogs they open.

use buckle_api::{RolloutSummary, StackSummary};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;
use yew_router::prelude::*;

use super::actions::audit_item;
use super::modal::Modal;
use super::revision::{RevisionAsk, use_revision_actions};
use super::ui::Copyable;
use super::{Button, Confirm, Kind, MenuItem, SplitButton, use_drift_check, use_toast};
use crate::api;
use crate::app::Route;
use crate::hooks::Fetch;
use crate::logic::stacks::{StackAction, actions, changes_stacks};
use crate::logic::units::stack_target;
use crate::store::use_live;

/// Fetches again when a stack changed since `fetch` was answered.
#[hook]
pub fn use_stack_changes<T: 'static>(fetch: &Fetch<T>) {
    let live = use_live();
    let at = fetch.data.as_ref().map(|d| d.0);
    // The newest such event: one that arrives during a fetch makes for
    // another, and a fetch that failed is not tried again for the same one.
    let newest = at.and_then(|at| {
        live.log
            .numbered_since(at)?
            .filter(|(_, e)| changes_stacks(e))
            .map(|(seq, _)| seq)
            .last()
    });
    let reload = fetch.reload.clone();
    use_effect_with(newest, move |newest| {
        if newest.is_some() {
            reload.emit(());
        }
        || ()
    });
}

/// What a page does with its stacks' actions; render `dialog` on it.
pub struct StackActions {
    pub on_ask: Callback<(StackSummary, StackAction)>,
    pub dialog: Html,
}

/// Runs what is asked of a stack, after a dialog where one is due;
/// `on_done` follows (to reload what the page shows).
#[hook]
pub fn use_stack_actions(on_done: Callback<()>) -> StackActions {
    let toast = use_toast();
    let navigator = use_navigator();
    let check = use_drift_check(on_done.clone());
    let revisions = use_revision_actions();
    let rollouts = use_state(Vec::<RolloutSummary>::new);
    let ask = use_state(|| None::<(StackSummary, StackAction)>);
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);

    let on_ask = {
        let (ask, error, toast) = (ask.clone(), error.clone(), toast.clone());
        let (open, rollouts) = (revisions.open.clone(), rollouts.clone());
        Callback::from(
            move |(s, action): (StackSummary, StackAction)| match action {
                StackAction::Approve => {
                    if let (Some(n), Some(r)) = (&navigator, &s.rollout) {
                        let area = [("area", s.name.clone())];
                        let _ = n.push_with_query(&Route::rollout(&r.id), &area);
                    }
                }
                StackAction::CheckDrift => check.emit((vec![stack_target(&s.name)], None)),
                StackAction::Reapply => {
                    let (toast, open, rollouts) = (toast.clone(), open.clone(), rollouts.clone());
                    spawn_local(async move {
                        let (found, running) =
                            futures::future::join(api::revisions(0), api::rollouts(0)).await;
                        rollouts.set(running.map(|p| p.items).unwrap_or_default());
                        match found.map(|p| p.items.into_iter().find(|r| r.is_stable)) {
                            Ok(Some(stable)) => open.emit(RevisionAsk::Reapply(stable)),
                            Ok(None) => toast.error("There is no stable revision to re-apply yet."),
                            Err(e) => toast.error(format!("The stable revision is unknown: {e}")),
                        }
                    });
                }
                StackAction::Unlock | StackAction::PushState => {
                    error.set(None);
                    ask.set(Some((s, action)));
                }
            },
        )
    };

    let close = {
        let ask = ask.clone();
        Callback::from(move |()| ask.set(None))
    };
    let unlock = {
        let (ask, busy, error) = (ask.clone(), busy.clone(), error.clone());
        Callback::from(move |reason: String| {
            let Some((s, _)) = (*ask).clone() else { return };
            let (ask, busy, error, toast, on_done) = (
                ask.clone(),
                busy.clone(),
                error.clone(),
                toast.clone(),
                on_done.clone(),
            );
            busy.set(true);
            spawn_local(async move {
                match api::unlock_stack(&s.name, reason).await {
                    Ok(_) => {
                        toast.ok(format!("{} is unlocked.", s.name));
                        ask.set(None);
                        on_done.emit(());
                    }
                    Err(e) => error.set(Some(e.to_string())),
                }
                busy.set(false);
            });
        })
    };
    let own = (*ask).as_ref().map(|(s, action)| match action {
        StackAction::PushState => push_state(s, close.clone()),
        _ => html! {
            <Confirm title={format!("Unlock {}", s.name)} confirm_label={format!("Unlock {}", s.name)} danger=true
                type_to_confirm={AttrValue::from(s.name.clone())} note_required=true
                note_placeholder="How you know that the run is over" busy={*busy} error={(*error).clone()}
                on_confirm={unlock} on_cancel={close}>
                { unlock_warning(s) }
            </Confirm>
        },
    });
    StackActions {
        on_ask,
        dialog: html! { <>
            { own.unwrap_or_default() }
            { revisions.dialog(&rollouts) }
        </> },
    }
}

fn unlock_warning(s: &StackSummary) -> Html {
    let Some(lock) = &s.lock else {
        return html! { <p>{ "Its lock is free by now." }</p> };
    };
    if lock.finished {
        return html! {
            <p>{ format!("The run on {} is over, but its state is not in the store yet. Unlocking gives up on it: what the run changed would then be missing from the state.", lock.host) }</p>
        };
    }
    html! { <>
        <p>{ format!("{} may still be running OpenTofu. A second run beside it can create the same resources twice, so make sure that the first one is over: that the host is switched off, say.", lock.host) }</p>
        <p class="muted">{ "What that run changed may be missing from the state. The next plan then offers to create it again: import it instead." }</p>
    </> }
}

/// How a stack that exists elsewhere gets its state. Only a runner can
/// encrypt one, so it is done there.
fn push_state(s: &StackSummary, close: Callback<()>) -> Html {
    let command = format!(
        "terraform state pull | sudo buckle stack state push {} -",
        s.name
    );
    let footer = {
        let close = close.clone();
        html! { <Button onclick={Callback::from(move |_: MouseEvent| close.emit(()))}>{ "Done" }</Button> }
    };
    let host = match &s.host {
        Some(host) => html! { <span class="mono">{ host.clone() }</span> },
        None => html! { { format!("a host of the runner {}", s.info.runner) } },
    };
    html! {
        <Modal title={format!("Give {} a state", s.name)} on_close={close} {footer}>
            <p>{ "If its resources exist already, bring their state before the first apply, or they are made a second time. The state is encrypted before it leaves the runner, so run this on " }{ host }{ ", in the directory Terraform manages them from now:" }</p>
            <p><Copyable text={command} /></p>
            <p class="muted">{ "Then re-plan the stack in its rollout, which compares it with that state. A stack whose resources do not exist yet needs none: approve its first plan." }</p>
        </Modal>
    }
}

#[derive(Properties, PartialEq)]
pub struct StackButtonProps {
    pub stack: StackSummary,
    pub on_ask: Callback<(StackSummary, StackAction)>,
    #[prop_or_default]
    pub small: bool,
    pub testid: AttrValue,
}

#[function_component(StackButton)]
pub fn stack_button(props: &StackButtonProps) -> Html {
    let navigator = use_navigator();
    let mut items: Vec<MenuItem> = actions(&props.stack)
        .into_iter()
        .map(|a| {
            let (on_ask, s) = (props.on_ask.clone(), props.stack.clone());
            let onclick = Callback::from(move |_: MouseEvent| on_ask.emit((s.clone(), a)));
            let item = MenuItem::new(a.label(), onclick);
            match a {
                StackAction::Approve if !props.small => item.kind(Kind::Primary),
                StackAction::Unlock => item.danger(),
                _ => item,
            }
        })
        .collect();
    items.push(audit_item(navigator, &stack_target(&props.stack.name)));
    html! {
        <SplitButton {items} small={props.small} testid={props.testid.clone()}
            menu_label={format!("More actions for {}", props.stack.name)} />
    }
}
