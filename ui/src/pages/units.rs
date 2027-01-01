//! Units: everything that Buckle manages, whichever driver does it, each on
//! one line with where it is and how it stands. Asked for a page at a time,
//! the most pressing first, since a fleet can have thousands.

use std::cell::Cell;
use std::rc::Rc;

use buckle_api::{State, UnitList, UnitState};
use serde::{Deserialize, Serialize};
use yew::prelude::*;
use yew_router::prelude::*;

use crate::api;
use crate::app::Route;
use crate::components::list::{named_state, open_row, show_more, stale, state_tabs};
use crate::components::ui::StatusLine;
use crate::components::{
    Button, Empty, ErrorState, Kind, Loading, PageHead, Panel, Refresh, RouteLink, Segmented,
};
use crate::hooks::{Listed, pages_of, use_changes, use_fetch, use_more};
use crate::logic::format::count;
use crate::logic::moves::Shows;
use crate::logic::tone::slug;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Query {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    q: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    driver: String,
    /// Those on one target alone.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    target: String,
    /// A state, by its slug.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    show: String,
}

impl Listed for UnitList {
    fn next(&self) -> Option<&str> {
        self.next.as_deref()
    }

    fn extend(&mut self, page: Self) {
        let new = page.items.into_iter();
        let new: Vec<_> = new
            .filter(|u| !self.items.iter().any(|held| held.unit == u.unit))
            .collect();
        self.items.extend(new);
        self.next = page.next;
    }
}

#[function_component(Units)]
pub fn units() -> Html {
    let navigator = use_navigator();
    let query: Query = use_location()
        .and_then(|l| l.query::<Query>().ok())
        .unwrap_or_default();
    // How many pages are shown, back to one with another question.
    let pages = use_memo(query.clone(), |_| Rc::new(Cell::new(1)));
    let data = {
        let pages = pages.clone();
        use_fetch(query.clone(), move |query| {
            let pages = pages.get();
            async move { pages_of(pages, |after| page(query.clone(), after)).await }
        })
    };
    use_changes(
        &data,
        match query.target.as_str() {
            "" => Shows::Everything,
            target => Shows::Target(target.to_owned()),
        },
    );
    let more = {
        let query = query.clone();
        use_more(&data, (*pages).clone(), move |after| {
            page(query.clone(), after)
        })
    };

    let on_driver = {
        let (navigator, query) = (navigator.clone(), query.clone());
        Callback::from(move |v: AttrValue| {
            let driver = match v.as_str() {
                "all" => String::new(),
                v => v.to_owned(),
            };
            if let Some(n) = &navigator {
                let query = Query {
                    driver,
                    ..query.clone()
                };
                let _ = n.replace_with_query(&Route::Units, &query);
            }
        })
    };
    let anywhere = {
        let (navigator, query) = (navigator.clone(), query.clone());
        Callback::from(move |_: MouseEvent| {
            if let Some(n) = &navigator {
                let query = Query {
                    target: String::new(),
                    ..query.clone()
                };
                let _ = n.replace_with_query(&Route::Units, &query);
            }
        })
    };

    let body = match (data.value(), &data.error) {
        (None, Some(e)) => html! { <ErrorState error={e.clone()} retry={data.reload.clone()} /> },
        (None, None) => html! { <Loading label="Loading units…" /> },
        (Some(l), _) if l.drivers.is_empty() => html! {
            <Empty title="No units yet"
                message="A folder DRIVER/NAME with a unit.yaml in the repository is a unit. It appears here once a rollout has put it on a target." />
        },
        (Some(l), _) => {
            let counts: Vec<_> = l
                .counts
                .iter()
                .map(|c| (c.state, c.count as usize))
                .collect();
            let others = [
                ("q", query.q.clone()),
                ("driver", query.driver.clone()),
                ("target", query.target.clone()),
            ];
            let drivers = std::iter::once("all").chain(l.drivers.iter().map(String::as_str));
            html! { <>
                <div class="toolbar">
                    <Segmented label="Driver" testid="unit-drivers"
                        value={if query.driver.is_empty() { "all".to_owned() } else { query.driver.clone() }}
                        options={drivers.map(|d| (d.to_owned().into(), d.to_owned().into())).collect::<Vec<_>>()}
                        on_change={on_driver} />
                    { state_tabs(&Route::Units, &counts, named_state(&query.show), &others) }
                    if !query.target.is_empty() {
                        <span class="toolbar__filter" data-testid="on-target">
                            { "on " }<RouteLink to={Route::target(&query.target)} classes="mono">{ query.target.clone() }</RouteLink>
                            <Button small=true kind={Kind::Subtle} onclick={anywhere}>{ "Show all" }</Button>
                        </span>
                    }
                </div>
                { stale(&data) }
                if l.items.is_empty() {
                    <Empty title="No units match" message="Clear the search or choose another filter." />
                } else {
                    <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true class="table--stacks" attrs={yewi::attrs! { "data-testid" => "units-table" }}>
                        <thead><tr>
                            <th scope="col">{ "Unit" }</th>
                            <th scope="col">{ "Status" }</th>
                        </tr></thead>
                        <tbody>{ for l.items.iter().map(|u| row(u, navigator.clone())) }</tbody>
                    </yewi::SimpleTable>
                    { show_more(&more, l.items.len(), shown_of(l, named_state(&query.show))) }
                }
            </> }
        }
    };

    html! {
        <div class="page page--wide">
            <PageHead title="Units" subtitle={html! { "What Buckle manages, whichever driver does it." }}
                actions={html! { <Refresh loading={data.loading} reload={data.reload.clone()} /> }} />
            <Panel>{ body }</Panel>
        </div>
    }
}

/// The page of the list after `after`, for what `query` asks.
async fn page(query: Query, after: Option<String>) -> Result<UnitList, api::ApiError> {
    let state = named_state(&query.show);
    let (q, driver, target) = (&query.q, &query.driver, &query.target);
    api::units(q, driver, target, state, after.as_deref()).await
}

/// How many units the list has in all, of which it may show the first.
fn shown_of(l: &UnitList, state: Option<State>) -> usize {
    let of = l.counts.iter();
    let of = of.filter(|c| state.is_none_or(|s| c.state == s));
    of.map(|c| c.count as usize).sum()
}

/// Where a unit is, and on how many of those targets it stands as the list
/// says where it is not on all.
fn on_text(u: &UnitState) -> String {
    let (one, many) = match u.unit.starts_with("host/") {
        true => ("host", "hosts"),
        false => ("target", "targets"),
    };
    let on = count(u.targets as usize, one, many);
    let so = u.counts.iter().find(|c| c.state == u.standing.state);
    match (&u.target, so) {
        (Some(target), _) => format!("on {target}"),
        (None, Some(so)) if so.count < u.targets => {
            format!("on {on}, {} {}", so.count, so.state.label())
        }
        (None, _) => format!("on {on}"),
    }
}

fn row(u: &UnitState, navigator: Option<Navigator>) -> Html {
    let to = Route::path(&u.unit);
    html! {
        <tr key={u.unit.clone()} data-unit={u.unit.clone()} data-state={slug(u.standing.state)}
            class="yi-table__row yi-table__row--clickable" onclick={open_row(navigator, to.clone(), Vec::new())}>
            <td class="unit-name">
                <RouteLink {to} classes={classes!("mono", "strong")}>{ u.unit.clone() }</RouteLink>
                <span class="cell-sub">{ on_text(u) }</span>
            </td>
            <td class="cell-state"><StatusLine of={u.standing.clone()} /></td>
        </tr>
    }
}
