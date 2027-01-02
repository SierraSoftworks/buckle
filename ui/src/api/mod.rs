//! A thin client over the server's `/api/v1` routes (design §12).
//!
//! Sessions are `HttpOnly` cookies the page never sees. Every mutating
//! request carries the double-submit CSRF token in `X-CSRF-Token`, fetched
//! once from `/auth/csrf` and cached. A `401` triggers one session refresh
//! (coalesced across concurrent requests, see [`crate::auth`]) and one retry;
//! a `401` that survives it sends the browser to sign in, preserving where it
//! was. A `403` on a mutation is retried once with a fresh CSRF token, since
//! a stale token is the likeliest cause; one that survives is the access
//! policy refusing, which pages show rather than hide.
//!
//! # Demo mode
//!
//! This module is the one place that knows about [`crate::fixtures`]: with
//! `?demo` every call below is answered from the in-memory demo store, so no
//! page has a demo branch of its own and none can forget one.

pub mod sse;

use std::cell::RefCell;

use buckle_api::{
    ActionRequest, ActionStarted, ApproveRequest, AuditEntry, Changes, ContinueRequest,
    CreateTarget, CsrfToken, ErrorBody, ExecutorSpec, Fleet, HostDetail, HostPatch, HostPreview,
    HostSummary, JoinOptions, JoinRequest, JoinTicket, Me, Overview, Page, PlacementList,
    PlanGroup, Plugin, RejectRequest, RevisionSummary, RolloutDetail, RolloutRuns, RolloutSummary,
    RunReport, RunSummary, StackDetail, StackList, StartActionRollout, StartRollout, State,
    UnitDetail, UnitList, UnlockStack, UnlockUnit, UpgradeRequest,
};
use gloo_net::http::{Request, RequestBuilder, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::fixtures::demo;
#[cfg(debug_assertions)]
use crate::fixtures::store as demo_store;
use crate::logic::tone::slug;
use crate::util::enc;

pub const BASE: &str = "/api/v1";
pub const CSRF_HEADER: &str = "X-CSRF-Token";

thread_local! {
    static CSRF: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Why a call did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// No session, and none could be renewed. The browser is already on its
    /// way to the sign-in page.
    Unauthorized,
    /// The access policy refused (`user_acl` or `admin_acl`).
    Forbidden(String),
    NotFound(String),
    /// The request no longer fits the state (approving a phase twice).
    Conflict(String),
    /// The server could not be reached.
    Network(String),
    Server(String),
}

impl ApiError {
    pub fn is_forbidden(&self) -> bool {
        matches!(self, ApiError::Forbidden(_))
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Unauthorized => f.write_str("Your session has ended. Signing you in again…"),
            ApiError::Forbidden(m) if m.is_empty() => {
                f.write_str("Your account is not permitted to do this.")
            }
            ApiError::Forbidden(m)
            | ApiError::NotFound(m)
            | ApiError::Conflict(m)
            | ApiError::Server(m) => f.write_str(m),
            ApiError::Network(m) => write!(f, "The server could not be reached: {m}"),
        }
    }
}

fn net(e: impl std::fmt::Display) -> ApiError {
    ApiError::Network(e.to_string())
}

