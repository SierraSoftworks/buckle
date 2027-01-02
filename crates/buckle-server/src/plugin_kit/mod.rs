//! `buckle plugin test`: whether a plugin keeps the promises of the protocol
//! (`plugin.proto`), tried on a live one with a server that asks what a real one
//! would, and then some. It adds, changes and removes the units of a test
//! repository on whatever system that says.

mod server;

use crate::source::schemas::{self, Schemas};
use buckle_core::engine::Revision;
use buckle_core::model::Need;
use buckle_core::secrets::{InstallKey, Secret, SecretStore};
use buckle_proto::v3::{self, from_plugin::Message as From, to_plugin::Message as To};
use server::{Event, Server};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

/// How the plugin reaches its server, as the SDKs read it from the environment.
#[derive(Debug, Clone)]
pub struct Access {
    pub server: String,
    pub token: String,
    pub name: String,
    pub state_dir: PathBuf,
}

impl Access {
    pub fn environment(&self) -> [(&'static str, String); 4] {
        [
            ("BUCKLE_SERVER", self.server.clone()),
            ("BUCKLE_TOKEN", self.token.clone()),
            ("BUCKLE_NAME", self.name.clone()),
            ("BUCKLE_STATE_DIR", self.state_dir.display().to_string()),
        ]
    }
}

/// The plugin under test. It is killed, without a warning, when what `start`
/// returned is dropped.
pub trait Program: Send + Sync {
    fn start(&self, access: &Access) -> std::io::Result<Box<dyn Running>>;
    /// What it has written to its log.
    fn log(&self) -> String {
        String::new()
    }
}

pub trait Running: Send {
    /// How it ended, where it did so by itself.
    fn ended(&mut self) -> Option<String> {
        None
    }
}

/// What came of one thing that was tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub what: &'static str,
    /// Why it is not so.
    pub problem: Option<String>,
    /// What kept it from being tried.
    pub skipped: Option<String>,
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub findings: Vec<Finding>,
    /// Units that were made and could not be removed again.
    pub left: Vec<String>,
    /// Units that the plugin was killed over before it had kept a state of what it
    /// made.
    pub unsure: Vec<String>,
    /// Somebody stopped it before everything was tried.
    pub stopped: bool,
}

pub struct Suite {
    pub revision: Arc<Revision>,
    /// The same repository after a change.
    pub then: Option<Arc<Revision>>,
    /// Remove units that are there before the plugin made any.
    pub remove_existing: bool,
    /// Of secrets that the test system needs. The others are made up.
    pub secrets: BTreeMap<String, String>,
    /// How long the plugin may take for one answer.
    pub patience: Duration,
    pub state_dir: PathBuf,
}

/// A unit on its target.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Spot {
    driver: String,
    target: String,
    unit: String,
}

impl Spot {
    fn scope(&self) -> v3::Scope {
        v3::Scope {
            driver: self.driver.clone(),
            target: self.target.clone(),
            units: vec![self.unit.clone()],
        }
    }

    fn is(&self, scope: &Option<v3::Scope>) -> bool {
        scope
            .as_ref()
            .is_some_and(|s| s.target == self.target && s.units == [self.unit.as_str()])
    }
}

impl std::fmt::Display for Spot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} on {}", self.unit, self.target)
    }
}

type Tried<T = ()> = Result<T, String>;

const REVISION: &str = "test";
const THEN: &str = "then";
/// A plan that nobody made.
const WRONG: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// How long a system may take until it shows what was done to it.
const SETTLES: Duration = Duration::from_secs(10);

/// The units in the order that their `needs` ask for, as far as they are here.
fn levels(mut left: Vec<(Spot, Vec<Need>)>) -> Vec<Vec<Spot>> {
    let mut levels = Vec::new();
    while !left.is_empty() {
        let waits = |needs: &[Need]| {
            needs.iter().any(|need| {
                let on = match need {
                    Need::Placement { target, .. } => Some(target),
                    _ => None,
                };
                let path = need.path().map(ToString::to_string);
                left.iter().any(|(s, _)| {
                    Some(&s.unit) == path.as_ref() && on.is_none_or(|on| *on == s.target)
                })
            })
        };
        let (later, mut now): (Vec<_>, Vec<_>) =
            left.iter().cloned().partition(|(_, needs)| waits(needs));
        left = later;
        // A circle, which the repository's own check has refused.
        if now.is_empty() {
            now = std::mem::take(&mut left);
        }
        levels.push(now.into_iter().map(|(spot, _)| spot).collect());
    }
    levels
}

struct Kit<'a> {
    suite: &'a Suite,
    program: &'a dyn Program,
    access: Access,
    server: Arc<Server>,
    heard: mpsc::UnboundedReceiver<Event>,
    running: Option<Box<dyn Running>>,
    hello: v3::Register,
    /// The units whose `needs` are met by what is before them, and so on.
    levels: Vec<Vec<Spot>>,
    /// What the plugin may have made and not removed.
    there: BTreeSet<Spot>,
    unsure: Vec<String>,
    runs: u32,
    findings: Vec<Finding>,
    told: &'a (dyn Fn(&Finding) + Sync),
}

impl Suite {
    fn revisions(&self) -> BTreeMap<String, Arc<Revision>> {
        let then = self.then.iter().map(|r| (THEN.to_owned(), r.clone()));
        then.chain([(REVISION.to_owned(), self.revision.clone())])
            .collect()
    }

