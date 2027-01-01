//! What was changed outside Buckle on a target, by unit, with the way to put
//! it back.

use buckle_api::{DriftItem, RepairScope};
use chrono::{DateTime, Utc};
use yew::prelude::*;

use super::revision::RevisionAsk;
use super::{Button, DiffView, Panel, secret_text};
use crate::logic::format::relative;

#[derive(Properties, PartialEq)]
pub struct DriftPanelProps {
    pub target: AttrValue,
    pub drift: Vec<DriftItem>,
    pub now: DateTime<Utc>,
    /// Set where the operator may repair it.
    pub on_repair: Option<Callback<RevisionAsk>>,
    #[prop_or_default]
    pub subtitle: Option<AttrValue>,
    /// What stands above the units.
    #[prop_or_default]
    pub children: Html,
}

#[function_component(DriftPanel)]
pub fn drift_panel(props: &DriftPanelProps) -> Html {
    let repair = |units: Vec<String>, label: &'static str, small: bool| {
        let scope = RepairScope {
            target: Some(props.target.to_string()),
            units,
        };
        let title = format!("Repair {scope}");
        props.on_repair.clone().map(|ask| {
            let onclick = Callback::from(move |_: MouseEvent| {
                ask.emit(RevisionAsk::Repair(scope.clone()));
            });
            html! { <Button {small} {title} {onclick}>{ label }</Button> }
        })
    };
    let mut units: Vec<&str> = props.drift.iter().map(|i| i.module.as_str()).collect();
    units.dedup();
    let actions = match units.as_slice() {
        // Its one unit, or what differs is not known.
        [] | [_] => repair(Vec::new(), "Repair…", false),
        _ => repair(Vec::new(), "Repair all…", false),
    };
    html! {
        <Panel title="Drift" subtitle={props.subtitle.clone()} actions={actions.unwrap_or_default()}>
            <div data-testid="drift">
                { props.children.clone() }
                { for units.iter().map(|unit| html! {
                    <section key={unit.to_string()} aria-label={format!("Drift of {unit}")}>
                        if units.len() > 1 {
                            <h3 class="subhead drift__unit">
                                <span class="mono">{ unit.to_string() }</span>
                                { repair(vec![unit.to_string()], "Repair…", true).unwrap_or_default() }
                            </h3>
                        }
                        { for props.drift.iter().filter(|i| i.module == *unit).map(|i| item(i, props.now)) }
                    </section>
                }) }
            </div>
        </Panel>
    }
}

/// Each resource of a unit that differs, with how.
pub fn drift_items(drift: &[DriftItem], now: DateTime<Utc>) -> Html {
    html! { <>{ for drift.iter().map(|i| item(i, now)) }</> }
}

fn item(item: &DriftItem, now: DateTime<Utc>) -> Html {
    html! {
        <div class="drift">
            <p class="drift__head">
                <span class="mono">{ format!("{}[{}]", item.kind, item.key) }</span>
                <span class="muted">{ secret_text(&item.summary) }</span>
                if let Some(at) = item.detected_at { <span class="muted small">{ relative(at, now) }</span> }
            </p>
            if let Some(u) = &item.unified { <DiffView unified={u.clone()} bare=true /> }
        </div>
    }
}