async fn error_from(response: Response) -> ApiError {
    let status = response.status();
    let message = match response.json::<ErrorBody>().await {
        Ok(body) if body.advice.is_empty() => body.error,
        Ok(body) => format!("{} {}", body.error, body.advice.join(" ")),
        Err(_) => String::new(),
    };
    match status {
        401 => ApiError::Unauthorized,
        403 => ApiError::Forbidden(message),
        404 if message.is_empty() => ApiError::NotFound("That does not exist (any more).".into()),
        404 => ApiError::NotFound(message),
        409 => ApiError::Conflict(message),
        _ if message.is_empty() => {
            ApiError::Server(format!("The server answered with an error ({status})."))
        }
        _ => ApiError::Server(message),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Method {
    Get,
    Post,
    Patch,
    Delete,
}

impl Method {
    fn builder(self, url: &str) -> RequestBuilder {
        match self {
            Method::Get => Request::get(url),
            Method::Post => Request::post(url),
            Method::Patch => Request::patch(url),
            Method::Delete => Request::delete(url),
        }
    }

    fn mutating(self) -> bool {
        self != Method::Get
    }
}

/// The CSRF token, fetched once per page load.
pub async fn csrf() -> Result<String, ApiError> {
    if let Some(token) = CSRF.with(|c| c.borrow().clone()) {
        return Ok(token);
    }
    let response = Request::get(&format!("{BASE}/auth/csrf"))
        .send()
        .await
        .map_err(net)?;
    if !response.ok() {
        return Err(error_from(response).await);
    }
    let token = response.json::<CsrfToken>().await.map_err(net)?.token;
    CSRF.with(|c| *c.borrow_mut() = Some(token.clone()));
    Ok(token)
}

fn forget_csrf() {
    CSRF.with(|c| *c.borrow_mut() = None);
}

async fn attempt<B: Serialize>(
    method: Method,
    url: &str,
    body: Option<&B>,
) -> Result<Response, ApiError> {
    let mut builder = method.builder(url);
    if method.mutating() {
        builder = builder.header(CSRF_HEADER, &csrf().await?);
    }
    let request = match body {
        Some(body) => builder.json(body).map_err(net)?,
        None => builder.build().map_err(net)?,
    };
    request.send().await.map_err(net)
}

/// Sends a request with the session's rules: CSRF on mutations, one refresh
/// on a `401`, one fresh CSRF token on a `403`.
async fn send<B: Serialize>(
    method: Method,
    path: &str,
    body: Option<&B>,
) -> Result<Response, ApiError> {
    let url = format!("{BASE}{path}");
    let mut response = attempt(method, &url, body).await?;

    if response.status() == 401 {
        if crate::auth::refresh_session().await.is_ok() {
            response = attempt(method, &url, body).await?;
        }
        if response.status() == 401 {
            crate::auth::begin_login();
            return Err(ApiError::Unauthorized);
        }
    }

    if response.status() == 403 && method.mutating() {
        forget_csrf();
        response = attempt(method, &url, body).await?;
    }

    if response.ok() {
        Ok(response)
    } else {
        Err(error_from(response).await)
    }
}

async fn get<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    send::<()>(Method::Get, path, None)
        .await?
        .json::<T>()
        .await
        .map_err(|e| ApiError::Server(format!("The server's answer was unreadable: {e}")))
}

async fn write<B: Serialize, T: DeserializeOwned>(
    method: Method,
    path: &str,
    body: Option<&B>,
) -> Result<T, ApiError> {
    send(method, path, body)
        .await?
        .json::<T>()
        .await
        .map_err(|e| ApiError::Server(format!("The server's answer was unreadable: {e}")))
}

// ------------------------------------------------------------------ session

/// `GET /me`: who is asking and whether they may act. A server without
/// sign-in answers with [`Me::anonymous`] set; one from before that field
/// answered 204, read here as `None` (everything permitted).
pub async fn me() -> Result<Option<Me>, ApiError> {
    demo!(demo_store::me());
    let response = send::<()>(Method::Get, "/me", None).await?;
    if response.status() == 204 {
        return Ok(None);
    }
    response.json::<Me>().await.map(Some).map_err(net)
}

/// `POST /auth/refresh`, which re-issues the session cookie from the refresh
/// cookie. Not routed through [`send`]: it is what `send` calls on a `401`.
pub async fn refresh() -> Result<(), ApiError> {
    demo!(demo_store::refresh());
    let response = Request::post(&format!("{BASE}/auth/refresh"))
        .header(CSRF_HEADER, &csrf().await?)
        .send()
        .await
        .map_err(net)?;
    if response.ok() {
        Ok(())
    } else {
        Err(error_from(response).await)
    }
}

pub async fn logout() -> Result<(), ApiError> {
    demo!(Ok(()));
    send::<()>(Method::Post, "/auth/logout", None)
        .await
        .map(|_| ())
}

// ------------------------------------------------------------------ fleet and hosts

/// `GET /overview`: everything the Overview shows, in one answer.
pub async fn overview() -> Result<Overview, ApiError> {
    demo!(demo_store::overview());
    get("/overview").await
}

pub async fn fleet() -> Result<Fleet, ApiError> {
    demo!(demo_store::fleet());
    get("/fleet").await
}

/// What changed since an earlier answer's `next` (`GET /changes`).
pub async fn changes(since: &str) -> Result<Changes, ApiError> {
    demo!(demo_store::changes());
    get(&format!("/changes{}", query_of(&[("since", since)]))).await
}

/// A page of units (`GET /units`), narrowed to part of a name, a driver and
/// a state.
pub async fn units(
    q: &str,
    driver: &str,
    target: &str,
    state: Option<State>,
    after: Option<&str>,
) -> Result<UnitList, ApiError> {
    demo!(demo_store::units(q, driver, target, state, after));
    let state = state.map(|s| slug(s).replace('-', "_")).unwrap_or_default();
    let query = query_of(&[
        ("q", q),
        ("driver", driver),
        ("target", target),
        ("state", &state),
        ("after", after.unwrap_or_default()),
    ]);
    get(&format!("/units{query}")).await
}

/// One unit, by its path's two parts.
pub async fn unit(driver: &str, name: &str) -> Result<UnitDetail, ApiError> {
    demo!(demo_store::unit(driver, name));
    get(&format!("/units/{}/{}", enc(driver), enc(name))).await
}

/// Where the unit at `path` is, a page at a time, or on `target` alone.
pub async fn placements(
    path: &str,
    target: &str,
    after: Option<&str>,
) -> Result<PlacementList, ApiError> {
    demo!(demo_store::placements(path, target, after));
    let query = query_of(&[
        ("unit", path),
        ("target", target),
        ("after", after.unwrap_or_default()),
    ]);
    get(&format!("/placements{query}")).await
}

/// A target's detail, of one of its units alone.
pub async fn target_unit(id: &str, name: &str) -> Result<HostDetail, ApiError> {
    demo!(demo_store::target_unit(id, name));
    get(&format!("/targets/{}?unit={}", enc(id), enc(name))).await
}

/// The processes that offer drivers.
pub async fn plugins() -> Result<Vec<Plugin>, ApiError> {
    demo!(demo_store::plugins());
    get("/plugins").await
}

/// `?a=b&c=d` of what is given.
fn query_of(pairs: &[(&str, &str)]) -> String {
    let given = pairs.iter().filter(|(_, v)| !v.is_empty());
    let given: Vec<String> = given.map(|(k, v)| format!("{k}={}", enc(v))).collect();
    match given.is_empty() {
        true => String::new(),
        false => format!("?{}", given.join("&")),
    }
}

/// What needs attention, worst first: the bell's list, as webhooks get it.
pub async fn attention() -> Result<buckle_api::attention::AttentionList, ApiError> {
    demo!(Ok(demo_store::attention()));
    get("/attention").await
}

/// The host with its facts, owned resources, recent runs, health results and
/// drift: everything `/hosts/{id}/facts|state|runs` serve separately.
pub async fn host(id: &str) -> Result<HostDetail, ApiError> {
    demo!(demo_store::host(id));
    get(&format!("/hosts/{}", enc(id))).await
}

/// `GET /hosts/{id}/runs`: the host's runs, newest first. Read as a page,
/// or as the bare list servers answered with before run reports.
pub async fn host_runs(id: &str) -> Result<Vec<RunSummary>, ApiError> {
    demo!(demo_store::host_runs(id));
    let text = send::<()>(
        Method::Get,
        &format!("/hosts/{}/runs?limit=50", enc(id)),
        None,
    )
    .await?
    .text()
    .await
    .map_err(net)?;
    // Told apart by their first character rather than an untagged enum,
    // whose buffering costs the bundle more than this whole route.
    let parsed = if text.trim_start().starts_with('[') {
        serde_json::from_str(&text)
    } else {
        serde_json::from_str::<Page<RunSummary>>(&text).map(|page| page.items)
    };
    parsed.map_err(|e| ApiError::Server(format!("The server's answer was unreadable: {e}")))
}

/// `GET /hosts/{id}/runs/{run}`: one run, module by module and step by step.
pub async fn host_run(id: &str, run: &str) -> Result<RunReport, ApiError> {
    demo!(demo_store::host_run(id, run));
    get(&format!("/hosts/{}/runs/{}", enc(id), enc(run))).await
}

pub async fn patch_host(id: &str, patch: &HostPatch) -> Result<HostSummary, ApiError> {
    demo!(demo_store::patch_host(id, patch));
    write(Method::Patch, &format!("/hosts/{}", enc(id)), Some(patch)).await
}

/// `approve` (a pending registration), `pause` or `resume`.
/// Moves a cluster's lease to `host`, noting `note` in the audit log.
pub async fn move_steward(id: &str, host: &str, note: String) -> Result<HostSummary, ApiError> {
    demo!(demo_store::move_steward(id, host, &note));
    write(
        Method::Post,
        &format!("/targets/{}/steward", enc(id)),
        Some(&buckle_api::StewardRequest {
            host: host.to_owned(),
            note,
        }),
    )
    .await
}

/// Asks a target to check for drift now: a host, or a cluster through its
/// steward (only `workload`'s placement when named). The report follows.
pub async fn check_drift(id: &str, workload: Option<String>) -> Result<HostSummary, ApiError> {
    demo!(demo_store::check_drift(id, workload.as_deref()));
    write(
        Method::Post,
        &format!("/targets/{}/drift", enc(id)),
        Some(&buckle_api::DriftCheckRequest {
            workload,
            note: String::new(),
        }),
    )
    .await
}

pub async fn host_action(id: &str, action: &str) -> Result<HostSummary, ApiError> {
    demo!(demo_store::host_action(id, action));
    write::<(), _>(
        Method::Post,
        &format!("/hosts/{}/{}", enc(id), enc(action)),
        None,
    )
    .await
}

/// Runs `action` of `module` on the target (a host or a cluster), noting
/// `note` in the audit log; returns the run's id.
pub async fn run_action(
    id: &str,
    module: &str,
    action: &str,
    note: String,
    instances: Option<buckle_api::ActionInstances>,
) -> Result<ActionStarted, ApiError> {
    demo!(demo_store::run_action(id, module, action, &note, instances));
    write(
        Method::Post,
        &format!("/hosts/{}/actions/{}/{}", enc(id), enc(module), enc(action)),
        Some(&buckle_api::RunActionRequest { note, instances }),
    )
    .await
}

/// Suspends (or, with `resume`, resumes) `unit` on `target`: a host's
/// module, or with `workload` a cluster's workload. Returns the run of its
/// `@suspend` or `@resume` hook, when it has one.
pub async fn pause_unit(
    target: &str,
    unit: &str,
    workload: bool,
    resume: bool,
    note: String,
    review_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Option<String>, ApiError> {
    demo!(demo_store::pause_unit(
        target, unit, resume, &note, review_at
    ));
    let done: buckle_api::UnitsResponse = write(
        Method::Post,
        if resume {
            "/units/resume"
        } else {
            "/units/suspend"
        },
        Some(&buckle_api::UnitsRequest {
            target: Some(target.to_owned()),
            unit: Some(unit.to_owned()),
            workload,
            note,
            review_at,
            ..Default::default()
        }),
    )
    .await?;
    match done.units.into_iter().next() {
        Some(buckle_api::UnitOutcome { error: Some(e), .. }) => Err(ApiError::Conflict(e)),
        Some(o) => Ok(o.run),
        None => Ok(None),
    }
}

/// Every action the fleet offers now, with the targets offering it that
/// `selector` matches (blank: every target).
pub async fn fleet_actions(selector: &str) -> Result<Vec<buckle_api::FleetAction>, ApiError> {
    demo!(demo_store::fleet_actions(selector));
    let selector = selector.trim();
    if selector.is_empty() {
        get("/actions").await
    } else {
        get(&format!("/actions?selector={}", enc(selector))).await
    }
}

/// A page of operators' one-off action runs across the fleet, newest first,
/// after the run `before` when given.
pub async fn action_runs(before: Option<String>) -> Result<Page<buckle_api::ActionRun>, ApiError> {
    demo!(demo_store::action_runs(before.as_deref()));
    match before {
        Some(b) => get(&format!("/actions/runs?limit=50&before={}", enc(&b))).await,
        None => get("/actions/runs?limit=50").await,
    }
}

/// The stable revision's schedules, each with when it fires next and how
/// its latest occurrence went. A server predating them has none.
pub async fn schedules() -> Result<Vec<buckle_api::ScheduleInfo>, ApiError> {
    demo!(demo_store::schedules());
    match get("/schedules").await {
        Err(ApiError::NotFound(_)) => Ok(Vec::new()),
        r => r,
    }
}

/// A schedule, the targets it picks now and its occurrences.
pub async fn schedule(name: &str) -> Result<buckle_api::ScheduleDetail, ApiError> {
    demo!(demo_store::schedule(name));
    get(&format!("/schedules/{}", enc(name))).await
}

/// Starts an action rollout over the targets offering the action.
pub async fn start_action_rollout(body: StartActionRollout) -> Result<RolloutSummary, ApiError> {
    demo!(demo_store::start_action_rollout(&body));
    write(Method::Post, "/rollouts", Some(&body)).await
}

/// Asks the host's agent to install `version` (or the fleet's desired agent
/// version) once idle, then restart into it.
pub async fn upgrade_host(id: &str, version: Option<String>) -> Result<HostSummary, ApiError> {
    demo!(demo_store::upgrade_host(id, version.as_deref()));
    write(
        Method::Post,
        &format!("/hosts/{}/upgrade", enc(id)),
        Some(&UpgradeRequest { version }),
    )
    .await
}

pub async fn remove_target(id: &str) -> Result<(), ApiError> {
    demo!(demo_store::remove_target(id));
    send::<()>(Method::Delete, &format!("/hosts/{}", enc(id)), None)
        .await
        .map(|_| ())
}

// ------------------------------------------------------------------ cluster targets

/// `POST /targets`: a cluster target buckle.yaml does not declare.
pub async fn create_target(request: &CreateTarget) -> Result<HostSummary, ApiError> {
    write(Method::Post, "/targets", Some(request)).await
}

/// `GET /targets/{id}/executor`: the job that runs a cluster's executor
/// inside it.
pub async fn target_executor(id: &str) -> Result<ExecutorSpec, ApiError> {
    get(&format!("/targets/{}/executor", enc(id))).await
}

// ------------------------------------------------------------------ stacks

/// The Terraform stacks and their runners. A server predating them has none.
pub async fn stacks() -> Result<StackList, ApiError> {
    demo!(demo_store::stacks());
    match get("/stacks").await {
        Err(ApiError::NotFound(_)) => Ok(StackList::default()),
        r => r,
    }
}

pub async fn stack(name: &str) -> Result<StackDetail, ApiError> {
    demo!(demo_store::stack(name));
    get(&format!("/stacks/{}", enc(name))).await
}

/// Takes the lock of stack `name` away from the run that holds it;
/// `reason` goes into the audit log.
pub async fn unlock_stack(name: &str, reason: String) -> Result<StackDetail, ApiError> {
    demo!(demo_store::unlock_stack(name, &reason));
    write(
        Method::Post,
        &format!("/stacks/{}/unlock", enc(name)),
        Some(&UnlockStack {
            reason,
            confirm: name.to_owned(),
        }),
    )
    .await
}

/// Takes the lock of `unit` on `target` away from the run that holds it;
/// `reason` goes into the audit log.
pub async fn unlock_unit(unit: &str, target: &str, reason: String) -> Result<UnitDetail, ApiError> {
    demo!(demo_store::unlock_unit(unit, target, &reason));
    let (driver, name) = unit.split_once('/').unwrap_or(("", unit));
    write(
        Method::Post,
        &format!("/units/{}/{}/unlock", enc(driver), enc(name)),
        Some(&UnlockUnit {
            target: target.to_owned(),
            reason,
            confirm: name.to_owned(),
        }),
    )
    .await
}

// ------------------------------------------------------------------ joining hosts

/// `GET /join`: what the Add an agent wizard can offer.
pub async fn join_options() -> Result<JoinOptions, ApiError> {
    demo!(demo_store::join_options());
    get("/join").await
}

/// `POST /join`: a join command for one new host, ready or awaiting
/// Tailscale's consent.
pub async fn create_join(request: &JoinRequest) -> Result<JoinTicket, ApiError> {
    demo!(demo_store::create_join(request));
    write(Method::Post, "/join", Some(request)).await
}

/// `GET /join/{id}`: a join command this admin created.
pub async fn join_ticket(id: &str) -> Result<JoinTicket, ApiError> {
    demo!(demo_store::join_ticket(id));
    get(&format!("/join/{}", enc(id))).await
}

/// Which groups and rollout phase a label set would give the host.
pub async fn preview_host(id: &str, patch: &HostPatch) -> Result<HostPreview, ApiError> {
    demo!(demo_store::preview_host(id, patch));
    write(
        Method::Post,
        &format!("/hosts/{}/preview", enc(id)),
        Some(patch),
    )
    .await
}

// ------------------------------------------------------------------ revisions

pub async fn revisions(offset: u64) -> Result<Page<RevisionSummary>, ApiError> {
    demo!(demo_store::revisions(offset));
    get(&format!("/revisions?offset={offset}&limit=50")).await
}

pub async fn start_rollout(revision: &str, note: &str) -> Result<RolloutSummary, ApiError> {
    demo!(demo_store::start_rollout(revision, note));
    let body = StartRollout { note: note.into() };
    write(
        Method::Post,
        &format!("/revisions/{}/rollout", enc(revision)),
        Some(&body),
    )
    .await
}

/// Starts a repair: a rollout that puts `scope` back to the stable revision.
pub async fn repair(
    scope: buckle_api::RepairScope,
    note: String,
) -> Result<RolloutSummary, ApiError> {
    demo!(demo_store::repair(scope, &note));
    let body = buckle_api::RepairRequest::new(scope, note);
    write(Method::Post, "/repairs", Some(&body)).await
}

/// Validates a rejected revision again with the server's current rules.
pub async fn revalidate(revision: &str) -> Result<RevisionSummary, ApiError> {
    demo!(demo_store::revalidate(revision));
    write::<(), _>(
        Method::Post,
        &format!("/revisions/{}/validate", enc(revision)),
        None,
    )
    .await
}

// ------------------------------------------------------------------ rollouts

pub async fn rollouts(offset: u64) -> Result<Page<RolloutSummary>, ApiError> {
    demo!(demo_store::rollouts(offset));
    get(&format!("/rollouts?offset={offset}&limit=50")).await
}

pub async fn rollout(id: &str) -> Result<RolloutDetail, ApiError> {
    demo!(demo_store::rollout(id));
    get(&format!("/rollouts/{}", enc(id))).await
}

/// The deduplicated plans, with their diffs.
pub async fn rollout_plans(id: &str) -> Result<Vec<PlanGroup>, ApiError> {
    demo!(demo_store::rollout(id).map(|r| r.plans));
    get(&format!("/rollouts/{}/plans", enc(id))).await
}

pub async fn approve(id: &str, request: &ApproveRequest) -> Result<RolloutDetail, ApiError> {
    demo!(demo_store::approve(id, request));
    write(
        Method::Post,
        &format!("/rollouts/{}/approve", enc(id)),
        Some(request),
    )
    .await
}

/// Turns down a rollout that is awaiting approval; it ends aborted, with
/// `reason` in the audit log.
pub async fn reject(id: &str, reason: &str) -> Result<RolloutDetail, ApiError> {
    demo!(demo_store::reject(id, reason));
    let body = RejectRequest {
        reason: reason.into(),
    };
    write(
        Method::Post,
        &format!("/rollouts/{}/reject", enc(id)),
        Some(&body),
    )
    .await
}

/// `pause`, `resume`, `rollback` or `abort`.
pub async fn rollout_action(id: &str, action: &str, note: &str) -> Result<RolloutDetail, ApiError> {
    demo!(demo_store::rollout_action(id, action, note));
    let body = ActionRequest { note: note.into() };
    write(
        Method::Post,
        &format!("/rollouts/{}/{}", enc(id), enc(action)),
        Some(&body),
    )
    .await
}

/// `expedite` every baking row of one phase.
pub async fn rollout_phase_action(
    id: &str,
    phase: &str,
    action: &str,
    note: &str,
) -> Result<RolloutDetail, ApiError> {
    demo!(demo_store::rollout_phase_action(id, phase, action, note));
    let body = ActionRequest { note: note.into() };
    write(
        Method::Post,
        &format!(
            "/rollouts/{}/phases/{}/{}",
            enc(id),
            enc(phase),
            enc(action)
        ),
        Some(&body),
    )
    .await
}

/// `retry`, `skip` or `force` one host of a paused rollout.
pub async fn rollout_host_action(
    id: &str,
    host: &str,
    action: &str,
    note: &str,
) -> Result<RolloutDetail, ApiError> {
    demo!(demo_store::rollout_host_action(id, host, action, note));
    let body = ActionRequest { note: note.into() };
    write(Method::Post, &unit_url(id, host, action), Some(&body)).await
}

/// A rollout unit's route: `host` is a host, or a placement's
/// `cluster/workload` key, which the server takes as the cluster with
/// `?workload=`.
fn unit_url(id: &str, host: &str, tail: &str) -> String {
    let (target, workload) = buckle_api::split_placement_key(host);
    let query = workload
        .map(|w| format!("?workload={}", enc(w)))
        .unwrap_or_default();
    format!(
        "/rollouts/{}/hosts/{}/{}{query}",
        enc(id),
        enc(target),
        enc(tail)
    )
}

/// `GET /rollouts/{id}/hosts/{host}/report`: the host's run in this
/// rollout, live while it applies.
pub async fn rollout_host_report(id: &str, host: &str) -> Result<RunReport, ApiError> {
    demo!(demo_store::rollout_host_report(id, host));
    get(&unit_url(id, host, "report")).await
}

/// `GET /rollouts/{id}/runs`: how far every target got, step by step.
pub async fn rollout_runs(id: &str) -> Result<RolloutRuns, ApiError> {
    demo!(demo_store::rollout_runs(id));
    get(&format!("/rollouts/{}/runs", enc(id))).await
}

/// Retries a host with the named failing checks waived for this rollout.
pub async fn continue_host(
    id: &str,
    host: &str,
    request: &ContinueRequest,
) -> Result<RolloutDetail, ApiError> {
    demo!(demo_store::continue_host(id, host, request));
    write(Method::Post, &unit_url(id, host, "continue"), Some(request)).await
}

// ------------------------------------------------------------------ audit

/// A page of the audit log, newest first, optionally filtered with a filt-rs
/// expression and continued from before an entry id. Without `progress`
/// the controller's progress transitions (`buckle_api::PROGRESS_ACTIONS`)
/// are left out (`progress=false`).
pub async fn audit(
    filter: &str,
    before: Option<u64>,
    progress: bool,
) -> Result<Page<AuditEntry>, ApiError> {
    demo!(demo_store::audit(filter, before, progress));
    let mut path = format!("/audit?limit=100&filter={}", enc(filter.trim()));
    if let Some(before) = before {
        path.push_str(&format!("&before={before}"));
    }
    if !progress {
        path.push_str("&progress=false");
    }
    get(&path).await
}
