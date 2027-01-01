//! A mutable, in-memory stand-in for the server.
//!
//! Demo mode is only useful if it behaves like the application: approving a
//! phase, pausing a host or editing labels has to stick, or the pages that
//! exist to do those things cannot be reviewed. The fixtures are loaded into
//! this store, which the demo branches of [`crate::api`] read and write and
//! which lives as long as the tab. It forgets everything on reload, so every
//! demo starts from the same place.

use std::cell::RefCell;
use std::collections::BTreeMap;

use buckle_api::{
    AgentUpgrade, ApproveRequest, AuditEntry, Changes, Connection, ContinueRequest, Fleet,
    HostDetail, HostPatch, HostPreview, HostRolloutState, HostStatus, HostSummary, LiveEvent, Me,
    OfferedDriver, Page, PhaseState, PlacementList, PlacementState, Plugin, RevisionStatus,
    RevisionSummary, RolloutDetail, RolloutEvent, RolloutState, RolloutSummary, RunReport,
    RunSummary, Stands, State as Standing, StateCount, Status, UnitDetail, UnitList, UnitState,
    UpgradeState,
};
use buckle_api::{
    JoinMethod, JoinOptions, JoinPlatform, JoinRequest, JoinState, JoinTicket, TailscaleJoinOptions,
};
use chrono::Utc;

use super::{data, flag, stacks};
use crate::api::ApiError;
use crate::logic::clusters::{self, WorkloadState};
use crate::logic::{live, units};

pub(super) struct State {
    pub hosts: Vec<HostSummary>,
    /// Cluster targets, listed beside the hosts.
    pub clusters: Vec<HostSummary>,
    pub details: Vec<HostDetail>,
    pub stacks: Vec<buckle_api::StackDetail>,
    pub rollouts: Vec<RolloutDetail>,
    /// One-off action runs, newest first.
    pub action_runs: Vec<buckle_api::ActionRun>,
    pub schedules: Vec<buckle_api::ScheduleDetail>,
    pub revisions: Vec<RevisionSummary>,
    pub audit: Vec<AuditEntry>,
    /// The unit that `unit=locked` holds was unlocked.
    pub unlocked: bool,
    /// Events the demo produced, for the live provider to deliver.
    pub outbox: Vec<LiveEvent>,
    /// How far `?demo&live` has moved pi-4's run on.
    pub run_frame: usize,
    /// Join commands made with Add an agent.
    pub joins: Vec<JoinTicket>,
    /// The attention list as last delivered, so a change is announced.
    pub attention: Vec<buckle_api::attention::AttentionItem>,
}

impl State {
    fn new() -> Self {
        let now = Utc::now();
        let empty = flag("empty").is_some();
        let hosts = if empty { vec![] } else { data::hosts(now) };
        let clusters = if empty { vec![] } else { data::clusters(now) };
        let stacks = if empty { vec![] } else { stacks::stacks(now) };
        let records = stacks
            .iter()
            .filter_map(|d| Some(stacks::record(d, clusters.first()?, now)));
        let details = hosts
            .iter()
            .chain(clusters.iter())
            .map(|h| data::host_detail(h, now))
            .chain(records)
            .collect();
        let mut rollouts = if empty { vec![] } else { data::rollouts(now) };
        if flag("awaiting").is_some()
            && let Some(active) = rollouts.iter_mut().find(|r| r.summary.id == "42")
        {
            data::hold_at_cloud_gate(active, now);
        }
        let schedules = if empty {
            vec![]
        } else {
            data::schedules(now, &rollouts)
        };
        Self {
            unlocked: false,
            hosts,
            clusters,
            details,
            stacks,
            rollouts,
            action_runs: if empty {
                vec![]
            } else {
                data::action_runs(now)
            },
            schedules,
            revisions: if empty { vec![] } else { data::revisions(now) },
            audit: if empty { vec![] } else { data::audit(now) },
            outbox: Vec::new(),
            run_frame: 0,
            joins: Vec::new(),
            attention: Vec::new(),
        }
    }

    fn record(&mut self, actor: &str, action: &str, subject: &str, message: String) {
        let id = self.audit.iter().map(|e| e.id).max().unwrap_or(0) + 1;
        let entry = AuditEntry {
            id,
            at: Utc::now(),
            actor: actor.into(),
            action: action.into(),
            outcome: "success".into(),
            subject: Some(subject.into()),
            message: message.clone(),
            detail: None,
            trace_id: None,
        };
        self.outbox.push(LiveEvent::Audit {
            entry: buckle_api::AuditEntryRef {
                id,
                at: entry.at,
                action: entry.action.clone(),
                message,
            },
        });
        self.audit.insert(0, entry);
    }

    /// Brings how everything stands in line with what changed since.
    fn restand(&mut self) {
        let stacks: BTreeMap<String, buckle_api::Status> = stacks_of(self)
            .into_iter()
            .map(|d| (units::stack_target(&d.summary.name), d.summary.standing))
            .collect();
        for d in &mut self.details {
            d.summary.failing = failing(d);
            d.summary.restand();
            if let Some(standing) = stacks.get(&d.summary.id) {
                d.summary.standing = standing.clone();
            }
            if let Some(h) = self.hosts.iter_mut().find(|h| h.id == d.summary.id) {
                h.failing.clone_from(&d.summary.failing);
            }
            d.latest_run.iter_mut().for_each(Stands::restand);
        }
        self.hosts.iter_mut().for_each(Stands::restand);
        self.clusters.iter_mut().for_each(Stands::restand);
        self.rollouts.iter_mut().for_each(restand_rollout);
    }

    fn host_changed(&mut self, id: &str) -> Option<HostSummary> {
        let host = self.hosts.iter().find(|h| h.id == id)?.clone().stand();
        if let Some(d) = self.details.iter_mut().find(|d| d.summary.id == id) {
            d.summary = host.clone();
        }
        self.outbox
            .push(LiveEvent::HostChanged { host: host.clone() });
        Some(host)
    }

    pub(super) fn rollout_mut(&mut self, id: &str) -> Result<&mut RolloutDetail, ApiError> {
        self.rollouts
            .iter_mut()
            // By id, or by name as the server resolves `/rollouts/<name>`.
            .find(|r| {
                r.summary.id == id || buckle_api::rollout_name(&r.summary.id).as_deref() == Some(id)
            })
            .ok_or_else(|| ApiError::NotFound(format!("No rollout '{id}'.")))
    }
}

thread_local! {
    pub(super) static STATE: RefCell<State> = RefCell::new(State::new());
}

pub(super) fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.restand();
        f(&mut s)
    })
}

/// The required checks that fail on a host.
fn failing(d: &HostDetail) -> Vec<String> {
    let host = d.summary.kind == buckle_api::TargetKind::Host;
    d.health_checks
        .iter()
        .filter(|c| host && c.required && c.status == "fail")
        .map(|c| format!("{}/{}", c.module, c.check))
        .collect()
}

fn restand_rollout(r: &mut RolloutDetail) {
    use buckle_api::{PhaseState, State, Status};
    r.summary.restand();
    let mut before: Vec<String> = Vec::new();
    for p in &mut r.phases {
        p.restand();
        for h in &mut p.hosts {
            h.restand();
            // Nobody can approve it yet.
            if h.needs_approval && h.standing.state == State::NeedsYou && !before.is_empty() {
                let have = if before.len() == 1 { "has" } else { "have" };
                let what = &h.standing.message;
                let message = format!("{what} once {} {have} finished", before.join(", "));
                h.standing = Status::new(State::Waiting, message);
            }
        }
        if !matches!(p.state, PhaseState::Done | PhaseState::Skipped) {
            before.push(p.name.clone());
        }
    }
}

/// A rollout with how it and all in it stand, as the server sends it.
fn stood(mut r: RolloutDetail) -> RolloutDetail {
    restand_rollout(&mut r);
    r
}

/// The events produced since the last call, and the attention list when
/// they changed it, as the server announces it.
pub fn drain() -> Vec<LiveEvent> {
    with(|s| {
        let mut out = std::mem::take(&mut s.outbox);
        for event in &mut out {
            match event {
                LiveEvent::HostChanged { host } => host.restand(),
                LiveEvent::RolloutChanged { rollout } => rollout.restand(),
                LiveEvent::RolloutHostChanged { host, .. } => host.restand(),
                _ => {}
            }
        }
        let list = attention_of(s);
        if list.items != s.attention {
            s.attention.clone_from(&list.items);
            out.push(LiveEvent::Attention { list });
        }
        out
    })
}

/// `GET /attention`, worked out from the demo's state as the server would.
pub fn attention() -> buckle_api::attention::AttentionList {
    with(|s| {
        let list = attention_of(s);
        s.attention.clone_from(&list.items);
        list
    })
}

