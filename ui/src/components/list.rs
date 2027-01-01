//! What the two lists, of units and of targets, have in common: tabs by
//! state, and rows that open on a click anywhere.

use buckle_api::State;
use web_sys::MouseEvent;
use yew::prelude::*;
use yew_router::prelude::Navigator;
use yewi::{NavTarget, Size, TabLink, TabNav, TabsVariant};

use crate::app::Route;
use crate::components::ui::state_icon;
use crate::logic::tone::slug;

/// The state a query names by its [`slug`].
pub fn named_state(show: &str) -> Option<State> {
    State::ALL.into_iter().find(|s| slug(*s) == show)
}

/// The list narrowed to one state: a tab for each that anything is in, and
/// for the one shown, each keeping what else the query (`others`) asks.
pub fn state_tabs(
    route: &Route,
    counts: &[(State, usize)],
    show: Option<State>,
    others: &[(&'static str, String)],
) -> Html {
    let tab = |state: Option<State>, count: usize| {
        let query = state
            .map(|s| ("show", slug(s)))
            .into_iter()
            .chain(others.iter().filter(|(_, v)| !v.is_empty()).cloned());
        html! {
            <TabLink href={NavTarget::route(route.clone()).query(query)} current={state == show} count={count.to_string()}>
                { match state {
                    Some(s) => html! { <span class="tab-state">{ state_icon(s) }{ s.label() }</span> },
                    None => html! { "all" },
                } }
            </TabLink>
        }
    };
    let mut worst_first = State::ALL;
    worst_first.sort();
    let of = |state| counts.iter().find(|c| c.0 == state).map_or(0, |c| c.1);
    html! {
        <TabNav label="Show" variant={TabsVariant::Pill} size={Size::Small}>
            { tab(None, counts.iter().map(|c| c.1).sum()) }
            { for worst_first.into_iter().filter(|s| of(*s) > 0 || show == Some(*s)).map(|s| tab(Some(s), of(s))) }
        </TabNav>
    }
}

/// Opens `to` for a click on a row, but not on a control of its own.
pub fn open_row(navigator: Option<Navigator>, to: Route) -> Callback<MouseEvent> {
    Callback::from(move |e: MouseEvent| {
        let own = e
            .target_dyn_into::<web_sys::Element>()
            .and_then(|t| t.closest("a, button, input").ok().flatten())
            .is_some();
        if let (false, Some(n)) = (own, &navigator) {
            n.push(&to);
        }
    })
}
