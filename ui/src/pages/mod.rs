//! One module per page of design §12.

pub mod add_agent;
pub mod add_cluster;
pub mod audit;
pub mod cluster;
pub mod host;
pub mod overview;
pub mod rollout;
pub mod rollouts;
pub mod schedule;
pub mod schedules;
pub mod target;
pub mod targets;
pub mod terraform;
pub mod unit;
pub mod units;
mod units_card;

use yew::prelude::*;

use crate::app::Route;
use crate::components::Empty;

#[function_component(NotFound)]
pub fn not_found() -> Html {
    html! {
        <div class="page">
            <Empty title="Nothing here" message="This address is not a page of Buckle.">
                <yewi::Button href={yewi::NavTarget::route(Route::Overview)}>{ "Go to the overview" }</yewi::Button>
            </Empty>
        </div>
    }
}