    /// Tries everything, and says what came of each as it does. An error is a
    /// repository that nothing can be tried with. What was made is removed again,
    /// whatever happens: also when `stop` has something, and until it has more.
    pub async fn run(
        &self,
        program: &dyn Program,
        told: &(dyn Fn(&Finding) + Sync),
        stop: &mut mpsc::UnboundedReceiver<()>,
    ) -> buckle_core::Result<Outcome> {
        let revisions = self.revisions();
        let mut names = BTreeSet::new();
        for revision in revisions.values() {
            buckle_core::engine::validate(revision)?.into_result()?;
            names.extend(revision.fleet.secrets.keys());
        }
        let key = InstallKey::generate();
        let mut secrets = SecretStore::new();
        for name in names {
            let value = self.secrets.get(name).cloned();
            let value = value.unwrap_or_else(|| made_up(name));
            secrets.insert(Secret::new(name.as_str(), value, &key));
        }
        let (server, heard) = Server::new(revisions, Arc::new(secrets));
        server.state().current = REVISION.into();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let listener = listener.map_err(no_port)?;
        let address = listener.local_addr().map_err(no_port)?;
        let served = v3::plugins_server::PluginsServer::new(server::Served(server.clone()));
        let serving = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(served)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut kit = Kit {
            suite: self,
            program,
            access: Access {
                server: format!("http://{address}"),
                token: server::TOKEN.into(),
                name: "plugin-test".into(),
                state_dir: self.state_dir.clone(),
            },
            server,
            heard,
            running: None,
            hello: v3::Register::default(),
            levels: Vec::new(),
            there: BTreeSet::new(),
            unsure: Vec::new(),
            runs: 0,
            findings: Vec::new(),
            told,
        };
        // What ends early here has been said.
        let stopped = tokio::select! {
            _ = kit.everything() => false,
            Some(()) = stop.recv() => true,
        };
        tokio::select! {
            () = kit.clean_up() => {}
            Some(()) = stop.recv() => {}
        }
        drop(kit.running.take());
        serving.abort();
        Ok(Outcome {
            unsure: kit.unsure,
            left: kit.there.iter().map(Spot::to_string).collect(),
            findings: kit.findings,
            stopped,
        })
    }
}

fn made_up(name: &str) -> String {
    format!("made-up-value-of-{name}")
}

fn no_port(e: std::io::Error) -> buckle_core::Error {
    buckle_core::error::wrap_system(
        e,
        "The test server could not listen on this machine.",
        &["Check that a program may open a port on 127.0.0.1."],
    )
}

/// A plan as the kit compares it.
fn same(a: &v3::Planned, b: &v3::Planned) -> bool {
    a.digest == b.digest && a.steps == b.steps
}

fn or_nothing(planned: &v3::Planned) -> String {
    match planned.steps.is_empty() {
        true => "nothing".into(),
        false => summaries(planned),
    }
}

fn summaries(planned: &v3::Planned) -> String {
    let steps = planned.steps.iter();
    let steps: Vec<String> = steps.map(|s| format!("{} ({})", s.id, s.summary)).collect();
    steps.join(", ")
}