fn attention_of(s: &State) -> buckle_api::attention::AttentionList {
    use buckle_api::attention::{AttentionInputs, SkippedRun, TargetChecks, build};
    let rollout = s
        .rollouts
        .iter()
        .find(|r| crate::logic::tone::rollout_active(r.summary.state));
    let checks: Vec<TargetChecks<'_>> = s
        .details
        .iter()
        .filter(|d| d.summary.kind == buckle_api::TargetKind::Host)
        .map(|d| TargetChecks {
            target: &d.summary.id,
            checks: &d.health_checks,
        })
        .collect();
    let skipped: Vec<SkippedRun> = s
        .schedules
        .iter()
        .filter_map(|d| {
            let last = d.history.first()?;
            Some(SkippedRun {
                schedule: d.schedule.name.clone(),
                due_at: last.due_at,
                reason: last.skipped.clone()?,
            })
        })
        .collect();
    let paused: Vec<buckle_api::PausedUnit> = s
        .details
        .iter()
        .flat_map(|d| d.paused_units.iter().cloned())
        .collect();
    let stacks: Vec<buckle_api::StackSummary> =
        stacks_of(s).into_iter().map(|d| d.summary).collect();
    let items = build(
        &AttentionInputs {
            stacks: &stacks,
            paused: &paused,
            hosts: &s.hosts,
            clusters: &s.clusters,
            expected_version: Some(data::SERVER_VERSION),
            rollout,
            checks: &checks,
            skipped: &skipped,
            ..Default::default()
        },
        Utc::now(),
    );
    buckle_api::attention::AttentionList { items }
}

fn actor() -> String {
    data::me().subject
}

/// Refuses an administrative action for `?demo&role=viewer`, the way a server
/// whose `admin_acl` does not match would.
fn admin() -> Result<(), ApiError> {
    if flag("role").as_deref() == Some("viewer") {
        Err(ApiError::Forbidden(
            "You are not allowed to change the fleet: admin_acl did not match.".into(),
        ))
    } else {
        Ok(())
    }
}

pub fn me() -> Result<Option<Me>, ApiError> {
    me_as().map(|me| {
        me.map(|me| Me {
            // `environment=Production&colour=%23c62828` tags the demo.
            environment: flag("environment").map(|name| buckle_api::Environment {
                name,
                colour: flag("colour"),
            }),
            ..me
        })
    })
}

fn me_as() -> Result<Option<Me>, ApiError> {
    let viewer = flag("role").as_deref() == Some("viewer");
    match flag("auth").as_deref() {
        Some("expired") => Err(ApiError::Unauthorized),
        // A server without OIDC; with `role=viewer`, one whose admin_acl does
        // not match the request.
        Some("off") => Ok(Some(Me::anonymous(!viewer))),
        _ => {
            let mut me = data::me();
            if viewer {
                me = Me {
                    name: "Victor Viewer".into(),
                    email: Some("victor@example.com".into()),
                    subject: "victor".into(),
                    is_admin: false,
                    anonymous: false,
                    environment: None,
                };
            }
            Ok(Some(me))
        }
    }
}

pub fn refresh() -> Result<(), ApiError> {
    if flag("session").as_deref() == Some("ended") {
        return Err(ApiError::Unauthorized);
    }
    match flag("auth").as_deref() {
        Some("expired") => Err(ApiError::Unauthorized),
        _ => Ok(()),
    }
}

pub fn fleet() -> Result<Fleet, ApiError> {
    with(|s| {
        let active = s
            .rollouts
            .iter()
            .find(|r| crate::logic::tone::rollout_active(r.summary.state))
            .map(|r| r.summary.id.clone());
        let mut counts = live::recount(&s.hosts);
        counts.clusters = s.clusters.len() as u32;
        Ok(Fleet {
            counts,
            hosts: s.hosts.clone(),
            clusters: s.clusters.clone(),
            stacks: s
                .details
                .iter()
                .filter(|d| d.summary.kind == buckle_api::TargetKind::Stack)
                .map(|d| d.summary.clone())
                .collect(),
            plugins: Vec::new(),
            stable_revision: s
                .revisions
                .iter()
                .find(|r| r.is_stable)
                .map(|r| r.id.clone()),
            active_rollout: active,
            server_version: Some(data::SERVER_VERSION.into()),
            desired_agent_version: Some(data::SERVER_VERSION.into()),
        })
    })
}

pub fn host(id: &str) -> Result<HostDetail, ApiError> {
    with(|s| {
        s.details
            .iter()
            .find(|d| d.summary.id == id)
            .map(placed)
            .ok_or_else(|| ApiError::NotFound(format!("No host '{id}'.")))
    })
}

/// A target's record with how each of its units stands there, as the server
/// keeps it.
fn placed(d: &HostDetail) -> HostDetail {
    let report = d.latest_run.as_ref();
    let rows = clusters::unit_rows(d, report).into_iter();
    let placements = rows.map(|r| {
        let drifted = d.drift.iter().any(|x| x.module == r.name);
        let standing = match r.state {
            _ if r.paused.is_some() => Status::new(Standing::Off, "Suspended"),
            WorkloadState::Running if drifted => {
                Status::new(Standing::NeedsYou, "Differs from what was applied")
            }
            WorkloadState::Running => Status::new(Standing::Ok, "Running"),
            WorkloadState::Failing => Status::new(
                Standing::Failed,
                r.reason.unwrap_or("Fails its checks".into()),
            ),
            WorkloadState::Deploying => {
                let how = r.progress.map(|p| format!(": {p}")).unwrap_or_default();
                Status::new(Standing::Working, format!("Applying{how}"))
            }
            state => Status::new(state.into(), "Not applied yet"),
        };
        PlacementState {
            target: d.summary.id.clone(),
            unit: units::path_on(&d.summary, &r.name),
            standing,
            revision: d.summary.applied_revision.clone().unwrap_or_default(),
            rollout_id: None,
            applied_at: r.applied.map(|(at, _)| at),
        }
    });
    let placements: Vec<PlacementState> = placements.collect();
    HostDetail {
        unit_count: placements.len() as u32,
        placements,
        ..d.clone()
    }
}

/// Every placement of the demo's fleet.
fn all_placements(s: &State) -> Vec<PlacementState> {
    let registered = s.details.iter().filter(|d| {
        d.summary.kind != buckle_api::TargetKind::Stack && d.summary.status != HostStatus::Pending
    });
    let on_targets = registered.flat_map(|d| placed(d).placements);
    let terraform = stacks_of(s).into_iter().map(|d| PlacementState {
        target: d.summary.info.runner.clone(),
        unit: format!("terraform/{}", d.summary.name),
        standing: d.summary.standing.clone(),
        revision: d.summary.applied_revision.clone().unwrap_or_default(),
        rollout_id: None,
        applied_at: d.summary.applied_at,
    });
    on_targets.chain(terraform).chain(many()).collect()
}

/// `?demo&many`: a cluster with more units than a page lists, and a unit on
/// more targets than that.
fn many() -> Vec<PlacementState> {
    let all = flag("many").map_or(0, |_| 120);
    let on = |target: String, unit: String| PlacementState {
        target,
        unit,
        standing: Status::new(Standing::Ok, "In sync"),
        revision: "stable".into(),
        rollout_id: None,
        applied_at: Some(Utc::now()),
    };
    let apps = (0..all).map(|n| on("home-nomad".into(), format!("nomad/app-{n:03}")));
    let edges = (0..all).map(|n| on(format!("edge-{n:03}"), "nomad/everywhere".into()));
    apps.chain(edges).collect()
}

/// The page of `all` after `after`, and what the one after that begins after.
fn paged<T>(all: Vec<T>, after: Option<&str>) -> (Vec<T>, Option<String>) {
    const PAGE: usize = 100;
    let from: usize = after.and_then(|a| a.parse().ok()).unwrap_or(0);
    let next = (all.len() > from + PAGE).then(|| (from + PAGE).to_string());
    (all.into_iter().skip(from).take(PAGE).collect(), next)
}

/// What changed, for a page that is open: here, anything may have.
pub fn changes() -> Result<Changes, ApiError> {
    let fleet = fleet()?;
    let targets = fleet.hosts.into_iter().chain(fleet.clusters);
    with(|s| {
        let placements = all_placements(s);
        let units = unit_states(s);
        Ok(Changes {
            next: "demo".into(),
            placements,
            targets: targets.chain(fleet.stacks).collect(),
            unit_counts: Some(counts(units.iter().map(|u| &u.standing))),
            target_counts: Some(target_counts(s)),
            ..Default::default()
        })
    })
}

fn target_counts(s: &State) -> Vec<StateCount> {
    let all = s
        .hosts
        .iter()
        .chain(&s.clusters)
        .map(|t| t.standing.clone());
    let runners = stacks::list(&stacks_of(s)).runners;
    let all: Vec<Status> = all.chain(runners.into_iter().map(|r| r.standing)).collect();
    counts(all.iter())
}

pub(super) fn counts<'a>(of: impl Iterator<Item = &'a Status> + Clone) -> Vec<StateCount> {
    let count = |state| of.clone().filter(|s| s.state == state).count() as u32;
    let all = Standing::ALL.into_iter().map(|state| StateCount {
        state,
        count: count(state),
    });
    all.filter(|c| c.count > 0).collect()
}

/// The units of the demo, each standing as the worst of where it is.
fn unit_states(s: &State) -> Vec<UnitState> {
    units_of(all_placements(s))
}

fn units_of(placed: Vec<PlacementState>) -> Vec<UnitState> {
    let mut by: BTreeMap<String, Vec<PlacementState>> = BTreeMap::new();
    for p in placed {
        by.entry(p.unit.clone()).or_default().push(p);
    }
    by.into_iter()
        .map(|(unit, on)| {
            let worst = on.iter().map(|p| &p.standing).min_by_key(|s| s.state);
            UnitState {
                unit,
                standing: worst.cloned().unwrap_or_default(),
                targets: on.len() as u32,
                target: (on.len() == 1).then(|| on[0].target.clone()),
                counts: counts(on.iter().map(|p| &p.standing)),
            }
        })
        .collect()
}

