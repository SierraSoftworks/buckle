//! The application root: routes, the session gate, and the contexts every
//! page reads (who is signed in, the live store, toasts).

use buckle_api::Me;
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;
use yew_router::prelude::*;

use crate::api::{self, ApiError};
use crate::components::shell::Shell;
use crate::components::{Loading, ToastHost};
use crate::pages;
use crate::store::LiveProvider;

#[derive(Clone, Routable, PartialEq, Debug)]
pub enum Route {
    #[at("/")]
    Overview,
    #[at("/rollouts")]
    Rollouts,
    #[at("/rollouts/:id")]
    Rollout { id: String },
    #[at("/hosts")]
    Hosts,
    #[at("/hosts/:id")]
    Host { id: String },
    #[at("/workloads")]
    Workloads,
    #[at("/workloads/:name")]
    Workload { name: String },
    #[at("/clusters")]
    Clusters,
    #[at("/clusters/:id")]
    Cluster { id: String },
    #[at("/stacks")]
    Stacks,
    #[at("/stacks/:name")]
    Stack { name: String },
    #[at("/schedules")]
    Schedules,
    #[at("/schedules/:name")]
    Schedule { name: String },
    #[at("/revisions")]
    Revisions,
    #[at("/audit")]
    Audit,
    #[not_found]
    #[at("/404")]
    NotFound,
}

impl Route {
    /// A target's page: a cluster's or a stack's own, else the host's.
    pub fn target(id: &str, kind: buckle_api::TargetKind) -> Route {
        match kind {
            buckle_api::TargetKind::Cluster | buckle_api::TargetKind::Workload => {
                Route::Cluster { id: id.to_owned() }
            }
            buckle_api::TargetKind::Stack => Route::Stack {
                name: crate::logic::units::stack_name(id).to_owned(),
            },
            buckle_api::TargetKind::Host => Route::Host { id: id.to_owned() },
        }
    }

    /// A rollout unit's page: a placement opens its workload, else the
    /// target's own page.
    pub fn unit(entry: &buckle_api::RolloutHost) -> Route {
        match &entry.workload {
            Some(name) => Route::Workload { name: name.clone() },
            None => Route::target(&entry.host, entry.kind),
        }
    }

    /// A rollout's page, addressed by its `word.word.word` name where it has
    /// one (the API resolves names) and by its id otherwise.
    pub fn rollout(id: &str) -> Route {
        Route::Rollout {
            id: buckle_api::rollout_name(id).unwrap_or_else(|| id.to_string()),
        }
    }
}

/// Who is using the UI, as `/me` said.
#[derive(Clone, PartialEq, Debug)]
pub enum Session {
    Loading,
    SignedIn(Me),
    /// The server has no sign-in configured. `admin` is whether its
    /// `admin_acl` (absent: everyone) admits this request's metadata.
    Open {
        admin: bool,
    },
    /// On the way to the sign-in page.
    Redirecting,
    Forbidden(String),
    Error(String),
}

#[derive(Clone, PartialEq, Debug)]
pub struct Auth {
    pub session: Session,
    /// The deployment `/me` named (`web.environment`).
    pub environment: Option<buckle_api::Environment>,
}

impl Auth {
    /// Whether to offer administrative actions. Hiding them is a courtesy:
    /// the server enforces `admin_acl` regardless, and a refusal is shown.
    pub fn is_admin(&self) -> bool {
        match &self.session {
            Session::SignedIn(me) => me.is_admin,
            Session::Open { admin } => *admin,
            _ => false,
        }
    }
}

#[hook]
pub fn use_auth() -> Auth {
    use_context::<Auth>().unwrap_or(Auth {
        session: Session::Loading,
        environment: None,
    })
}

#[function_component(App)]
pub fn app() -> Html {
    let session = use_state(|| Session::Loading);
    let environment = use_state(|| None::<buckle_api::Environment>);
    {
        let session = session.clone();
        let environment = environment.clone();
        use_effect_with((), move |_| {
            spawn_local(async move {
                let me = api::me().await;
                if let Ok(Some(me)) = &me {
                    crate::components::environment::title(me.environment.as_ref());
                    environment.set(me.environment.clone());
                }
                session.set(match me {
                    Ok(Some(me)) if me.anonymous => Session::Open { admin: me.is_admin },
                    Ok(Some(me)) => Session::SignedIn(me),
                    // A server from before `Me::anonymous` answered 204.
                    Ok(None) => Session::Open { admin: true },
                    Err(ApiError::Unauthorized) => {
                        crate::auth::begin_login();
                        Session::Redirecting
                    }
                    Err(ApiError::Forbidden(m)) => Session::Forbidden(m),
                    Err(e) => Session::Error(e.to_string()),
                });
            });
            || ()
        });
    }

    let auth = Auth {
        session: (*session).clone(),
        environment: (*environment).clone(),
    };
    let body = match &*session {
        Session::Loading => {
            html! { <div class="splash"><Loading label="Connecting to Buckle…" /></div> }
        }
        Session::Redirecting => html! {
            <div class="splash" data-testid="signing-in">
                <Loading label="Your session has ended. Taking you to sign in…" />
            </div>
        },
        Session::Forbidden(m) => html! {
            <div class="splash">
                <yewi::ErrorState title="Not permitted">
                    { if m.is_empty() { "Your account is not allowed to use Buckle." } else { m.as_str() } }
                </yewi::ErrorState>
            </div>
        },
        Session::Error(m) => html! {
            <div class="splash">
                <yewi::ErrorState title="Buckle could not be reached"
                    on_retry={Callback::from(|()| { let _ = crate::util::window().location().reload(); })}>
                    { m.clone() }
                </yewi::ErrorState>
            </div>
        },
        Session::SignedIn(_) | Session::Open { .. } => html! {
            <LiveProvider>
                <Shell>
                    <Switch<Route> render={switch} />
                </Shell>
            </LiveProvider>
        },
    };

    html! {
        <BrowserRouter>
            <ContextProvider<Auth> context={auth}>
                <ToastHost>{ body }</ToastHost>
            </ContextProvider<Auth>>
        </BrowserRouter>
    }
}

fn switch(route: Route) -> Html {
    match route {
        Route::Overview => html! { <pages::overview::OverviewPage /> },
        Route::Rollouts => html! { <pages::rollouts::Rollouts /> },
        Route::Rollout { id } => html! { <pages::rollout::RolloutPage {id} /> },
        Route::Hosts => html! { <pages::hosts::Hosts /> },
        Route::Host { id } => html! { <pages::host::HostPage {id} /> },
        Route::Workloads => html! { <pages::workloads::Workloads /> },
        Route::Workload { name } => html! { <pages::workload::WorkloadPage {name} /> },
        Route::Clusters => html! { <pages::clusters::Clusters /> },
        Route::Cluster { id } => html! { <pages::cluster::ClusterPage {id} /> },
        Route::Stacks => html! { <pages::stacks::Stacks /> },
        Route::Stack { name } => html! { <pages::stack::StackPage {name} /> },
        // Revisions and rollouts are one history now.
        Route::Schedules => html! { <pages::schedules::Schedules /> },
        Route::Schedule { name } => html! { <pages::schedule::SchedulePage {name} /> },
        Route::Revisions => html! { <Redirect<Route> to={Route::Rollouts} /> },
        Route::Audit => html! { <pages::audit::Audit /> },
        Route::NotFound => html! { <pages::NotFound /> },
    }
}
