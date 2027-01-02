//! What a run that nobody hears of any more keeps a unit from, and the way out:
//! a note for each such target, with the button that unlocks the unit there.

use buckle_api::UnitLock;
use yew::platform::spawn_local;
use yew::prelude::*;

use crate::api;
use crate::components::ui::{Note, NoteKind};
use crate::components::{Button, Confirm, use_toast};
use crate::hooks::use_now;
use crate::logic::format::relative;
use crate::logic::units::name_of;

#[derive(Properties, PartialEq)]
pub struct Props {
    /// By path.
    pub unit: String,
    pub locks: Vec<UnitLock>,
    pub admin: bool,
    pub on_done: Callback<()>,
}

/// What became of the run that holds it, where it will not end by itself.
fn why(held: &UnitLock) -> Option<(String, &'static str)> {
    let (lock, target) = (&held.lock, &held.target);
    if lock.finished {
        let what = format!("The state that the last run left on {target} is not kept yet.");
        return Some((what, "The server keeps trying. Unlocking gives up on it."));
    }
    if lock.unsure {
        return Some((
            format!("Its last {} on {target} was cut off.", lock.operation),
            "See what it changed there, then unlock the unit: the next plan compares the two.",
        ));
    }
    (!lock.online).then(|| {
        (
            format!("{} went offline during an {} on {target}.", lock.host, lock.operation),
            "When it returns, it says what became of that. Unlock the unit only if it is gone for good.",
        )
    })
}

#[function_component(UnitLocks)]
pub fn unit_locks(props: &Props) -> Html {
    let ask = use_state(|| None::<UnitLock>);
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);
    let toast = use_toast();
    let name = name_of(&props.unit).to_owned();

    let on_confirm = {
        let (ask, busy, error) = (ask.clone(), busy.clone(), error.clone());
        let (unit, on_done) = (props.unit.clone(), props.on_done.clone());
        Callback::from(move |reason: String| {
            let Some(held) = (*ask).clone() else { return };
            let (ask, busy, error) = (ask.clone(), busy.clone(), error.clone());
            let (unit, on_done, toast) = (unit.clone(), on_done.clone(), toast.clone());
            busy.set(true);
            spawn_local(async move {
                match api::unlock_unit(&unit, &held.target, reason).await {
                    Ok(_) => {
                        toast.ok(format!("{unit} is unlocked on {}.", held.target));
                        ask.set(None);
                        on_done.emit(());
                    }
                    Err(e) => error.set(Some(e.to_string())),
                }
                busy.set(false);
            });
        })
    };
    let now = use_now(30);
    let notes = props.locks.iter().filter_map(|held| {
        let (what, then) = why(held)?;
        let open = {
            let (ask, error, held) = (ask.clone(), error.clone(), held.clone());
            Callback::from(move |_: MouseEvent| {
                error.set(None);
                ask.set(Some(held.clone()));
            })
        };
        Some(html! {
            <Note key={held.target.clone()} kind={NoteKind::Danger} testid="unit-locked">
                <strong>{ what }</strong>
                { format!(" {} took the lock {}. {then} ", held.lock.host, relative(held.lock.since, now)) }
                if props.admin {
                    <Button small=true onclick={open}>{ "Unlock…" }</Button>
                }
            </Note>
        })
    });
    let on_cancel = {
        let ask = ask.clone();
        Callback::from(move |()| ask.set(None))
    };
    html! { <>
        { for notes }
        if let Some(held) = &*ask {
            <Confirm title={format!("Unlock {name} on {}", held.target)} confirm_label={format!("Unlock {name}")} danger=true
                type_to_confirm={AttrValue::from(name.clone())} note_required=true
                note_placeholder="How you know that the run is over" busy={*busy} error={(*error).clone()}
                {on_confirm} {on_cancel}>
                <p>{ format!("{} may still be at work on it. A second run beside that one can do the same things twice, so make sure that the first is over.", held.lock.host) }</p>
            </Confirm>
        }
    </> }
}