pub fn units(
    q: &str,
    driver: &str,
    target: &str,
    state: Option<Standing>,
    after: Option<&str>,
) -> Result<UnitList, ApiError> {
    with(|s| {
        let mut placed = all_placements(s);
        placed.retain(|p| target.is_empty() || p.target == target);
        let all = units_of(placed);
        let driver_of = |u: &UnitState| u.unit.split('/').next().unwrap_or_default().to_owned();
        let mut drivers: Vec<String> = all.iter().map(driver_of).collect();
        drivers.dedup();
        let found = all.into_iter().filter(|u| {
            u.unit.contains(&q.to_lowercase()) && (driver.is_empty() || driver_of(u) == driver)
        });
        let found: Vec<UnitState> = found.collect();
        let counts = counts(found.iter().map(|u| &u.standing));
        let shown = found.into_iter();
        let mut items: Vec<UnitState> = shown
            .filter(|u| state.is_none_or(|s| u.standing.state == s))
            .collect();
        items.sort_by(|a, b| (a.standing.state, &a.unit).cmp(&(b.standing.state, &b.unit)));
        let (items, next) = paged(items, after);
        Ok(UnitList {
            items,
            next,
            counts,
            drivers,
        })
    })
}

pub fn unit(driver: &str, name: &str) -> Result<UnitDetail, ApiError> {
    let path = format!("{driver}/{name}");
    with(|s| {
        let found = unit_states(s).into_iter().find(|u| u.unit == path);
        let found = found.ok_or_else(|| ApiError::NotFound(format!("No unit '{path}'.")))?;
        let on: Vec<String> = all_placements(s)
            .into_iter()
            .filter(|p| p.unit == path)
            .map(|p| p.target)
            .collect();
        let details: Vec<&HostDetail> = s
            .details
            .iter()
            .filter(|d| on.contains(&d.summary.id))
            .collect();
        let view = details
            .iter()
            .flat_map(|d| &d.workloads)
            .find(|w| w.name == name);
        let declared = driver == "host" || view.is_some();
        let needed_by = details
            .iter()
            .flat_map(|d| {
                d.workloads
                    .iter()
                    .map(|w| (units::path_on(&d.summary, &w.name), w))
            })
            .filter(|(_, w)| w.needs.contains(&path))
            .map(|(unit, _)| unit);
        let mut actions: Vec<buckle_api::ActionInfo> = Vec::new();
        for a in details.iter().flat_map(|d| &d.actions) {
            if a.module == name && !actions.iter().any(|b| b.name == a.name) {
                actions.push(a.clone());
            }
        }
        let differs = |d: &&&HostDetail| d.drift.iter().any(|x| x.module == name);
        Ok(UnitDetail {
            unit: path.clone(),
            description: view.map(|w| w.description.clone()).unwrap_or_default(),
            declared,
            standing: found.standing,
            targets: found.targets,
            counts: found.counts,
            drifted: details.iter().filter(differs).count() as u32,
            rollout: s.rollouts.iter().take(1).find_map(|r| {
                let mut rows = r.phases.iter().flat_map(|p| &p.hosts);
                let has = rows.any(|h| h.unit.as_deref() == Some(path.as_str()));
                has.then(|| r.summary.id.clone())
            }),
            needs: view.map(|w| w.needs.clone()).unwrap_or_default(),
            needed_by: needed_by.collect(),
            needed_by_targets: vec![],
            manages: view.map(|w| w.resources.clone()).unwrap_or_default(),
            removal: view.map(|w| w.removal.clone()),
            actions,
            locks: match super::flag("unit").as_deref() {
                Some("locked") if driver != "host" && !s.unlocked => details
                    .iter()
                    .take(1)
                    .map(|d| lock(&d.summary.id))
                    .collect(),
                _ => vec![],
            },
        })
    })
}

pub fn placements(
    path: &str,
    target: &str,
    after: Option<&str>,
) -> Result<PlacementList, ApiError> {
    with(|s| {
        let all = all_placements(s).into_iter().filter(|p| p.unit == path);
        let items: Vec<PlacementState> = all
            .filter(|p| target.is_empty() || p.target == target)
            .collect();
        let counts = counts(items.iter().map(|p| &p.standing));
        let (items, next) = paged(items, after);
        Ok(PlacementList {
            items,
            next,
            counts,
        })
    })
}

pub fn target_unit(id: &str, name: &str) -> Result<HostDetail, ApiError> {
    let mut d = host(id)?;
    d.resources.retain(|r| r.module == name);
    d.health_checks.retain(|c| c.module == name);
    d.drift.retain(|x| x.module == name);
    d.workloads.retain(|w| w.name == name);
    d.actions.retain(|a| a.module == name);
    d.paused_units.retain(|p| p.unit == name);
    d.placements.retain(|p| units::name_of(&p.unit) == name);
    Ok(d)
}

pub fn plugins() -> Result<Vec<Plugin>, ApiError> {
    with(|s| {
        let driver = |name: &str| OfferedDriver {
            name: name.into(),
            version: "3.0.0".into(),
            traits: vec![],
        };
        let agents = s.hosts.iter().filter(|h| h.status != HostStatus::Pending);
        let agents = agents.map(|h| {
            let steward = |c: &&HostSummary| {
                let status = c.cluster_status.as_ref();
                status.and_then(|s| s.steward.as_ref()) == Some(&h.id)
            };
            let mut serves: Vec<String> = s
                .clusters
                .iter()
                .filter(steward)
                .map(|c| c.id.clone())
                .collect();
            let mut drivers = vec![driver("host"), driver("nomad"), driver("kubernetes")];
            if h.id == stacks::RUNNER && !s.stacks.is_empty() {
                serves.push("home".into());
                drivers.push(driver("terraform"));
            }
            Plugin {
                name: h.id.clone(),
                version: h.agent_version.clone(),
                status: match h.connection {
                    Connection::Offline => Status::new(Standing::NeedsYou, "Offline"),
                    _ => Status::new(Standing::Ok, "Connected"),
                },
                machine: true,
                issuer: None,
                subject: None,
                drivers,
                serves,
                selector: format!("plugin.host == {:?}", h.id),
                last_seen: h.last_seen,
            }
        });
        let unifi = (!s.hosts.is_empty()).then(|| Plugin {
            name: "buckle-unifi".into(),
            version: Some("0.1.0".into()),
            status: Status::new(Standing::Ok, "Connected"),
            machine: false,
            issuer: Some("https://nomad.home.example".into()),
            subject: Some("default/buckle-unifi".into()),
            drivers: vec![driver("unifi")],
            serves: vec![],
            selector: "plugin.subject == \"default/buckle-unifi\"".into(),
            last_seen: Some(Utc::now()),
        });
        Ok(agents.chain(unifi).collect())
    })
}

pub fn host_runs(id: &str) -> Result<Vec<RunSummary>, ApiError> {
    if flag("runs").as_deref() == Some("fail") {
        return Err(ApiError::Server("The runs could not be read.".into()));
    }
    host(id).map(|d| d.recent_runs)
}

/// The latest run as it stands (the live demo moves it on), or an older one
/// built from its summary.
pub fn host_run(id: &str, run: &str) -> Result<RunReport, ApiError> {
    let detail = host(id)?;
    if let Some(latest) = detail.latest_run.filter(|r| r.id == run) {
        return Ok(latest);
    }
    detail
        .recent_runs
        .iter()
        .find(|r| r.id == run)
        .map(|r| super::runs::report_for(id, r, Utc::now()))
        .ok_or_else(|| ApiError::NotFound(format!("No run '{run}' on '{id}'.")))
}

pub fn rollout_host_report(id: &str, host: &str) -> Result<RunReport, ApiError> {
    let run = with(|s| {
        s.rollout_mut(id).map(|r| {
            r.phases
                .iter()
                .flat_map(|p| &p.hosts)
                .find(|h| crate::logic::units::key(h) == host)
                .and_then(|h| h.run_id.clone())
        })
    })?
    .ok_or_else(|| ApiError::NotFound(format!("{host} has no run in rollout {id}.")))?;
    host_run(buckle_api::split_placement_key(host).0, &run)
}

/// Every target's run, a retried one with what its first attempt applied:
/// in the demo, everything but nomad, which it failed at.
pub fn rollout_runs(id: &str) -> Result<buckle_api::RolloutRuns, ApiError> {
    let hosts: Vec<_> = with(|s| {
        s.rollout_mut(id)
            .map(|r| r.phases.iter().flat_map(|p| p.hosts.clone()).collect())
    })?;
    let targets = hosts
        .iter()
        .filter_map(|h| {
            let key = crate::logic::units::key(h);
            let mut report = rollout_host_report(id, &key).ok()?;
            if h.earlier.is_empty() {
                return Some(buckle_api::TargetRun::new(key, report));
            }
            let first = report.clone();
            for m in report.modules.iter_mut().filter(|m| m.name != "nomad") {
                m.state = buckle_api::ModuleState::Unchanged;
                m.steps.clear();
                m.handlers.clear();
            }
            let mut run = buckle_api::TargetRun::new(key, report);
            run.absorb(1, first);
            Some(run)
        })
        .collect();
    Ok(buckle_api::RolloutRuns { targets })
}