impl Kit<'_> {
    fn note(&mut self, what: &'static str, came: Tried) -> Tried {
        let finding = Finding {
            what,
            problem: came.clone().err(),
            skipped: None,
        };
        (self.told)(&finding);
        self.findings.push(finding);
        came
    }

    fn skip(&mut self, what: &'static str, why: &str) {
        let finding = Finding {
            what,
            problem: None,
            skipped: Some(why.to_owned()),
        };
        (self.told)(&finding);
        self.findings.push(finding);
    }

    async fn everything(&mut self) -> Tried {
        let came = self.registers().await;
        self.note("It registers with a driver that the repository uses", came)?;
        let came = self.schemas();
        self.note("Its schemas allow what the repository says", came)?;
        let came = self.ready().await;
        self.note("It says that each target can take work", came)?;
        let came = self.none_there().await;
        self.note("None of the units is there yet", came)?;
        let first = self.levels[0].clone();
        let came = self.plans(&first).await;
        let plans = came.clone().unwrap_or_default();
        self.note(
            "Planning changes nothing: a second plan is the same",
            came.map(drop),
        )?;
        let came = self.refuses(&plans).await;
        self.note("It applies nothing but the plan that was approved", came)?;
        let came = self.applies(&first, &plans).await;
        let reports = came.clone().unwrap_or_default();
        self.note(
            "It applies plans, and one at a time on a target",
            came.map(drop),
        )?;
        let came = self.repeats(&reports).await;
        self.note(
            "It repeats what came of a run until the server has it",
            came,
        )?;
        let mut all = plans.clone();
        if self.levels.len() > 1 {
            let came = self.dependents(&mut all).await;
            self.note("It makes units after those that they need", came)?;
        }
        let what = "Each unit has a plan of its own";
        match all.len() {
            1 => self.skip(what, "the repository has one unit"),
            _ => {
                let came = self.plans_differ(&all);
                let _ = self.note(what, came);
            }
        }
        let came = self.nothing_left().await;
        self.note("After an apply, nothing is left to do", came)?;
        let came = self.checks().await;
        let _ = self.note("It says how its units do", came);
        let came = self.watches().await;
        let _ = self.note("It looks for drift, and finds none", came);
        let what = "It changes units, and sees the change as drift first";
        if self.suite.then.is_some() {
            let came = self.changes().await;
            self.note(what, came)?;
        } else {
            self.skip(what, "`--then` names no changed version of the repository");
        }
        let came = self.misses().await;
        let _ = self.note("A unit that is gone is drift", came);
        let came = self.survives().await;
        self.note(
            "Killed during an apply, it comes back and finishes the work",
            came,
        )?;
        let keeps = self.spots().iter().any(|s| self.keeps(&s.driver));
        let what = "A run whose state the server did not take has failed";
        if keeps {
            let came = self.keeps_state().await;
            let _ = self.note(what, came);
        } else {
            self.skip(what, "its driver keeps no state");
        }
        let came = self.leaves_nothing(&all).await;
        let _ = self.note("Removed units leave nothing behind", came);
        let came = self.keeps_secrets();
        let _ = self.note("No secret is in its log", came);
        Ok(())
    }

    fn spots(&self) -> Vec<Spot> {
        self.levels.concat()
    }

    async fn event(&mut self, until: Instant, wanted: &str) -> Tried<Event> {
        loop {
            let look = until.min(Instant::now() + Duration::from_millis(250));
            match timeout_at(look, self.heard.recv()).await {
                Ok(Some(event)) => return Ok(event),
                Ok(None) => return Err("The test server is gone.".into()),
                Err(_) => {}
            }
            if let Some(how) = self.running.as_mut().and_then(|r| r.ended()) {
                return Err(format!(
                    "The program ended by itself ({how}), and did not {wanted}."
                ));
            }
            if Instant::now() >= until {
                return Err(format!(
                    "It did not {wanted} within {} seconds. `--timeout` gives it longer.",
                    self.suite.patience.as_secs()
                ));
            }
        }
    }

    /// What `pick` makes of the next message that it takes. All others are let
    /// go.
    async fn expect<T>(
        &mut self,
        wanted: &str,
        mut pick: impl FnMut(From) -> Option<T>,
    ) -> Tried<T> {
        let until = Instant::now() + self.suite.patience;
        loop {
            match self.event(until, wanted).await? {
                Event::Said(message) => {
                    if let Some(found) = pick(*message) {
                        return Ok(found);
                    }
                }
                Event::Registered(_) | Event::Gone => {
                    return Err(format!("It lost its session and did not {wanted}."));
                }
            }
        }
    }

    /// Waits for a session, and gives the plugin its targets.
    async fn session(&mut self) -> Tried {
        // A program may have to be built first.
        let until = Instant::now() + self.suite.patience * 2;
        self.hello = loop {
            if let Event::Registered(hello) = self.event(until, "connect and register").await? {
                break *hello;
            }
        };
        self.leases();
        Ok(())
    }

    fn start(&mut self) -> Tried {
        let started = self.program.start(&self.access);
        self.running = Some(started.map_err(|e| format!("It can't be started: {e}"))?);
        Ok(())
    }

    fn leases(&self) {
        let targets = self.levels.iter().flatten().map(|s| &s.target);
        for target in targets.collect::<BTreeSet<_>>() {
            self.server.tell(To::Lease(self.lease(target, None)));
        }
    }

    /// As the server gives one: with what is on the target.
    fn lease(&self, target: &str, every: Option<Duration>) -> v3::Lease {
        let spots = self.levels.iter().flatten();
        let first = spots.clone().find(|s| s.target == target);
        let units: Vec<&Spot> = self.there.iter().filter(|s| s.target == target).collect();
        let every = every.and_then(|every| every.try_into().ok());
        let mut work = self.work(target, false);
        if units.is_empty() {
            work.revision.clear();
        }
        v3::Lease {
            scope: first.map(|first| v3::Scope {
                units: Vec::new(),
                ..first.scope()
            }),
            work: Some(work),
            health_every: every,
            drift_every: every,
            units: units.iter().map(|s| s.unit.clone()).collect(),
            ..Default::default()
        }
    }

    /// The revision that the targets are on.
    fn current(&self) -> (String, Arc<Revision>) {
        let named = self.server.state().current.clone();
        let revision = match &self.suite.then {
            Some(then) if named == THEN => then.clone(),
            _ => self.suite.revision.clone(),
        };
        (named, revision)
    }

    fn on(&self, revision: &str) {
        self.server.state().current = revision.to_owned();
        self.leases();
    }

    fn work(&self, target: &str, remove: bool) -> v3::Work {
        let (named, revision) = self.current();
        let context = self.server.context(&revision, target);
        let labels = context.map(|c| c.host.labels).into_iter().flatten();
        v3::Work {
            revision: named,
            stable: true,
            target: Some(v3::Target {
                labels: labels.map(|(k, v)| (k, v.to_string())).collect(),
                fingerprint_key: format!("a key of {target}").into_bytes(),
                ..Default::default()
            }),
            remove,
            ..Default::default()
        }
    }

    async fn registers(&mut self) -> Tried {
        self.start()?;
        self.session().await?;
        let hello = &self.hello;
        if hello.name != self.access.name {
            return Err(format!(
                "It registers as `{}`, and not with the name in BUCKLE_NAME, so two of them could not run beside each other.",
                hello.name
            ));
        }
        let offered: BTreeSet<&str> = hello.drivers.iter().map(|d| d.name.as_str()).collect();
        let revision = &self.suite.revision;
        let mut spots = Vec::new();
        for (target, declared) in &revision.fleet.fleet.clusters {
            let ctx = self.server.context(revision, target);
            let (driver, Some(ctx)) = (declared.kind.to_string(), ctx) else {
                continue;
            };
            if !offered.contains(driver.as_str()) {
                continue;
            }
            for unit in buckle_core::engine::selected_workloads(revision, &ctx) {
                let spot = Spot {
                    driver: driver.clone(),
                    target: target.clone(),
                    unit: unit.config.path().to_string(),
                };
                spots.push((spot, unit.config.needs.clone()));
            }
        }
        if spots.is_empty() {
            return Err(format!(
                "It offers {}, and no unit of the repository is on a target with such a `driver`.",
                match offered.is_empty() {
                    true => "no driver".to_owned(),
                    false => offered.into_iter().collect::<Vec<_>>().join(", "),
                }
            ));
        }
        self.levels = levels(spots);
        self.leases();
        Ok(())
    }

    fn schemas(&self) -> Tried {
        let mut all = BTreeMap::new();
        for d in &self.hello.drivers {
            let said = Schemas {
                unit: d.unit_schema.clone(),
                target: d.target_schema.clone(),
                state: false,
            };
            said.check().map_err(|e| format!("{}: {e}", d.name))?;
            all.insert(d.name.clone(), said);
        }
        let known = schemas::Known {
            schemas: all,
            ..Default::default()
        };
        let revisions = self.suite.revisions();
        let problems = revisions.values().map(|r| schemas::validate(r, &known));
        match problems.flatten().collect::<Vec<_>>() {
            problems if problems.is_empty() => Ok(()),
            problems => Err(problems.join("\n")),
        }
    }

    async fn ready(&mut self) -> Tried {
        let mut left: BTreeSet<String> = self.spots().into_iter().map(|s| s.target).collect();
        let mut last = String::new();
        while !left.is_empty() {
            let wanted = format!(
                "answer the lease of {} with a Status that is OK{last}",
                left.iter().cloned().collect::<Vec<_>>().join(", ")
            );
            let (target, state, message) = self
                .expect(&wanted, |m| match m {
                    From::Status(s) if s.step.is_none() => {
                        let state = s.state();
                        Some((s.scope.unwrap_or_default().target, state, s.message))
                    }
                    _ => None,
                })
                .await?;
            match state {
                v3::State::Ok => _ = left.remove(&target),
                _ => last = format!(". It said {}: {message}", state.as_str_name()),
            }
        }
        Ok(())
    }

    async fn planned(&mut self, spot: &Spot, work: Option<v3::Work>) -> Tried<v3::Planned> {
        let drift = work.is_none();
        self.server.tell(To::Plan(v3::Plan {
            scope: Some(spot.scope()),
            work,
        }));
        let wanted = format!("plan {spot}");
        let planned = self
            .expect(&wanted, |m| match m {
                From::Planned(p) if spot.is(&p.scope) && p.drift == drift => Some(p),
                _ => None,
            })
            .await?;
        if !planned.error.is_empty() {
            return Err(format!("{spot} can't be planned: {}", planned.error));
        }
        Ok(planned)
    }

    async fn plan(&mut self, spot: &Spot, remove: bool) -> Tried<v3::Planned> {
        let work = self.work(&spot.target, remove);
        let planned = self.planned(spot, Some(work)).await?;
        let (asked, _) = self.current();
        if planned.revision != asked {
            return Err(format!(
                "The plan of {spot} is of the revision `{}`, and `{asked}` was asked for.",
                planned.revision
            ));
        }
        let mut seen = BTreeSet::new();
        for step in &planned.steps {
            if step.id.is_empty() || !seen.insert(&step.id) {
                return Err(format!(
                    "Steps of the plan of {spot} share the id `{}`.",
                    step.id
                ));
            }
            if step.kind() == v3::change::Kind::Unspecified {
                return Err(format!("The step {} of {spot} has no kind.", step.id));
            }
            if step.summary.is_empty() && step.diff.is_empty() {
                return Err(format!(
                    "The step {} of {spot} says nothing of what it does.",
                    step.id
                ));
            }
        }
        if !planned.steps.is_empty() && planned.digest.is_empty() {
            return Err(format!("The plan of {spot} has no digest."));
        }
        Ok(planned)
    }

    fn send(&mut self, spot: &Spot, digest: &str, remove: bool) -> String {
        self.runs += 1;
        let run = format!("run-{}", self.runs);
        self.send_as(spot, digest, remove, &run);
        run
    }

    fn send_as(&mut self, spot: &Spot, digest: &str, remove: bool, run: &str) {
        if !remove {
            self.there.insert(spot.clone());
        }
        self.server.tell(To::Apply(v3::Apply {
            scope: Some(spot.scope()),
            work: Some(self.work(&spot.target, remove)),
            digest: digest.to_owned(),
            run: run.to_owned(),
            ..Default::default()
        }));
    }

    fn lock(&self, spot: &Spot, run: &str) {
        let holds = (run.to_owned(), spot.unit.clone());
        self.server.state().holds = Some(holds);
    }

    fn acknowledge(&self, done: &v3::Finished) {
        let reports = vec![done.report];
        self.server.tell(To::Ack(v3::Ack { reports }));
    }

    async fn apply(
        &mut self,
        spot: &Spot,
        plan: &v3::Planned,
        remove: bool,
    ) -> Tried<v3::Finished> {
        let run = format!("run-{}", self.runs + 1);
        self.lock(spot, &run);
        self.send(spot, &plan.digest, remove);
        let wanted = format!("finish the run that applies {spot}");
        let came = self
            .expect(&wanted, |m| match m {
                From::Finished(f) if f.run == run => Some(Ok(f)),
                From::Planned(p) if p.run == run => Some(Err(p)),
                _ => None,
            })
            .await?;
        match came {
            Ok(done) => {
                self.acknowledge(&done);
                Ok(done)
            }
            Err(p) => Err(format!(
                "It refused to apply the plan of {spot} that it had just made: {}",
                match p.error.as_str() {
                    "" => format!("it now plans {}", summaries(&p)),
                    error => error.to_owned(),
                }
            )),
        }
    }

    /// Applies plans until there is nothing left to do.
    async fn converge(&mut self, spot: &Spot, remove: bool) -> Tried {
        let mut plan = self.plan(spot, remove).await?;
        for _ in 0..3 {
            if plan.steps.is_empty() {
                break;
            }
            let done = self.apply(spot, &plan, remove).await?;
            if !done.succeeded {
                return Err(format!("Applying {spot} failed: {}", done.error));
            }
            plan = self.settled(spot, remove).await?;
        }
        if !plan.steps.is_empty() {
            return Err(format!(
                "{spot} was applied three times, and its plan still has {}.",
                summaries(&plan)
            ));
        }
        if remove {
            self.there.remove(spot);
        }
        Ok(())
    }

    /// The plan once the system shows what was done to it, which may take it a
    /// moment.
    async fn settled(&mut self, spot: &Spot, remove: bool) -> Tried<v3::Planned> {
        let until = Instant::now() + self.suite.patience.min(SETTLES);
        loop {
            let plan = self.plan(spot, remove).await?;
            if plan.steps.is_empty() || Instant::now() >= until {
                return Ok(plan);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Last made, first removed.
    async fn remove_all(&mut self) -> Tried {
        for spot in self.spots().iter().rev() {
            self.converge(spot, true).await?;
        }
        Ok(())
    }

    async fn none_there(&mut self) -> Tried {
        let mut found = Vec::new();
        for spot in self.spots().iter().rev() {
            let plan = self.plan(spot, true).await?;
            if !plan.steps.is_empty() {
                found.push(format!("{spot}: {}", summaries(&plan)));
            }
        }
        match found.is_empty() {
            true => Ok(()),
            false if self.suite.remove_existing => self.remove_all().await,
            false => Err(format!(
                "These are there already, and nothing was changed:\n{}\nName a system that is not in use, or pass `--remove-existing` to have them removed.",
                found.join("\n")
            )),
        }
    }

    /// Removes what was made, also after something went wrong: by a plugin that
    /// starts anew, since this one may hang.
    async fn clean_up(&mut self) {
        if self.there.is_empty() {
            return;
        }
        {
            let mut state = self.server.state();
            (state.outdated, state.current) = (false, REVISION.into());
        }
        drop(self.running.take());
        if self.start().is_err() || self.session().await.is_err() {
            return;
        }
        for spot in self.spots().iter().rev() {
            if self.there.contains(spot) {
                let _ = self.converge(spot, true).await;
            }
        }
    }

    async fn plans(&mut self, spots: &[Spot]) -> Tried<Vec<v3::Planned>> {
        let mut plans = Vec::new();
        for spot in spots {
            let plan = self.plan(spot, false).await?;
            if plan.steps.is_empty() {
                return Err(format!(
                    "{spot} is not there, and its plan has nothing to do."
                ));
            }
            use v3::change::Kind;
            let changes = plan.steps.iter().filter(|s| {
                let kind = s.kind();
                matches!(kind, Kind::Update | Kind::Replace | Kind::Delete)
            });
            let changes: Vec<&str> = changes.map(|s| s.summary.as_str()).collect();
            if !changes.is_empty() && !self.suite.remove_existing {
                return Err(format!(
                    "{spot} would change what is there already, and nothing was: {}.\nName a system that is not in use, or pass `--remove-existing`, after which it is changed and removed.",
                    changes.join(", ")
                ));
            }
            let second = self.plan(spot, false).await?;
            if !same(&plan, &second) {
                return Err(format!(
                    "{spot} was planned twice in a row, and the plans differ: {} ({}), and then {} ({}).",
                    summaries(&plan),
                    plan.digest,
                    summaries(&second),
                    second.digest
                ));
            }
            plans.push(plan);
        }
        Ok(plans)
    }

    fn plans_differ(&self, plans: &[v3::Planned]) -> Tried {
        let mut seen: BTreeMap<&str, &Spot> = BTreeMap::new();
        for (spot, plan) in self.levels.iter().flatten().zip(plans) {
            if let Some(other) = seen.insert(&plan.digest, spot) {
                return Err(format!(
                    "The plans of {other} and {spot} have the same digest, so the approval of one would hold for the other. Take the unit and the target into it."
                ));
            }
        }
        Ok(())
    }

    async fn refuses(&mut self, plans: &[v3::Planned]) -> Tried {
        let spot = self.levels[0][0].clone();
        let run = format!("run-{}", self.runs + 1);
        self.lock(&spot, &run);
        self.send(&spot, WRONG, false);
        let wanted = format!("refuse to apply another plan to {spot}");
        let refused = self
            .expect(&wanted, |m| match m {
                From::Planned(p) if p.run == run => Some(Ok(p)),
                From::Finished(f) if f.run == run => Some(Err(f)),
                _ => None,
            })
            .await?;
        match refused {
            Err(done) => {
                self.acknowledge(&done);
                Err(format!(
                    "An Apply of {spot} with another digest than its plan's was not answered with Planned, but carried out."
                ))
            }
            Ok(p) if p.digest != plans[0].digest => Err(format!(
                "An Apply of {spot} was refused with the digest `{}`, and its plan has {}.",
                p.digest, plans[0].digest
            )),
            Ok(_) => match same(&self.plan(&spot, false).await?, &plans[0]) {
                true => Ok(()),
                false => Err(format!(
                    "An Apply of {spot} was refused, and yet something changed: its plan is another now."
                )),
            },
        }
    }

    /// All at once, as the server may ask for units without locks.
    async fn applies(&mut self, spots: &[Spot], plans: &[v3::Planned]) -> Tried<Vec<v3::Finished>> {
        let mut left = BTreeMap::new();
        let mut drivers = self.hello.drivers.iter();
        let locks = drivers.any(|d| d.traits.is_some_and(|t| t.state || t.lock));
        let mut all = Vec::new();
        for (spot, plan) in spots.iter().zip(plans) {
            let run = format!("run-{}", self.runs + 1);
            self.lock(spot, &run);
            self.send(spot, &plan.digest, false);
            left.insert(run, (spot.clone(), plan.clone()));
            // This server has one lock to give.
            if locks {
                self.carried_out(&mut left, &mut all).await?;
            }
        }
        self.carried_out(&mut left, &mut all).await?;
        Ok(all)
    }

    async fn carried_out(
        &mut self,
        left: &mut BTreeMap<String, (Spot, v3::Planned)>,
        all: &mut Vec<v3::Finished>,
    ) -> Tried {
        let mut changing: BTreeMap<String, String> = BTreeMap::new();
        let mut begun = BTreeSet::new();
        while !left.is_empty() {
            let units: Vec<String> = left.values().map(|(s, _)| s.to_string()).collect();
            let wanted = format!("finish the runs that apply {}", units.join(", "));
            let message = self.expect(&wanted, Some).await?;
            match message {
                From::Status(s) if s.step.is_some() => {
                    let scope = s.scope.unwrap_or_default();
                    let unit = scope.units.first().cloned().unwrap_or_default();
                    begun.insert(unit.clone());
                    let other = changing.insert(scope.target.clone(), unit.clone());
                    if let Some(other) = other.filter(|other| *other != unit) {
                        return Err(format!(
                            "{unit} was changed on {} while the run of {other} was not over.",
                            scope.target
                        ));
                    }
                }
                From::Planned(p) if left.contains_key(&p.run) => {
                    let spot = &left[&p.run].0;
                    return Err(format!(
                        "It refused to apply the plan of {spot} that it had made: {} {}",
                        p.error,
                        summaries(&p)
                    ));
                }
                From::Finished(f) => {
                    let Some((spot, plan)) = left.remove(&f.run) else {
                        continue;
                    };
                    changing.remove(&spot.target);
                    if !f.succeeded {
                        return Err(format!("Applying {spot} failed: {}", f.error));
                    }
                    if f.plan_digest != plan.digest || f.revision != self.current().0 {
                        return Err(format!(
                            "Finished names another revision or digest than the Apply of {spot}."
                        ));
                    }
                    if !begun.contains(&spot.unit) {
                        return Err(format!(
                            "{spot} was applied without a Status for any of its steps, so nobody could tell a run that has begun from one that has not."
                        ));
                    }
                    all.push(f);
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn repeats(&mut self, reports: &[v3::Finished]) -> Tried {
        if let Some(f) = reports.iter().find(|f| f.report == 0) {
            return Err(format!(
                "The report of {} has no number, so it can't be acknowledged.",
                f.run
            ));
        }
        self.server.hang_up();
        self.session().await?;
        for f in reports {
            if !self.hello.unreported_runs.contains(&f.run) {
                return Err(format!(
                    "After a lost connection, {} is not in `unreported_runs`: the server would start it again.",
                    f.run
                ));
            }
        }
        let mut left: BTreeMap<String, u64> =
            reports.iter().map(|f| (f.run.clone(), f.report)).collect();
        while !left.is_empty() {
            let runs: Vec<String> = left.keys().cloned().collect();
            let wanted = format!("repeat Finished of {}", runs.join(", "));
            let again = self
                .expect(&wanted, |m| match m {
                    From::Finished(f) => Some(f),
                    _ => None,
                })
                .await?;
            if left
                .remove(&again.run)
                .is_some_and(|number| number != again.report)
            {
                return Err(format!(
                    "The report of {} came again with another number: the server would take it for a second one.",
                    again.run
                ));
            }
            self.acknowledge(&again);
        }
        // What it is told is heard in order, so it has the Ack once it plans.
        let spot = self.levels[0][0].clone();
        self.plan(&spot, false).await?;
        self.server.hang_up();
        self.session().await?;
        let unreported = &self.hello.unreported_runs;
        match reports.iter().find(|f| unreported.contains(&f.run)) {
            None => Ok(()),
            Some(f) => Err(format!(
                "{} is still in `unreported_runs` after its report was acknowledged.",
                f.run
            )),
        }
    }

    /// Plans and applies the units that need others, whose plans go to `all`.
    async fn dependents(&mut self, all: &mut Vec<v3::Planned>) -> Tried {
        let levels = self.levels.clone();
        for spots in &levels[1..] {
            let plans = self.plans(spots).await?;
            for done in self.applies(spots, &plans).await? {
                self.acknowledge(&done);
            }
            all.extend(plans);
        }
        Ok(())
    }

    async fn nothing_left(&mut self) -> Tried {
        for spot in self.spots() {
            let plan = self.settled(&spot, false).await?;
            if !plan.steps.is_empty() {
                return Err(format!(
                    "{spot} was just applied, and its plan has {}.",
                    summaries(&plan)
                ));
            }
        }
        Ok(())
    }

    async fn checks(&mut self) -> Tried {
        for spot in self.spots() {
            // What was just made may take its time to work.
            let until = Instant::now() + self.suite.patience;
            while let Some(wrong) = self.check(&spot).await? {
                if Instant::now() >= until {
                    return Err(format!(
                        "{wrong}. It was asked again for {} seconds. `--timeout` gives it longer.",
                        self.suite.patience.as_secs()
                    ));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        Ok(())
    }

    /// The check that did not pass, if one did not.
    async fn check(&mut self, spot: &Spot) -> Tried<Option<String>> {
        {
            self.runs += 1;
            let run = format!("check-{}", self.runs);
            self.server.tell(To::Check(v3::Check {
                run: run.clone(),
                scope: Some(spot.scope()),
                work: Some(self.work(&spot.target, false)),
                occasion: v3::Occasion::Bake as i32,
                ..Default::default()
            }));
            let health = self
                .expect(
                    &format!("answer the Check of {spot} with Observed"),
                    |m| match m {
                        From::Observed(o) => o.health.filter(|h| h.run == run),
                        _ => None,
                    },
                )
                .await?;
            let bad = health.readings.iter().find(|r| r.required && !r.passed);
            Ok(bad.map(|r| format!("{spot}: {} did not pass: {}", r.check, r.reason)))
        }
    }

    /// What a look for drift finds, asked for until it is `something` or not: an
    /// answer to an earlier look may still be on its way, and a system may take
    /// its time.
    async fn drift(&mut self, spot: &Spot, something: bool) -> Tried<v3::Planned> {
        let until = Instant::now() + self.suite.patience.min(SETTLES);
        loop {
            self.server.state().as_current = true;
            let found = self.planned(spot, None).await;
            self.server.state().as_current = false;
            let found = found?;
            if found.steps.is_empty() != something || Instant::now() >= until {
                return Ok(found);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn watches(&mut self) -> Tried {
        for spot in self.spots() {
            let found = self.drift(&spot, false).await?;
            if !found.steps.is_empty() {
                return Err(format!(
                    "{spot} is as it was applied, and is said to have drifted: {}",
                    summaries(&found)
                ));
            }
        }
        let target = self.levels[0][0].target.clone();
        let often = self.lease(&target, Some(Duration::from_secs(1)));
        self.server.tell(To::Lease(often));
        let wanted = "look for drift by itself, as `drift_every` of its lease asks";
        let looked = self.expect(wanted, |m| match m {
            From::Planned(p) if p.drift => Some(()),
            _ => None,
        });
        let looked = looked.await;
        self.server.tell(To::Lease(self.lease(&target, None)));
        looked
    }

    fn has(&self, revision: &Arc<Revision>, spot: &Spot) -> bool {
        let Some(ctx) = self.server.context(revision, &spot.target) else {
            return false;
        };
        let units = buckle_core::engine::selected_workloads(revision, &ctx);
        units
            .iter()
            .any(|u| u.config.path().to_string() == spot.unit)
    }

    /// Moves the targets to the changed repository, and back.
    async fn changes(&mut self) -> Tried {
        self.on(THEN);
        let (_, then) = self.current();
        let mut changed = false;
        for spot in self.spots() {
            if !self.has(&then, &spot) {
                continue;
            }
            let plan = self.plan(&spot, false).await?;
            let found = self.drift(&spot, !plan.steps.is_empty()).await?;
            if found.steps.is_empty() != plan.steps.is_empty() {
                return Err(format!(
                    "The plan that changes {spot} has {}, and a look for drift from the same spec has {}.",
                    or_nothing(&plan),
                    or_nothing(&found)
                ));
            }
            changed |= !plan.steps.is_empty();
            self.converge(&spot, false).await?;
        }
        if !changed {
            return Err(
                "No unit's plan has anything to do for what `--then` has. Either it changes nothing that the plugin knows of, or the plugin misses the change."
                    .into(),
            );
        }
        self.on(REVISION);
        for spot in self.spots() {
            self.converge(&spot, false).await?;
        }
        Ok(())
    }

    /// As if somebody had removed the last unit by hand.
    async fn misses(&mut self) -> Tried {
        let spots = self.spots();
        let spot = &spots[spots.len() - 1];
        self.converge(spot, true).await?;
        let found = self.drift(spot, true).await?;
        self.converge(spot, false).await?;
        match found.steps.is_empty() {
            true => Err(format!(
                "{spot} was no longer there, and a look for drift found nothing."
            )),
            false => Ok(()),
        }
    }

    /// Every version of the state of `spot`, by number.
    fn states(&self, spot: &Spot) -> usize {
        let of = (spot.target.clone(), spot.unit.clone());
        self.server.state().states.get(&of).map_or(0, Vec::len)
    }

    async fn survives(&mut self) -> Tried {
        // The last, which no other needs, can be removed alone.
        let spots = self.spots();
        let spot = spots[spots.len() - 1].clone();
        self.converge(&spot, true).await?;
        let plan = self.plan(&spot, false).await?;
        let run = format!("run-{}", self.runs + 1);
        let before = self.states(&spot);
        self.lock(&spot, &run);
        self.send(&spot, &plan.digest, false);
        self.expect(&format!("begin to apply {spot}"), |m| match m {
            From::Status(s) if s.step.is_some() && spot.is(&s.scope) => Some(()),
            From::Finished(f) if f.run == run => Some(()),
            _ => None,
        })
        .await?;
        drop(self.running.take());
        self.start()?;
        self.session().await?;
        let came = |m| match m {
            From::Finished(f) if f.run == run => Some(Some(f)),
            From::Planned(p) if p.run == run => Some(None),
            _ => None,
        };
        let drivers = self.hello.drivers.iter();
        let locks = drivers
            .filter(|d| d.name == spot.driver)
            .any(|d| d.traits.is_some_and(|t| t.state || t.lock));
        if self.hello.unreported_runs.contains(&run) {
            let wanted = format!("say what came of {run}, which it has not reported");
            if let Some(done) = self.expect(&wanted, came).await? {
                self.acknowledge(&done);
            }
        } else if !locks {
            // The server starts it again. With a lock it is for somebody to look.
            self.send_as(&spot, &plan.digest, false, &run);
            let wanted = format!("answer the Apply of {run}, which the server sent again");
            if let Some(done) = self.expect(&wanted, came).await? {
                self.acknowledge(&done);
            }
        }
        // It may have made something and not lived to say so.
        // A driver may keep a state of some of its units only.
        let keeps = before > 0;
        let silent = keeps && self.states(&spot) == before;
        let lost = silent && same(&self.plan(&spot, false).await?, &plan);
        self.converge(&spot, false).await?;
        // Or it found it again, and the server still has no state to remove it by.
        if lost || keeps && self.states(&spot) == before {
            self.unsure.push(spot.to_string());
        }
        Ok(())
    }

    fn keeps(&self, driver: &str) -> bool {
        let mut drivers = self.hello.drivers.iter().filter(|d| d.name == driver);
        drivers.any(|d| d.traits.is_some_and(|t| t.state))
    }

    async fn keeps_state(&mut self) -> Tried {
        let spots = self.spots();
        let Some(at) = spots.iter().rposition(|s| self.states(s) > 0) else {
            return Err(
                "Its driver says that it keeps state, and no unit has one after it was applied."
                    .into(),
            );
        };
        let spot = spots[at].clone();
        // Those after it may need it.
        for spot in spots[at..].iter().rev() {
            self.converge(spot, true).await?;
        }
        let plan = self.plan(&spot, false).await?;
        {
            let mut state = self.server.state();
            (state.outdated, state.offered, state.refused) = (true, 0, None);
        }
        let done = self.apply(&spot, &plan, false).await;
        let offered = {
            let mut state = self.server.state();
            state.outdated = false;
            // As whoever looks would: what was made is in it, and has to go.
            if let Some(refused) = state.refused.take() {
                let of = (spot.target.clone(), spot.unit.clone());
                state.states.entry(of).or_default().push(refused);
            }
            state.offered
        };
        let done = done?;
        if offered == 0 {
            return Err(format!(
                "Its driver says that it keeps state, and offered none while it applied {spot}."
            ));
        }
        if done.succeeded {
            return Err(format!(
                "The server took no state while {spot} was applied, and the run is said to have succeeded: what it made would be lost."
            ));
        }
        for spot in &spots[at..] {
            self.converge(spot, false).await?;
        }
        Ok(())
    }

    async fn leaves_nothing(&mut self, plans: &[v3::Planned]) -> Tried {
        // From the changed repository where there is one: what that no longer
        // has is not removed with the units, so the change has to have done it.
        let spots = self.spots();
        let then = self.suite.then.clone();
        let then = then.filter(|then| spots.iter().all(|spot| self.has(then, spot)));
        if then.is_some() {
            self.on(THEN);
            for spot in &spots {
                self.converge(spot, false).await?;
            }
        }
        self.remove_all().await?;
        self.on(REVISION);
        // What needs others is compared with these there, as it was at first.
        let levels = match then.is_some() {
            true => self.levels.clone(),
            false => self.levels[..1].to_vec(),
        };
        let mut plans = plans.iter();
        for (i, level) in levels.iter().enumerate() {
            self.as_at_first(level, &mut plans, then.is_some()).await?;
            if i + 1 < levels.len() {
                for spot in level {
                    self.converge(spot, false).await?;
                }
            }
        }
        for spot in levels[..levels.len() - 1].concat().iter().rev() {
            self.converge(spot, true).await?;
        }
        Ok(())
    }

    /// Whether the removed `level` is planned as `plans` have it, from before
    /// it was there, and not as if something of it were left.
    async fn as_at_first(
        &mut self,
        level: &[Spot],
        plans: &mut std::slice::Iter<'_, v3::Planned>,
        changed: bool,
    ) -> Tried {
        for (spot, first) in level.iter().zip(plans) {
            let until = Instant::now() + self.suite.patience.min(SETTLES);
            let plan = loop {
                let plan = self.plan(spot, false).await?;
                if same(&plan, first) || Instant::now() >= until {
                    break plan;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            };
            if !same(&plan, first) {
                let changed = match changed {
                    true => "changed as `--then` has it and then ",
                    false => "",
                };
                return Err(format!(
                    "{spot} was {changed}removed, and its plan is not what it was before there was any: {}, and it was {}.",
                    summaries(&plan),
                    summaries(first)
                ));
            }
        }
        Ok(())
    }

    fn keeps_secrets(&self) -> Tried {
        let log = self.program.log();
        let revisions = self.suite.revisions();
        let names = revisions.values().flat_map(|r| r.fleet.secrets.keys());
        for name in names {
            let value = self.suite.secrets.get(name).cloned();
            let value = value.unwrap_or_else(|| made_up(name));
            if value.len() >= 6 && log.contains(&value) {
                return Err(format!("The value of the secret {name} is in its log."));
            }
        }
        Ok(())
    }
}
