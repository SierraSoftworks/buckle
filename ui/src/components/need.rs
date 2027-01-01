//! A `needs` entry (`host/docker`, `nomad/grey@home`, `group:core`), as a
//! link to the unit where it names one.

use yew::prelude::*;

use crate::app::Route;
use crate::components::RouteLink;

pub fn need(entry: &str) -> Html {
    let unit = entry.split_once('@').map_or(entry, |(unit, _)| unit);
    if !unit.contains('/') {
        return html! { <span class="mono">{ entry.to_owned() }</span> };
    }
    html! { <RouteLink to={Route::path(unit)} classes="mono">{ entry.to_owned() }</RouteLink> }
}