pub fn patch_host(id: &str, patch: &HostPatch) -> Result<HostSummary, ApiError> {
    admin()?;
    with(|s| {
        if let Some(name) = id.strip_prefix("stack:") {
            if let Some(notes) = &patch.notes {
                stack_mut(s, name)?.summary.notes = notes.clone();
            }
            return stack_changed(s, name);
        }
        let host = s
            .hosts
            .iter_mut()
            .find(|h| h.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("No host '{id}'.")))?;
        if let Some(labels) = &patch.labels {
            if let Some(gone) = host
                .reserved_labels
                .iter()
                .find(|r| r.value.is_some() && !labels.contains_key(&r.key))
            {
                return Err(ApiError::Conflict(format!(
                    "The label '{}' is reserved: trust decisions read it, so it can be changed but not removed.",
                    gone.key
                )));
            }
            for r in &mut host.reserved_labels {
                r.value = labels.get(&r.key).cloned();
            }
            host.labels = labels.clone();
            host.effective_labels = crate::logic::labels::effective(&host.agent_labels, labels);
            host.groups = data::groups_for(&host.effective_labels);
        }
        if let Some(notes) = &patch.notes {
            host.notes = notes.clone();
        }
        s.record(
            &actor(),
            "host.update",
            id,
            format!("{} updated {id}", actor()),
        );
        Ok(s.host_changed(id).expect("the host exists"))
    })
}

pub fn move_steward(id: &str, host: &str, note: &str) -> Result<HostSummary, ApiError> {
    admin()?;
    with(|s| {
        let cluster = s
            .clusters
            .iter_mut()
            .find(|h| h.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("No target '{id}'.")))?;
        let status = cluster.cluster_status.get_or_insert_with(Default::default);
        status.steward = Some(host.to_owned());
        status.executor = Some(host.to_owned());
        let cluster = cluster.clone();
        if let Some(d) = s.details.iter_mut().find(|d| d.summary.id == id) {
            d.summary = cluster.clone();
        }
        let why = if note.is_empty() {
            String::new()
        } else {
            format!(": {note}")
        };
        s.record(
            &actor(),
            "target.steward",
            id,
            format!("{} moved {id}'s lease to {host}{why}", actor()),
        );
        s.outbox.push(LiveEvent::HostChanged {
            host: cluster.clone(),
        });
        Ok(cluster)
    })
}

pub fn host_action(id: &str, action: &str) -> Result<HostSummary, ApiError> {
    admin()?;
    with(|s| {
        let host = s
            .hosts
            .iter_mut()
            .find(|h| h.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("No host '{id}'.")))?;
        if action == "approve"
            && let Some(missing) = host.reserved_labels.iter().find(|r| r.value.is_none())
        {
            return Err(ApiError::Conflict(format!(
                "'{id}' has no value for the reserved label '{}'; set it before approving the host.",
                missing.key
            )));
        }
        host.status = match (action, host.status) {
            ("approve", HostStatus::Pending) => HostStatus::Active,
            ("pause", HostStatus::Active | HostStatus::Pending) => HostStatus::Paused,
            ("resume", HostStatus::Paused) => HostStatus::Active,
            (_, status) => {
                return Err(ApiError::Conflict(format!(
                    "Host '{id}' is {status:?}; it cannot be {action}d."
                )));
            }
        };
        s.record(
            &actor(),
            &format!("host.{action}"),
            id,
            format!("{} {action}d {id}", actor()),
        );
        Ok(s.host_changed(id).expect("the host exists"))
    })
}

pub fn run_action(
    id: &str,
    module: &str,
    action: &str,
    note: &str,
    instances: Option<buckle_api::ActionInstances>,
) -> Result<buckle_api::ActionStarted, ApiError> {
    admin()?;
    with(|s| {
        let detail = s
            .details
            .iter()
            .find(|d| d.summary.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("No target '{id}'.")))?;
        // A cluster never connects itself: its executor runs the action.
        if detail.summary.kind == buckle_api::TargetKind::Host
            && detail.summary.connection == Connection::Offline
        {
            return Err(ApiError::Conflict(format!("{id} is offline.")));
        }
        let info = detail
            .actions
            .iter()
            .find(|a| a.module == module && a.name == action)
            .ok_or_else(|| {
                ApiError::NotFound(format!("{id} offers no action '{action}' of '{module}'."))
            })?
            .clone();
        let kind = detail.summary.kind;
        let noun = match detail.summary.kind {
            buckle_api::TargetKind::Host => "host",
            _ => "target",
        };
        let place = match instances.filter(|_| info.instances.is_some()) {
            Some(buckle_api::ActionInstances::All) => " (every instance)",
            Some(buckle_api::ActionInstances::Any) => " (one instance)",
            None => "",
        };
        let ran = format!("{} ran {module}/{action} on {id}{place}", actor());
        s.record(
            &actor(),
            &format!("{noun}.action.run"),
            id,
            if note.is_empty() {
                ran
            } else {
                format!("{ran}: {note}")
            },
        );
        let run_id = format!(
            "demo-action-{}-{}-{}",
            info.module,
            info.name,
            s.action_runs.len()
        );
        let now = Utc::now();
        s.action_runs.insert(
            0,
            buckle_api::ActionRun {
                id: run_id.clone(),
                target: id.into(),
                kind,
                module: info.module.clone(),
                action: info.name.clone(),
                label: Some(info.label.clone()),
                actor: Some(actor()),
                state: buckle_api::RunState::Succeeded,
                started_at: now,
                finished_at: Some(now + chrono::Duration::seconds(3)),
                error: None,
                trace_url: None,
            },
        );
        Ok(buckle_api::ActionStarted { run_id })
    })
}

/// Suspends or resumes a unit as the server would: the pause is kept on the
/// target's detail and its checks read `paused` while it lasts (and are
/// read again, passing, once it is resumed).
pub fn pause_unit(
    id: &str,
    unit: &str,
    resume: bool,
    note: &str,
    review_at: Option<chrono::DateTime<Utc>>,
) -> Result<Option<String>, ApiError> {
    admin()?;
    let note = note.trim();
    if note.is_empty() {
        return Err(ApiError::Conflict(
            if resume {
                "Say why it is resumed."
            } else {
                "Say why it is suspended."
            }
            .into(),
        ));
    }
    with(|s| {
        let now = Utc::now();
        let by = actor();
        let detail = s
            .details
            .iter_mut()
            .find(|d| d.summary.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("No target '{id}'.")))?;
        let was = detail.paused_units.iter().any(|p| p.unit == unit);
        if resume && !was {
            return Err(ApiError::Conflict(format!(
                "'{unit}' is not suspended on {id}."
            )));
        }
        if !resume
            && detail.summary.kind == buckle_api::TargetKind::Host
            && detail.summary.connection == Connection::Offline
        {
            return Err(ApiError::Conflict(format!(
                "{id} is out of reach: its agent is offline."
            )));
        }
        detail.paused_units.retain(|p| p.unit != unit);
        if !resume {
            detail.paused_units.push(buckle_api::PausedUnit {
                target: id.into(),
                unit: unit.into(),
                note: note.into(),
                by: by.clone(),
                at: now,
                review_at,
            });
        }
        for c in detail.health_checks.iter_mut().filter(|c| c.module == unit) {
            c.status = if resume { "pass" } else { "paused" }.into();
            c.reason = (!resume).then(|| "it is suspended".into());
            c.at = now;
        }
        s.record(
            &by,
            if resume {
                "target.unit.resume"
            } else {
                "target.unit.suspend"
            },
            id,
            format!(
                "{by} {} {unit} on {id}: {note}",
                if resume { "resumed" } else { "suspended" }
            ),
        );
        Ok(None)
    })
}

pub fn paused_units() -> Result<Vec<buckle_api::PausedUnit>, ApiError> {
    with(|s| {
        Ok(s.details
            .iter()
            .flat_map(|d| d.paused_units.iter().cloned())
            .collect())
    })
}

pub fn overview() -> Result<buckle_api::Overview, ApiError> {
    let (fleet, all) = (fleet()?, rollouts(0)?.items);
    let shown = fleet.active_rollout.clone();
    let shown = shown.or_else(|| all.first().map(|r| r.id.clone()));
    let page = revisions(0)?;
    Ok(buckle_api::Overview {
        fleet,
        targets: with(|s| Ok(target_counts(s)))?,
        units: units("", "", "", None, None)?.counts,
        rollout: shown.map(|id| rollout(&id)).transpose()?,
        revisions: page.items,
        rollouts: all,
        revisions_total: page.total,
        paused: paused_units()?,
    })
}

/// The demo answers a drift check at once: the target reads as checked now.
pub fn check_drift(id: &str, workload: Option<&str>) -> Result<HostSummary, ApiError> {
    admin()?;
    with(|s| {
        let now = Utc::now();
        let scope = match workload {
            Some(w) => format!("{w} on {id}"),
            None => id.to_owned(),
        };
        if let Some(host) = s.hosts.iter_mut().find(|h| h.id == id) {
            if host.connection == Connection::Offline {
                return Err(ApiError::Conflict(format!("{id} is offline.")));
            }
            host.drift_at = Some(now);
            s.record(
                &actor(),
                "host.drift.check",
                id,
                format!("{} asked {scope} to check for drift", actor()),
            );
            return Ok(s.host_changed(id).expect("the host exists"));
        }
        if let Some(name) = id.strip_prefix("stack:") {
            stack_mut(s, name)?.summary.drift_at = Some(now);
            s.record(
                &actor(),
                "target.drift.check",
                id,
                format!("{} asked {scope} to check for drift", actor()),
            );
            return stack_changed(s, name);
        }
        let cluster = s
            .clusters
            .iter_mut()
            .find(|h| h.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("No target '{id}'.")))?;
        cluster.drift_at = Some(now);
        let cluster = cluster.clone();
        if let Some(d) = s.details.iter_mut().find(|d| d.summary.id == id) {
            d.summary = cluster.clone();
        }
        s.record(
            &actor(),
            "target.drift.check",
            id,
            format!("{} asked {scope} to check for drift", actor()),
        );
        s.outbox.push(LiveEvent::HostChanged {
            host: cluster.clone(),
        });
        Ok(cluster)
    })
}

