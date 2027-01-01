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
    #[at("/units")]
    Units,
    #[at("/units/:driver/:name")]
    Unit { driver: String, name: String },
    #[at("/targets")]
    Targets,
    #[at("/targets/:id")]
    Target { id: String },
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
    /// The page of a target, or of the Terraform unit that `stack:NAME`
    /// stands for.
    pub fn target(id: &str) -> Route {
        match id.strip_prefix(crate::logic::units::STACK_PREFIX) {
            Some(name) => Route::path(&format!("terraform/{name}")),
            None => Route::Target { id: id.to_owned() },
        }
    }

    /// The page of the unit at `path` (`nomad/web`).
    pub fn path(path: &str) -> Route {
        match path.split_once('/') {
            Some((driver, name)) => Route::Unit {
                driver: driver.to_owned(),
                name: name.to_owned(),
            },
            None => Route::Units,
        }
    }

    /// What a rollout's row is about: its unit, or the target whose units it
    /// has.
    pub fn unit(entry: &buckle_api::RolloutHost) -> Route {
        match &entry.unit {
            Some(path) => Route::path(path),
            None => Route::target(&entry.host),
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
        Route::Units => html! { <pages::units::Units /> },
        Route::Unit { driver, name } => html! { <pages::unit::UnitPage {driver} {name} /> },
        Route::Targets => html! { <pages::targets::Targets /> },
        Route::Target { id } => html! { <pages::target::TargetPage {id} /> },
        // Revisions and rollouts are one history now.
        Route::Schedules => html! { <pages::schedules::Schedules /> },
        Route::Schedule { name } => html! { <pages::schedule::SchedulePage {name} /> },
        Route::Revisions => html! { <Redirect<Route> to={Route::Rollouts} /> },
        Route::Audit => html! { <pages::audit::Audit /> },
        Route::NotFound => html! { <pages::NotFound /> },
    }
}
