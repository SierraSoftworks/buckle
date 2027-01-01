//! Units: everything that Buckle manages, whichever driver does it, each on
//! one line with where it is and how it stands. Asked for a page at a time,
//! the most pressing first, since a fleet can have thousands.

use buckle_api::{UnitList, UnitState};
use serde::{Deserialize, Serialize};
use yew::prelude::*;
use yew_router::prelude::*;

use crate::api::{self, ApiError};
use crate::app::Route;
use crate::components::list::{named_state, open_row, state_tabs};
use crate::components::ui::StatusLine;
use crate::components::{
    Button, Empty, ErrorState, Loading, PageHead, Panel, Refresh, RouteLink, Segmented,
};
use crate::hooks::{use_fetch, use_placement_changes};
use crate::logic::format::count;
use crate::logic::tone::slug;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Query {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    q: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    driver: String,
    /// A state, by its slug.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    show: String,
}

/// The first `pages` pages of what `query` asks for.
async fn list(query: Query, pages: usize) -> Result<UnitList, ApiError> {
    let state = named_state(&query.show);
    let mut all = api::units(&query.q, &query.driver, state, None).await?;
    for _ in 1..pages {
        let Some(after) = all.next.take() else { break };
        let more = api::units(&query.q, &query.driver, state, Some(&after)).await?;
        all.items.extend(more.items);
        all.next = more.next;
    }
    Ok(all)
}

#[function_component(Units)]
pub fn units() -> Html {
    let navigator = use_navigator();
    let query: Query = use_location()
        .and_then(|l| l.query::<Query>().ok())
        .unwrap_or_default();
    let pages = use_state_eq(|| 1);
    {
        let pages = pages.clone();
        use_effect_with(query.clone(), move |_| pages.set(1));
    }
    let data = use_fetch((query.clone(), *pages), |(query, pages)| list(query, pages));
    use_placement_changes(&data);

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
    let more = {
        let pages = pages.clone();
        Callback::from(move |_: MouseEvent| pages.set(*pages + 1))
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
            let others = [("q", query.q.clone()), ("driver", query.driver.clone())];
            let drivers = std::iter::once("all").chain(l.drivers.iter().map(String::as_str));
            html! { <>
                <div class="toolbar">
                    <Segmented label="Driver" testid="unit-drivers"
                        value={if query.driver.is_empty() { "all".to_owned() } else { query.driver.clone() }}
                        options={drivers.map(|d| (d.to_owned().into(), d.to_owned().into())).collect::<Vec<_>>()}
                        on_change={on_driver} />
                    { state_tabs(&Route::Units, &counts, named_state(&query.show), &others) }
                </div>
                if l.items.is_empty() {
                    <Empty title="No units match" message="Clear the search or choose another filter." />
                } else {
                    <yewi::SimpleTable variant={yewi::TableVariant::Ruled} wrap=true attrs={yewi::attrs! { "data-testid" => "units-table" }}>
                        <thead><tr>
                            <th scope="col">{ "Unit" }</th>
                            <th scope="col">{ "Status" }</th>
                        </tr></thead>
                        <tbody>{ for l.items.iter().map(|u| row(u, navigator.clone())) }</tbody>
                    </yewi::SimpleTable>
                    if l.next.is_some() {
                        <div class="list-more"><Button onclick={more}>{ "Show more" }</Button></div>
                    }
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

fn row(u: &UnitState, navigator: Option<Navigator>) -> Html {
    let to = Route::path(&u.unit);
    let on = match &u.target {
        Some(target) => format!("on {target}"),
        None if u.unit.starts_with("host/") => {
            format!("on {}", count(u.targets as usize, "host", "hosts"))
        }
        None => format!("on {}", count(u.targets as usize, "target", "targets")),
    };
    html! {
        <tr key={u.unit.clone()} data-unit={u.unit.clone()} data-state={slug(u.standing.state)}
            class="yi-table__row yi-table__row--clickable" onclick={open_row(navigator, to.clone())}>
            <td class="unit-name">
                <RouteLink {to} classes={classes!("mono", "strong")}>{ u.unit.clone() }</RouteLink>
                <span class="cell-sub">{ on }</span>
            </td>
            <td class="cell-state"><StatusLine of={u.standing.clone()} /></td>
        </tr>
    }
}