/// The stacks, each with its part in the rollout in progress.
fn stacks_of(s: &State) -> Vec<buckle_api::StackDetail> {
    let active = s
        .rollouts
        .iter()
        .find(|r| crate::logic::tone::rollout_active(r.summary.state));
    s.stacks
        .iter()
        .map(|d| stacks::in_rollout(d.clone(), active))
        .map(|mut d| {
            d.summary.restand();
            d
        })
        .collect()
}

fn stack_mut<'a>(
    s: &'a mut State,
    name: &str,
) -> Result<&'a mut buckle_api::StackDetail, ApiError> {
    s.stacks
        .iter_mut()
        .find(|d| d.summary.name == name)
        .ok_or_else(|| ApiError::NotFound(format!("No unit 'terraform/{name}'.")))
}

/// Brings the target's record in line with its stack, and says so.
fn stack_changed(s: &mut State, name: &str) -> Result<HostSummary, ApiError> {
    let stack = stack_mut(s, name)?.summary.clone();
    let id = crate::logic::units::stack_target(name);
    let record = s
        .details
        .iter_mut()
        .find(|d| d.summary.id == id)
        .ok_or_else(|| ApiError::NotFound(format!("No unit 'terraform/{name}'.")))?;
    record.summary.notes = stack.notes;
    record.summary.drift_at = stack.drift_at;
    let target = record.summary.clone();
    s.outbox
        .push(LiveEvent::StackChanged { stack: name.into() });
    Ok(target)
}

pub fn stacks() -> Result<buckle_api::StackList, ApiError> {
    with(|s| Ok(stacks::list(&stacks_of(s))))
}

pub fn stack(name: &str) -> Result<buckle_api::StackDetail, ApiError> {
    with(|s| {
        stacks_of(s)
            .into_iter()
            .find(|d| d.summary.name == name)
            .ok_or_else(|| ApiError::NotFound(format!("No unit 'terraform/{name}'.")))
    })
}

pub fn unlock_stack(name: &str, reason: &str) -> Result<buckle_api::StackDetail, ApiError> {
    admin()?;
    with(|s| {
        let held = stack_mut(s, name)?.summary.lock.take();
        let Some(held) = held else {
            return Err(ApiError::Conflict(format!("{name} is not locked.")));
        };
        stack_mut(s, name)?.summary.waiting = None;
        let (id, who) = (crate::logic::units::stack_target(name), actor());
        s.record(
            &who,
            "stack.unlock",
            &id,
            format!("{who} took {name}'s lock from {}: {reason}", held.host),
        );
        stack_changed(s, name).map(|_| ())
    })?;
    stack(name)
}

/// What a run that `pi-1` lost left on `target`.
fn lock(target: &str) -> buckle_api::UnitLock {
    buckle_api::UnitLock {
        target: target.to_owned(),
        lock: buckle_api::StackLock {
            host: "pi-1".into(),
            operation: "apply".into(),
            since: Utc::now() - chrono::Duration::minutes(26),
            finished: false,
            online: true,
            unsure: true,
        },
    }
}

pub fn unlock_unit(path: &str, target: &str, reason: &str) -> Result<UnitDetail, ApiError> {
    admin()?;
    with(|s| {
        if std::mem::replace(&mut s.unlocked, true) {
            return Err(ApiError::Conflict(format!(
                "'{path}' is not locked on '{target}'."
            )));
        }
        let who = actor();
        let message = format!("{who} unlocked {path} on {target}: {reason}");
        s.record(&who, "stack.unlock", path, message);
        Ok(())
    })?;
    let (driver, name) = path.split_once('/').unwrap_or_default();
    unit(driver, name)
}

pub fn upgrade_host(id: &str, version: Option<&str>) -> Result<HostSummary, ApiError> {
    admin()?;
    with(|s| {
        let host = s
            .hosts
            .iter_mut()
            .find(|h| h.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("No host '{id}'.")))?;
        if host.connection == Connection::Offline {
            return Err(ApiError::Conflict(format!(
                "{id} is offline; its agent can be upgraded once it reconnects."
            )));
        }
        let version = version
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(data::SERVER_VERSION)
            .trim()
            .trim_start_matches('v')
            .to_owned();
        if host.agent_version.as_deref() == Some(version.as_str()) {
            return Err(ApiError::Conflict(format!(
                "{id}'s agent already runs {version}."
            )));
        }
        let from = host.agent_version.clone().unwrap_or_default();
        host.upgrade = Some(AgentUpgrade {
            version: version.clone(),
            state: UpgradeState::Requested,
            requested_at: Utc::now(),
            requested_by: actor(),
            error: None,
        });
        s.record(
            &actor(),
            "host.upgrade",
            id,
            format!(
                "{} asked {id} to upgrade its agent from {from} to {version}",
                actor()
            ),
        );
        Ok(s.host_changed(id).expect("the host exists"))
    })
}

pub fn remove_target(id: &str) -> Result<(), ApiError> {
    admin()?;
    with(|s| {
        let before = s.hosts.len();
        s.hosts.retain(|h| h.id != id);
        s.details.retain(|d| d.summary.id != id);
        if s.hosts.len() == before {
            return Err(ApiError::NotFound(format!("No host '{id}'.")));
        }
        s.record(
            &actor(),
            "host.remove",
            id,
            format!("{} removed {id} and its history", actor()),
        );
        Ok(())
    })
}

pub fn preview_host(id: &str, patch: &HostPatch) -> Result<HostPreview, ApiError> {
    with(|s| {
        let host = s
            .hosts
            .iter()
            .find(|h| h.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("No host '{id}'.")))?;
        let labels = patch.labels.clone().unwrap_or_else(|| host.labels.clone());
        let effective = crate::logic::labels::effective(&host.agent_labels, &labels);
        let groups = data::groups_for(&effective);
        let phase = data::phase_for(&groups);
        Ok(HostPreview {
            effective_labels: effective,
            groups,
            phase,
        })
    })
}

fn page<T: Clone>(items: &[T], offset: u64, limit: usize) -> Page<T> {
    let start = (offset as usize).min(items.len());
    let end = (start + limit).min(items.len());
    Page {
        items: items[start..end].to_vec(),
        next: (end < items.len()).then(|| end.to_string()),
        total: items.len() as u64,
    }
}

pub fn revisions(offset: u64) -> Result<Page<RevisionSummary>, ApiError> {
    with(|s| Ok(page(&s.revisions, offset, 50)))
}

/// The demo has no validator: a revision keeps its status.
pub fn revalidate(revision: &str) -> Result<RevisionSummary, ApiError> {
    admin()?;
    with(|s| {
        s.revisions
            .iter()
            .find(|r| r.id == revision)
            .cloned()
            .ok_or_else(|| ApiError::NotFound(format!("No revision '{revision}'.")))
    })
}

