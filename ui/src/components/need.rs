//! A `needs` entry (`host/docker`, `nomad/grey@home`, `terraform/dns`,
//! `group:core`), as a link where the unit has a page.

use yew::prelude::*;

use crate::app::Route;
use crate::components::RouteLink;
use crate::logic::units::need_unit;

pub fn need(entry: &str) -> Html {
    let to = match need_unit(entry) {
        Some(("nomad" | "kubernetes", name)) => Route::Workload { name: name.into() },
        Some(("terraform", name)) => Route::Stack { name: name.into() },
        _ => return html! { <span class="mono">{ entry.to_owned() }</span> },
    };
    html! { <RouteLink {to} classes="mono">{ entry.to_owned() }</RouteLink> }
}