pub fn start_rollout(revision: &str, note: &str) -> Result<RolloutSummary, ApiError> {
    admin()?;
    with(|s| {
        // supersede: latest. A rollout started while another runs waits for
        // it (`detected`), and skips any rollout already waiting.
        let busy = s
            .rollouts
            .iter()
            .any(|r| crate::logic::tone::rollout_active(r.summary.state));
        let rev = s
            .revisions
            .iter()
            .find(|r| r.id == revision)
            .cloned()
            .ok_or_else(|| ApiError::NotFound(format!("No revision '{revision}'.")))?;
        if rev.status == RevisionStatus::Rejected {
            return Err(ApiError::Conflict(
                "A rejected revision cannot be rolled out.".into(),
            ));
        }
        let id = (s
            .rollouts
            .iter()
            .filter_map(|r| r.summary.id.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            + 1)
        .to_string();
        let mut detail = data::active_rollout(Utc::now());
        detail.summary.id = id.clone();
        detail.summary.revision = rev.id.clone();
        detail.summary.revision_message = rev.message.clone();
        detail.summary.state = if busy {
            RolloutState::Detected
        } else {
            RolloutState::Planning
        };
        detail.summary.triggered_by = actor();
        detail.summary.started_at = Utc::now();
        detail.summary.current_phase = None;
        detail.events.clear();
        for phase in &mut detail.phases {
            phase.state = PhaseState::Pending;
            phase.approved_by = None;
            for h in &mut phase.hosts {
                h.state = HostRolloutState::PlanPending;
                h.error = None;
                h.failed_checks.clear();
            }
        }
        if let Some(r) = s.revisions.iter_mut().find(|r| r.id == revision) {
            r.rollout_id = Some(id.clone());
        }
        for r in &mut s.rollouts {
            if r.summary.state == RolloutState::Detected {
                r.summary.state = RolloutState::Skipped;
                r.summary.finished_at = Some(Utc::now());
                r.summary.end_reason = Some(format!("superseded by {id}"));
                r.summary.superseded_by = Some(id.clone());
                s.outbox.push(LiveEvent::RolloutChanged {
                    rollout: r.summary.clone(),
                });
            }
        }
        let summary = detail.summary.clone();
        s.rollouts.insert(0, detail);
        s.record(
            &actor(),
            "rollout.start",
            &id,
            format!(
                "{} started rollout {id} of {}. {note}",
                actor(),
                &revision[..7.min(revision.len())]
            ),
        );
        s.outbox.push(LiveEvent::RolloutChanged {
            rollout: summary.clone(),
        });
        Ok(summary)
    })
}

/// The demo reads a selector loosely: a target matches when its name or
/// one of its labels' values is quoted in it.
fn demo_selects(selector: &str, target: &HostSummary) -> bool {
    let selector = selector.trim();
    selector.is_empty()
        || selector.contains(&format!("\"{}\"", target.id))
        || target
            .effective_labels
            .values()
            .any(|v| selector.contains(&format!("\"{v}\"")))
}

pub fn fleet_actions(selector: &str) -> Result<Vec<buckle_api::FleetAction>, ApiError> {
    with(|s| {
        let mut out: Vec<buckle_api::FleetAction> = Vec::new();
        for d in &s.details {
            if d.summary.status != HostStatus::Active || !demo_selects(selector, &d.summary) {
                continue;
            }
            let workload = d.summary.kind != buckle_api::TargetKind::Host;
            for a in &d.actions {
                match out.iter_mut().find(|f| {
                    f.workload == workload && f.action.module == a.module && f.action.name == a.name
                }) {
                    Some(f) => f.targets.push(d.summary.id.clone()),
                    None => out.push(buckle_api::FleetAction {
                        action: a.clone(),
                        workload,
                        targets: vec![d.summary.id.clone()],
                    }),
                }
            }
        }
        out.sort_by(|a, b| {
            (a.workload, &a.action.module, &a.action.name).cmp(&(
                b.workload,
                &b.action.module,
                &b.action.name,
            ))
        });
        Ok(out)
    })
}

pub fn start_action_rollout(
    body: &buckle_api::StartActionRollout,
) -> Result<RolloutSummary, ApiError> {
    admin()?;
    let selector = body.selector.clone().unwrap_or_default();
    let found = fleet_actions(&selector)?
        .into_iter()
        .find(|f| {
            f.workload == body.workload
                && f.action.module == body.module
                && f.action.name == body.action
        })
        .ok_or_else(|| {
            ApiError::NotFound(format!(
                "No target offers the action '{}' of '{}'.",
                body.action, body.module
            ))
        })?;
    // The demo always has a rollout under way, which the server would refuse
    // to start beside: the demo starts it anyway.
    with(|s| {
        let stable = s
            .revisions
            .iter()
            .find(|r| r.is_stable)
            .cloned()
            .ok_or_else(|| ApiError::Conflict("There is no stable revision yet.".into()))?;
        let id = (s
            .rollouts
            .iter()
            .filter_map(|r| r.summary.id.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            + 1)
        .to_string();
        let mut detail = data::active_rollout(Utc::now());
        detail.summary.id = id.clone();
        detail.summary.revision = stable.id.clone();
        detail.summary.revision_message =
            format!("{} ({}/{})", found.action.label, body.module, body.action);
        detail.summary.action = Some(buckle_api::RolloutActionInfo {
            module: body.module.clone(),
            action: body.action.clone(),
            label: found.action.label.clone(),
            selector: body.selector.clone(),
            instances: body.instances,
            schedule: None,
        });
        detail.summary.state = RolloutState::Rolling;
        detail.summary.triggered_by = actor();
        detail.summary.started_at = Utc::now();
        detail.events.clear();
        detail.plans.clear();
        for (i, phase) in detail.phases.iter_mut().enumerate() {
            phase.state = if i == 0 {
                PhaseState::Open
            } else {
                PhaseState::Pending
            };
            phase.approved_by = None;
            phase.hosts.retain(|h| found.targets.contains(&h.host));
            if body.workload {
                // One placement of the workload per cluster, as the server freezes them.
                let mut seen = std::collections::BTreeSet::new();
                phase.hosts.retain(|h| seen.insert(h.host.clone()));
                for h in &mut phase.hosts {
                    h.workload = Some(body.module.clone());
                    h.kind = buckle_api::TargetKind::Workload;
                }
            }
            for h in &mut phase.hosts {
                h.state = HostRolloutState::Planned;
                h.error = None;
                h.failed_checks.clear();
            }
        }
        detail.summary.current_phase = detail.phases.first().map(|p| p.name.clone());
        detail.summary.hosts_total = detail.phases.iter().map(|p| p.hosts.len() as u32).sum();
        detail.summary.hosts_done = 0;
        detail.summary.hosts_failed = 0;
        let summary = detail.summary.clone();
        s.rollouts.insert(0, detail);
        s.record(
            &actor(),
            "rollout.detected",
            &id,
            format!(
                "rollout of {}/{} on {} targets created by {}. {}",
                body.module,
                body.action,
                found.targets.len(),
                actor(),
                body.note
            ),
        );
        s.outbox.push(LiveEvent::RolloutChanged {
            rollout: summary.clone(),
        });
        Ok(summary)
    })
}

/// The demo's rollout under way would have the server refuse: the demo
/// starts the repair anyway.
pub fn repair(scope: buckle_api::RepairScope, note: &str) -> Result<RolloutSummary, ApiError> {
    admin()?;
    let stable = with(|s| Ok(s.revisions.iter().find(|r| r.is_stable).cloned()))?
        .ok_or_else(|| ApiError::Conflict("There is no stable revision yet.".into()))?;
    let held = stable.rollout_id.clone();
    // Only what differs is put back, as the server has it.
    let drifted = |s: &State, target: &str| {
        let mut details = s.details.iter();
        details.find(|d| d.summary.id == target).is_some_and(|d| {
            let mut units = d
                .drift
                .iter()
                .map(|x| units::path_on(&d.summary, &x.module));
            scope.units.is_empty() || units.any(|path| scope.covers(target, &path))
        })
    };
    let any = with(|s| Ok(s.details.iter().any(|d| drifted(s, &d.summary.id))))?;
    if !any {
        return Err(ApiError::Conflict(format!(
            "No target has {scope} drifted."
        )));
    }
    let started = start_rollout(&stable.id, note)?;
    with(|s| {
        let here: Vec<String> = s
            .details
            .iter()
            .map(|d| d.summary.id.clone())
            .filter(|id| scope.covers_target(id) && drifted(s, id))
            .collect();
        if let Some(r) = s.revisions.iter_mut().find(|r| r.id == stable.id) {
            r.rollout_id = held.clone();
        }
        let detail = s
            .rollouts
            .iter_mut()
            .find(|r| r.summary.id == started.id)
            .ok_or_else(|| ApiError::NotFound("The repair is gone.".into()))?;
        detail.summary.revision_message = format!("Repair {scope}");
        detail.summary.state = RolloutState::Planning;
        for phase in &mut detail.phases {
            phase.hosts.retain(|h| {
                here.contains(&h.host) && h.unit.as_ref().is_none_or(|u| scope.covers(&h.host, u))
            });
        }
        let hosts = detail.phases.iter().map(|p| p.hosts.len() as u32);
        detail.summary.hosts_total = hosts.sum();
        detail.summary.hosts_done = 0;
        detail.summary.hosts_failed = 0;
        detail.summary.repair = Some(scope.clone());
        let summary = detail.summary.clone();
        s.outbox.push(LiveEvent::RolloutChanged {
            rollout: summary.clone(),
        });
        Ok(summary)
    })
}

pub fn action_runs(before: Option<&str>) -> Result<Page<buckle_api::ActionRun>, ApiError> {
    with(|s| {
        let start = match before {
            Some(b) => s
                .action_runs
                .iter()
                .position(|r| r.id == b)
                .map_or(s.action_runs.len(), |i| i + 1),
            None => 0,
        };
        let items: Vec<_> = s.action_runs.iter().skip(start).take(50).cloned().collect();
        let next = (start + items.len() < s.action_runs.len())
            .then(|| items.last().map(|r| r.id.clone()))
            .flatten();
        Ok(Page {
            items,
            next,
            total: s.action_runs.len() as u64,
        })
    })
}

pub fn schedules() -> Result<Vec<buckle_api::ScheduleInfo>, ApiError> {
    with(|s| Ok(s.schedules.iter().map(|d| d.schedule.clone()).collect()))
}

pub fn schedule(name: &str) -> Result<buckle_api::ScheduleDetail, ApiError> {
    with(|s| {
        s.schedules
            .iter()
            .find(|d| d.schedule.name == name)
            .cloned()
            .ok_or_else(|| {
                ApiError::NotFound(format!("The stable revision has no schedule '{name}'."))
            })
    })
}

pub fn rollouts(offset: u64) -> Result<Page<RolloutSummary>, ApiError> {
    with(|s| {
        let list: Vec<RolloutSummary> = s.rollouts.iter().map(with_changes).collect();
        Ok(page(&list, offset, 50))
    })
}

pub fn rollout(id: &str) -> Result<RolloutDetail, ApiError> {
    with(|s| {
        s.rollout_mut(id).map(|r| RolloutDetail {
            summary: with_changes(r),
            ..r.clone()
        })
    })
}

/// A rollout's summary with what it changes, as the server fills it in.
fn with_changes(d: &RolloutDetail) -> RolloutSummary {
    RolloutSummary {
        changes: d
            .fleet
            .as_ref()
            .filter(|f| !f.hosts.is_empty())
            .map(|f| f.changes()),
        ..d.summary.clone()
    }
}

fn event(kind: &str, message: String, host: Option<&str>, phase: Option<&str>) -> RolloutEvent {
    RolloutEvent {
        at: Utc::now(),
        kind: kind.into(),
        message,
        // A placement's `cluster/workload` key names both, as the server does.
        host: host.map(|h| buckle_api::split_placement_key(h).0.into()),
        workload: host.and_then(|h| buckle_api::split_placement_key(h).1.map(Into::into)),
        phase: phase.map(Into::into),
        actor: Some(actor()),
    }
}

/// The timeline entries a demo action added (from index `before`), as the
/// server's stream would deliver them.
pub(super) fn timeline(detail: &RolloutDetail, before: usize) -> Vec<LiveEvent> {
    detail.events[before.min(detail.events.len())..]
        .iter()
        .map(|event| LiveEvent::RolloutTimeline {
            rollout_id: detail.summary.id.clone(),
            event: event.clone(),
        })
        .collect()
}

pub fn approve(id: &str, request: &ApproveRequest) -> Result<RolloutDetail, ApiError> {
    admin()?;
    with(|s| {
        let detail = s.rollout_mut(id)?;
        let before = detail.events.len();
        let index = detail
            .phases
            .iter()
            .position(|p| p.name == request.phase)
            .ok_or_else(|| ApiError::NotFound(format!("No phase '{}'.", request.phase)))?;
        // As the server: a phase is approved once the phases before it finish.
        let running: Vec<&str> = detail.phases[..index]
            .iter()
            .filter(|p| !matches!(p.state, PhaseState::Done | PhaseState::Skipped))
            .map(|p| p.name.as_str())
            .collect();
        if !running.is_empty() {
            return Err(ApiError::Conflict(format!(
                "Phase '{}' can be approved once {} finished.",
                request.phase,
                running.join(", ")
            )));
        }
        let phase = &mut detail.phases[index];
        if phase.approved_by.is_some() && phase.hosts.iter().all(|h| !h.needs_approval) {
            return Err(ApiError::Conflict(format!(
                "Phase {} is already approved.",
                phase.name
            )));
        }
        let mut covered = 0;
        for h in &mut phase.hosts {
            let key = crate::logic::units::key(h);
            if request.target.as_ref().is_some_and(|t| *t != key) {
                continue;
            }
            if h.plan_digest
                .as_ref()
                .is_some_and(|d| request.plan_digests.contains(d))
            {
                h.needs_approval = false;
                // As the server: a held target starts again from its baseline.
                if h.state == HostRolloutState::Held {
                    h.state = HostRolloutState::Planned;
                    h.error = None;
                    h.failed_checks.clear();
                }
                covered += 1;
            }
        }
        phase.approved_by = Some(actor());
        phase.approved_at = Some(Utc::now());
        if phase.state == PhaseState::AwaitingApproval
            && phase.hosts.iter().all(|h| !h.needs_approval)
        {
            phase.state = PhaseState::Pending;
        }
        let name = phase.name.clone();
        let changed: Vec<_> = phase.hosts.clone();
        let message = format!(
            "Approved {} for {covered} targets.",
            crate::logic::format::count(request.plan_digests.len(), "plan", "plans")
        );
        detail
            .events
            .push(event("phase.approved", message.clone(), None, Some(&name)));
        let summary = detail.summary.clone();
        let snapshot = detail.clone();
        s.outbox.extend(timeline(&snapshot, before));
        for h in changed {
            s.outbox.push(LiveEvent::RolloutHostChanged {
                rollout_id: id.into(),
                host: h,
            });
        }
        s.outbox
            .push(LiveEvent::RolloutChanged { rollout: summary });
        s.record(
            &actor(),
            "rollout.approve",
            id,
            format!(
                "{} approved {name} of rollout {id}: {message} {}",
                actor(),
                request.note
            ),
        );
        Ok(stood(snapshot))
    })
}

pub fn rollout_action(id: &str, action: &str, note: &str) -> Result<RolloutDetail, ApiError> {
    admin()?;
    with(|s| {
        let detail = s.rollout_mut(id)?;
        let before = detail.events.len();
        let state = detail.summary.state;
        // Host-wide decisions: they act on the rollout's failed or baking
        // hosts, and a retry lifts a pause.
        let hosts = |want: HostRolloutState| {
            detail
                .phases
                .iter()
                .flat_map(|p| &p.hosts)
                .filter(|h| h.state == want)
                .count()
        };
        let next = match (action, state) {
            ("retry", s)
                if !crate::logic::tone::rollout_finished(s)
                    && hosts(HostRolloutState::Failed) > 0 =>
            {
                detail
                    .phases
                    .iter_mut()
                    .flat_map(|p| p.hosts.iter_mut())
                    .filter(|h| h.state == HostRolloutState::Failed)
                    .for_each(replan);
                if s == RolloutState::Paused {
                    RolloutState::Rolling
                } else {
                    s
                }
            }
            ("expedite", s)
                if !crate::logic::tone::rollout_finished(s)
                    && hosts(HostRolloutState::Baking) > 0 =>
            {
                detail
                    .phases
                    .iter_mut()
                    .flat_map(|p| p.hosts.iter_mut())
                    .filter(|h| h.state == HostRolloutState::Baking)
                    .for_each(expedite);
                s
            }
            (
                "pause",
                RolloutState::Rolling
                | RolloutState::Baking
                | RolloutState::AwaitingApproval
                | RolloutState::Planning,
            ) => RolloutState::Paused,
            ("resume", RolloutState::Paused) => RolloutState::Rolling,
            ("rollback", RolloutState::Paused | RolloutState::Rolling | RolloutState::Baking) => {
                RolloutState::RolledBack
            }
            ("abort", s) if !crate::logic::tone::rollout_finished(s) => RolloutState::Aborted,
            _ => {
                return Err(ApiError::Conflict(format!(
                    "Rollout {id} is {}; it cannot {action}.",
                    crate::logic::tone::rollout_state_label(state)
                )));
            }
        };
        detail.summary.state = next;
        if next == RolloutState::Paused {
            detail.summary.pause_reason = Some(format!("paused by {}", actor()));
        } else if next == RolloutState::Rolling {
            detail.summary.pause_reason = None;
        }
        if crate::logic::tone::rollout_finished(next) {
            detail.summary.finished_at = Some(Utc::now());
            detail.summary.current_phase = None;
        }
        if next == RolloutState::RolledBack {
            for phase in &mut detail.phases {
                for h in &mut phase.hosts {
                    if matches!(
                        h.state,
                        HostRolloutState::Healthy
                            | HostRolloutState::Baking
                            | HostRolloutState::Applying
                            | HostRolloutState::Failed
                    ) {
                        h.state = HostRolloutState::RolledBack;
                    }
                }
            }
        }
        detail.events.push(event(
            &format!("rollout.{action}"),
            format!("{action} by {}. {note}", actor()),
            None,
            None,
        ));
        let snapshot = detail.clone();
        s.outbox.extend(timeline(&snapshot, before));
        s.outbox.push(LiveEvent::RolloutChanged {
            rollout: snapshot.summary.clone(),
        });
        s.record(
            &actor(),
            &format!("rollout.{action}"),
            id,
            format!("{} {action} rollout {id}. {note}", actor()),
        );
        Ok(stood(snapshot))
    })
}

pub fn reject(id: &str, reason: &str) -> Result<RolloutDetail, ApiError> {
    admin()?;
    if reason.trim().is_empty() {
        return Err(ApiError::Server(
            "Say why the rollout is rejected: the reason is recorded in the audit log.".into(),
        ));
    }
    with(|s| {
        let detail = s.rollout_mut(id)?;
        let before = detail.events.len();
        if detail.summary.state != RolloutState::AwaitingApproval {
            return Err(ApiError::Conflict(format!(
                "Rollout {id} is not awaiting approval, so there is nothing to reject; abort it instead."
            )));
        }
        let phase = detail.summary.current_phase.clone();
        detail.summary.state = RolloutState::Aborted;
        detail.summary.finished_at = Some(Utc::now());
        detail.summary.current_phase = None;
        detail.events.push(event(
            "rollout.abort",
            format!("{} aborted the rollout. Rejected: {reason}", actor()),
            None,
            None,
        ));
        detail.events.push(event(
            "rollout.reject",
            format!("{} rejected the rollout: {reason}", actor()),
            None,
            phase.as_deref(),
        ));
        let snapshot = detail.clone();
        s.outbox.extend(timeline(&snapshot, before));
        s.outbox.push(LiveEvent::RolloutChanged {
            rollout: snapshot.summary.clone(),
        });
        s.record(
            &actor(),
            "rollout.reject",
            id,
            format!("{} rejected the rollout: {reason}", actor()),
        );
        Ok(stood(snapshot))
    })
}

fn host_entry(
    s: &mut State,
    id: &str,
    host: &str,
    f: impl FnOnce(&mut buckle_api::RolloutHost) -> Result<String, ApiError>,
) -> Result<RolloutDetail, ApiError> {
    let detail = s.rollout_mut(id)?;
    let before = detail.events.len();
    let entry = detail
        .phases
        .iter_mut()
        .flat_map(|p| p.hosts.iter_mut())
        .find(|h| crate::logic::units::key(h) == host)
        .ok_or_else(|| ApiError::NotFound(format!("Host '{host}' is not in rollout {id}.")))?;
    let message = f(entry)?;
    entry.updated_at = Utc::now();
    let (changed, phase) = (entry.clone(), entry.phase.clone());
    detail.events.push(event(
        "host.operator",
        message.clone(),
        Some(host),
        Some(&phase),
    ));
    let snapshot = detail.clone();
    s.outbox.push(LiveEvent::RolloutHostChanged {
        rollout_id: id.into(),
        host: changed,
    });
    s.outbox.extend(timeline(&snapshot, before));
    s.record(&actor(), "rollout.host", host, message);
    Ok(stood(snapshot))
}

/// A host re-planned (retried): its plan and error are gone until it answers.
fn replan(h: &mut buckle_api::RolloutHost) {
    h.state = HostRolloutState::PlanPending;
    h.error = None;
    h.error_detail = None;
    h.failed_checks.clear();
}

fn expedite(h: &mut buckle_api::RolloutHost) {
    h.state = HostRolloutState::Healthy;
    h.bake_until = None;
}

pub fn rollout_phase_action(
    id: &str,
    phase: &str,
    action: &str,
    note: &str,
) -> Result<RolloutDetail, ApiError> {
    admin()?;
    with(|s| {
        let detail = s.rollout_mut(id)?;
        let before = detail.events.len();
        let p = detail
            .phases
            .iter_mut()
            .find(|p| p.name == phase)
            .ok_or_else(|| ApiError::NotFound(format!("Rollout {id} has no phase '{phase}'.")))?;
        if action != "expedite" {
            return Err(ApiError::NotFound(format!("No phase action '{action}'.")));
        }
        let baking: Vec<&mut buckle_api::RolloutHost> = p
            .hosts
            .iter_mut()
            .filter(|h| h.state == HostRolloutState::Baking)
            .collect();
        if baking.is_empty() {
            return Err(ApiError::Conflict(format!(
                "No host in {phase} is baking, so there is nothing to expedite."
            )));
        }
        let mut changed = Vec::new();
        for h in baking {
            expedite(h);
            h.updated_at = Utc::now();
            changed.push(h.clone());
        }
        p.bake_until = None;
        let message = format!("{} expedited {phase}. {note}", actor());
        detail.events.push(event(
            "rollout.operator",
            message.clone(),
            None,
            Some(phase),
        ));
        let snapshot = detail.clone();
        s.outbox.extend(
            changed
                .into_iter()
                .map(|host| LiveEvent::RolloutHostChanged {
                    rollout_id: id.into(),
                    host,
                }),
        );
        s.outbox.extend(timeline(&snapshot, before));
        s.record(&actor(), "rollout.phase", phase, message);
        Ok(stood(snapshot))
    })
}

pub fn rollout_host_action(
    id: &str,
    host: &str,
    action: &str,
    note: &str,
) -> Result<RolloutDetail, ApiError> {
    admin()?;
    with(|s| {
        host_entry(s, id, host, |h| {
            match (action, h.state) {
                (
                    "retry",
                    HostRolloutState::PlanPending
                    | HostRolloutState::Planned
                    | HostRolloutState::Failed
                    | HostRolloutState::Held
                    | HostRolloutState::Skipped
                    | HostRolloutState::Pending,
                ) => replan(h),
                ("expedite", HostRolloutState::Baking) => expedite(h),
                ("skip", _) => {
                    h.state = HostRolloutState::Skipped;
                    h.error = Some(format!("Skipped by {}: {note}", actor()));
                }
                (
                    "force",
                    HostRolloutState::Held
                    | HostRolloutState::Planned
                    | HostRolloutState::Failed
                    | HostRolloutState::Healthy
                    | HostRolloutState::Skipped
                    | HostRolloutState::Pending,
                ) => {
                    h.state = HostRolloutState::Applying;
                    h.error = None;
                }
                (_, state) => {
                    return Err(ApiError::Conflict(format!(
                        "{host} is {}; it cannot be {action}ed.",
                        crate::logic::tone::host_state_label(state)
                    )));
                }
            }
            Ok(format!("{} {action} {host}. {note}", actor()))
        })
    })
}

pub fn continue_host(
    id: &str,
    host: &str,
    request: &ContinueRequest,
) -> Result<RolloutDetail, ApiError> {
    admin()?;
    with(|s| {
        host_entry(s, id, host, |h| {
            if h.state != HostRolloutState::Failed || h.failed_checks.is_empty() {
                return Err(ApiError::Conflict(format!(
                    "{host} has no failed health check to waive; retry it instead."
                )));
            }
            h.waived_checks = request.waive_checks.clone();
            h.failed_checks
                .retain(|c| !request.waive_checks.contains(c));
            h.state = HostRolloutState::Applying;
            h.error = None;
            Ok(format!(
                "{} continued {host} waiving {}. {}",
                actor(),
                request.waive_checks.join(", "),
                request.note
            ))
        })
    })
}

pub fn audit(
    filter: &str,
    before: Option<u64>,
    progress: bool,
) -> Result<Page<AuditEntry>, ApiError> {
    if let crate::logic::filter::Check::Invalid { message, .. } =
        crate::logic::filter::check(filter)
    {
        return Err(ApiError::Server(format!(
            "The filter is not valid: {message}"
        )));
    }
    with(|s| {
        let matched: Vec<AuditEntry> = crate::logic::filter::filter_entries(&s.audit, filter)
            .into_iter()
            .filter(|e| before.is_none_or(|b| e.id < b))
            .filter(|e| progress || !e.is_progress())
            .cloned()
            .collect();
        let total = matched.len() as u64;
        let items: Vec<AuditEntry> = matched.into_iter().take(100).collect();
        let next = ((items.len() as u64) < total)
            .then(|| items.last().map(|e| e.id.to_string()))
            .flatten();
        Ok(Page { items, next, total })
    })
}

// ------------------------------------------------------------------ joining hosts

/// A tailnet server with Tailscale provisioning that also takes tokens.
pub fn join_options() -> Result<JoinOptions, ApiError> {
    admin()?;
    Ok(JoinOptions {
        methods: vec![JoinMethod::Tailscale, JoinMethod::Token],
        server_url: "http://buckle.example.ts.net:7700".into(),
        tailscale: Some(TailscaleJoinOptions {
            tags: vec!["tag:buckle".into(), "tag:edge".into()],
            consent: true,
        }),
        ttl_seconds: 3600,
        approval_required: true,
        reserved_labels: vec![data::RESERVED_LABEL.into()],
    })
}

/// What the server would render, near enough to review the wizard by.
fn demo_command(r: &JoinRequest, tags: &[String]) -> String {
    let windows = r.platform == JoinPlatform::Windows;
    let (head, cont) = if windows {
        (
            "& ([scriptblock]::Create((irm https://github.com/SierraSoftworks/buckle/releases/latest/download/install.ps1)))",
            " `",
        )
    } else {
        (
            "curl -fsSL https://github.com/SierraSoftworks/buckle/releases/latest/download/install.sh | sudo sh -s --",
            " \\",
        )
    };
    let mut lines = vec![head.to_owned()];
    if r.method == JoinMethod::Tailscale {
        let (key, tag_flag, host_flag) = if windows {
            ("-TailscaleAuthKey", "-TailscaleTags", "-TailscaleHostname")
        } else {
            (
                "--tailscale-auth-key",
                "--tailscale-tags",
                "--tailscale-hostname",
            )
        };
        lines.push(format!("  {key} tskey-auth-kDEMO1CNTRL-0123456789abcdef"));
        let tags = if tags.is_empty() {
            "tag:buckle".to_owned()
        } else {
            tags.join(",")
        };
        lines.push(format!("  {tag_flag} {tags}"));
        if let Some(h) = &r.host_id {
            lines.push(format!("  {host_flag} {h}"));
        }
    }
    lines.push("  up --server http://buckle.example.ts.net:7700".into());
    lines.push("    --insecure-plaintext".into());
    lines.push("    --token 3f9a0c4e1b7d2a6f9c0e".into());
    if let Some(h) = &r.host_id {
        lines.push(format!("    --host-id {h}"));
    }
    for (k, v) in &r.labels {
        lines.push(format!("    --label {k}={v}"));
    }
    let last = lines.len() - 1;
    lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| if i == last { l } else { format!("{l}{cont}") })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn create_join(r: &JoinRequest) -> Result<JoinTicket, ApiError> {
    admin()?;
    if r.server_labels
        .get(data::RESERVED_LABEL)
        .is_none_or(|v| v.trim().is_empty())
    {
        return Err(ApiError::Conflict(format!(
            "This fleet reserves the label '{}': give the new host a value for it.",
            data::RESERVED_LABEL
        )));
    }
    let now = Utc::now();
    let platform = serde_json::to_value(r.platform)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let id = format!("demo-{platform}-{}", now.timestamp_millis());
    let ticket = JoinTicket {
        id: id.clone(),
        platform: r.platform,
        method: r.method,
        host_id: r.host_id.clone(),
        labels: r.labels.clone(),
        server_labels: r.server_labels.clone(),
        created_by: actor(),
        created_at: now,
        expires_at: now + chrono::Duration::hours(1),
        state: match r.method {
            // Consent is skipped: the demo comes straight back with a key.
            JoinMethod::Tailscale => JoinState::Authorize {
                authorize_url: format!("/hosts?join={id}"),
            },
            JoinMethod::Token => JoinState::Ready {
                command: demo_command(r, &[]),
            },
        },
    };
    with(|s| {
        let mut stored = ticket.clone();
        if r.method == JoinMethod::Tailscale {
            stored.state = JoinState::Ready {
                command: demo_command(r, &r.tailscale_tags),
            };
        }
        s.joins.push(stored);
        s.record(
            &actor(),
            "join.created",
            &ticket.id,
            format!("{} created a join command", actor()),
        );
    });
    Ok(ticket)
}

pub fn join_ticket(id: &str) -> Result<JoinTicket, ApiError> {
    admin()?;
    with(|s| s.joins.iter().find(|t| t.id == id).cloned()).ok_or_else(|| {
        ApiError::NotFound("That join command does not exist or has expired.".into())
    })
}
