//! A plugin that has nothing of Buckle's code in it, only the protocol: its
//! driver `notes` keeps one text for each unit, in memory. What an author would
//! write without an SDK.

use buckle_agent::config::AgentConfig;
use buckle_proto::v3::{
    self, change::Kind, from_plugin::Message as From, to_plugin::Message as To,
};
use prost::Message as _;
use rcgen::PublicKeyData as _;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Status};

type Client = v3::plugins_client::PluginsClient<Channel>;

/// The key that signs the identities of plugins under test.
static ISSUER: LazyLock<rcgen::KeyPair> = LazyLock::new(|| {
    rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a signing key")
});

/// `fleet.issuers.ci`, for the plugins of this process.
pub fn issuer() -> String {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let point = ISSUER.der_bytes();
    let (x, y) = point[1..].split_at(32);
    format!(
        "  issuers:\n    ci:\n      keys: {{ keys: [{{ kty: EC, crv: P-256, kid: ci, alg: ES256, use: sig, x: {}, y: {} }}] }}\n",
        b64.encode(x),
        b64.encode(y)
    )
}

/// A token that says that whoever has it is `subject` of the issuer `ci`.
pub fn identity(subject: &str) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some("ci".into());
    let now = chrono::Utc::now().timestamp();
    let claims = serde_json::json!({ "aud": "buckle", "iss": "ci", "sub": subject, "iat": now, "exp": now + 3600 });
    let key = jsonwebtoken::EncodingKey::from_ec_der(&ISSUER.serialize_der());
    jsonwebtoken::encode(&header, &claims, &key).expect("a signed token")
}

/// What the system that `notes` manages holds, and how the plugin behaves.
#[derive(Default)]
pub struct Notes {
    pub texts: Mutex<BTreeMap<String, String>>,
    /// Why every apply fails.
    pub fails: Mutex<Option<String>>,
    /// It ends in the middle of its next apply.
    pub dies: Mutex<bool>,
    pub traits: v3::Traits,
    pub unit_schema: String,
    /// The states that it found kept, oldest first.
    pub states: Mutex<Vec<String>>,
    /// What each unit had been applied with, as the server said it during every
    /// apply.
    pub before: Mutex<Vec<Option<String>>>,
    /// How often it was last told to look for drift, in seconds.
    pub drift_every: Mutex<Option<i64>>,
    /// The promise that it does not keep.
    pub breaks: Option<Breaks>,
    /// What came of runs, by id, until it is acknowledged.
    pub reports: Mutex<BTreeMap<String, v3::Finished>>,
    /// What changes took out of units and [`Breaks::LeavesDropped`] left.
    pub dropped: Mutex<BTreeMap<String, String>>,
    /// It reads its target's `spec` before it says that the target takes work,
    /// as the Go SDK does for a driver with `Ready`.
    pub looks_at_target: bool,
    /// What the server refused it, newest last.
    pub refusals: Mutex<Vec<String>>,
    /// Has it read its last target's `spec` once more, as it would at any time.
    pub look: tokio::sync::Notify,
    /// The drivers that it brings besides `notes`, which work as that does.
    pub also_drives: Vec<String>,
}

/// A mistake that the author of a plugin could make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Breaks {
    /// Every plan has another digest.
    PlansDiffer,
    /// A digest does not say of which unit it is.
    DigestsOfUnitsAreAlike,
    AppliesWhatever,
    /// It says once what came of a run.
    Forgets,
    LosesStateSilently,
    /// An apply does half of it, and says that it is done.
    LeavesHalf,
    NeverLooksForDrift,
    SeesNoDrift,
    /// What a change takes out of a unit stays, and is found by one that wants
    /// it again.
    LeavesDropped,
    /// What came of a run is said of the driver `paper`.
    NamesAnotherDriver,
}

#[derive(serde::Deserialize, Default)]
struct Spec {
    #[serde(default)]
    text: String,
}

/// One session of the plugin `name`, until the server or the plugin ends it.
pub struct Plugin {
    pub system: Arc<Notes>,
    task: tokio::task::JoinHandle<()>,
    endpoint: Endpoint,
    /// The token that it presents now: the one that it enrolled with, then
    /// the one that Buckle gave it.
    token: Arc<Mutex<String>>,
}

impl buckle_server::plugin_kit::Running for Plugin {}

impl Drop for Plugin {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Plugin {
    pub fn start(name: &str, server: SocketAddr, fingerprint: &str, system: Arc<Notes>) -> Self {
        let config: AgentConfig = serde_yaml::from_str(&format!(
            "server: https://{server}\ntls: {{ ca_fingerprint: \"{fingerprint}\" }}\n"
        ))
        .expect("the configuration parses");
        let endpoint = buckle_agent::transport::grpc::endpoint(&config).expect("an endpoint");
        Self::started(name, endpoint, "", system)
    }

    /// One that enrols with `token` (a join or the bootstrap token), as a
    /// plugin outside a cluster does, and presents the token that Buckle gives
    /// it from then on.
    pub fn enrolling(
        name: &str,
        server: SocketAddr,
        fingerprint: &str,
        token: &str,
        system: Arc<Notes>,
    ) -> Self {
        let config: AgentConfig = serde_yaml::from_str(&format!(
            "server: https://{server}\ntls: {{ ca_fingerprint: \"{fingerprint}\" }}\n"
        ))
        .expect("the configuration parses");
        let endpoint = buckle_agent::transport::grpc::endpoint(&config).expect("an endpoint");
        Self::started(name, endpoint, token, system)
    }

    /// What the server renders of `unit` (none for the target alone) on
    /// `target` for this plugin, asked as it is now.
    pub async fn rendered(
        &self,
        target: &str,
        unit: &str,
        revision: &str,
    ) -> Result<v3::RenderedUnit, Status> {
        let mut request = Request::new(v3::Ref {
            revision: revision.to_owned(),
            target: target.to_owned(),
            unit: unit.to_owned(),
            what: Some(v3::r#ref::What::Rendered(v3::Rendered {})),
        });
        let token = self.token.lock().expect("lock").clone();
        if !token.is_empty() {
            let token = token.parse().expect("a token");
            request.metadata_mut().insert("x-buckle-token", token);
        }
        let mut client = Client::new(self.endpoint.connect_lazy());
        let mut chunks = client.read(request).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = chunks.message().await? {
            data.extend(chunk.data);
        }
        v3::RenderedUnit::decode(data.as_slice()).map_err(|e| Status::internal(e.to_string()))
    }

    /// As `buckle plugin test` starts one.
    pub fn under_test(access: &buckle_server::plugin_kit::Access, system: Arc<Notes>) -> Self {
        let endpoint = Endpoint::new(access.server.clone()).expect("an address");
        Self::started(&access.name, endpoint, &access.token, system)
    }

    fn started(name: &str, endpoint: Endpoint, token: &str, system: Arc<Notes>) -> Self {
        // One with an identity is given a token for each session alone.
        let enrols = !token.is_empty();
        let token = Arc::new(Mutex::new(token.to_owned()));
        let (name, kept, held) = (name.to_owned(), token.clone(), system.clone());
        let connecting = endpoint.clone();
        let task = tokio::spawn(async move {
            loop {
                let session = Session {
                    name: name.clone(),
                    client: Client::new(connecting.connect_lazy()),
                    system: held.clone(),
                    token: match enrols {
                        true => kept.lock().expect("lock").clone(),
                        false => String::new(),
                    },
                    kept: kept.clone(),
                    target: String::new(),
                    drift: None,
                };
                if let Err(status) = session.run().await {
                    tracing::info!(%status, "the plugin's session ended");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        Self {
            system,
            task,
            endpoint,
            token,
        }
    }
}

struct Session {
    name: String,
    client: Client,
    system: Arc<Notes>,
    token: String,
    /// Where the token goes for the sessions after this one.
    kept: Arc<Mutex<String>>,
    target: String,
    /// The units to look for drift in, and how often.
    drift: Option<(Duration, v3::Scope)>,
}

/// What is to be, and what differs.
struct Desired {
    revision: String,
    unit: String,
    text: Option<String>,
    steps: Vec<v3::Change>,
    digest: String,
}

impl Session {
    async fn run(mut self) -> Result<(), Status> {
        let (say, said) = mpsc::unbounded_channel();
        let tell = |message: From| {
            tracing::debug!(?message, "said");
            let _ = say.send(v3::FromPlugin {
                message: Some(message),
            });
        };
        tell(From::Register(v3::Register {
            name: self.name.clone(),
            version: "1.0.0".into(),
            token: self.token.clone(),
            identity: match self.token.is_empty() {
                true => identity(&self.name),
                false => String::new(),
            },
            unreported_runs: self.reports().keys().cloned().collect(),
            drivers: std::iter::once("notes")
                .chain(self.system.also_drives.iter().map(String::as_str))
                .map(|name| v3::Driver {
                    name: name.into(),
                    version: "1.0.0".into(),
                    traits: Some(self.system.traits),
                    unit_schema: self.system.unit_schema.clone(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }));
        let mut heard = self
            .client
            .connect(UnboundedReceiverStream::new(said))
            .await?
            .into_inner();
        loop {
            let system = self.system.clone();
            let every = self.drift.as_ref().map(|(every, _)| *every);
            let next = async {
                match every {
                    Some(every) => tokio::time::timeout(every, heard.message()).await.ok(),
                    None => Some(heard.message().await),
                }
            };
            let message = tokio::select! {
                _ = system.look.notified(), if !self.target.is_empty() => {
                    let what = v3::r#ref::What::Rendered(v3::Rendered {});
                    let _ = self.read(what, "", "").await;
                    continue;
                }
                message = next => message,
            };
            let message = match (message, self.drift.clone()) {
                (Some(message), _) => message?,
                (None, Some((_, scope))) => {
                    let planned = self.plan(&scope, None).await;
                    tell(From::Planned(said_of(scope, planned, true, String::new())));
                    continue;
                }
                (None, None) => unreachable!("only a wait for drift runs out"),
            };
            let Some(message) = message else { break };
            tracing::debug!(?message, "heard");
            match message.message {
                Some(To::Welcome(w)) => {
                    if !w.token.is_empty() {
                        self.token = w.token;
                        *self.kept.lock().expect("lock") = self.token.clone();
                    }
                    for done in self.reports().values() {
                        tell(From::Finished(done.clone()));
                    }
                }
                Some(To::Ack(ack)) => {
                    let mut reports = self.reports();
                    reports.retain(|_, done| !ack.reports.contains(&done.report));
                }
                Some(To::Lease(lease)) if !lease.ended => {
                    let scope = lease.scope.clone().unwrap_or_default();
                    self.target = scope.target.clone();
                    *self.system.drift_every.lock().expect("lock") =
                        lease.drift_every.map(|every| every.seconds);
                    let every = lease.drift_every.and_then(|d| d.try_into().ok());
                    let looks = self.system.breaks != Some(Breaks::NeverLooksForDrift);
                    self.drift = every.filter(|_| looks).map(|every| {
                        let units = lease.units.first().cloned().into_iter().collect();
                        (every, v3::Scope { units, ..scope })
                    });
                    let (state, message) = match self.system.looks_at_target {
                        true => {
                            let what = v3::r#ref::What::Rendered(v3::Rendered {});
                            match self.read(what, "", "").await {
                                Ok(_) => (v3::State::Ok, String::new()),
                                Err(status) => (v3::State::Unknown, status.message().to_owned()),
                            }
                        }
                        false => (v3::State::Ok, String::new()),
                    };
                    tell(From::Status(v3::Status {
                        scope: lease.scope,
                        state: state as i32,
                        message,
                        ..Default::default()
                    }));
                }
                Some(To::Plan(plan)) => {
                    let scope = plan.scope.unwrap_or_default();
                    let drift = plan.work.is_none();
                    let mut planned = self.plan(&scope, plan.work).await;
                    if let Ok(planned) = &mut planned
                        && drift
                        && self.system.breaks == Some(Breaks::SeesNoDrift)
                    {
                        planned.steps.clear();
                    }
                    tell(From::Planned(said_of(scope, planned, drift, String::new())));
                }
                Some(To::Apply(apply)) => {
                    let scope = apply.scope.clone().unwrap_or_default();
                    match self.plan(&scope, apply.work.clone()).await {
                        Ok(d)
                            if d.digest == apply.digest
                                || apply.back.is_some()
                                || self.system.breaks == Some(Breaks::AppliesWhatever) =>
                        {
                            let mut done = self.apply(&scope, &apply, d, &tell).await?;
                            done.report = chrono::Utc::now().timestamp_micros() as u64;
                            if self.system.breaks != Some(Breaks::Forgets) {
                                self.reports().insert(done.run.clone(), done.clone());
                            }
                            tell(From::Finished(done));
                        }
                        planned => {
                            tell(From::Planned(said_of(scope, planned, false, apply.run)));
                        }
                    }
                }
                Some(To::Check(check)) => {
                    let scope = check.scope.clone().unwrap_or_default();
                    let baseline = check.occasion() == v3::Occasion::Baseline;
                    let there = |unit: &String| {
                        let texts = self.system.texts.lock().expect("lock");
                        texts.contains_key(unit)
                    };
                    let asked = scope.units.iter().filter(|u| !baseline || there(u));
                    let readings = asked.map(|unit| v3::Reading {
                        unit: unit.clone(),
                        check: "there".into(),
                        kind: "notes".into(),
                        required: true,
                        passed: there(unit),
                        reason: "looked".into(),
                        ..Default::default()
                    });
                    tell(From::Observed(v3::Observed {
                        revision: check.work.unwrap_or_default().revision,
                        health: Some(v3::Health {
                            run: check.run,
                            occasion: check.occasion,
                            readings: readings.collect(),
                            origin: None,
                        }),
                        scope: Some(scope),
                        ..Default::default()
                    }));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn reports(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, v3::Finished>> {
        self.system.reports.lock().expect("lock")
    }

    fn with_token<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        let token = self.token.parse().expect("a token");
        request.metadata_mut().insert("x-buckle-token", token);
        request
    }

    async fn read(
        &mut self,
        what: v3::r#ref::What,
        unit: &str,
        revision: &str,
    ) -> Result<(Vec<u8>, u64), Status> {
        let request = self.with_token(v3::Ref {
            revision: revision.to_owned(),
            target: self.target.clone(),
            unit: unit.to_owned(),
            what: Some(what),
        });
        let read = async {
            let mut chunks = self.client.read(request).await?.into_inner();
            let (mut data, mut version) = (Vec::new(), 0);
            while let Some(chunk) = chunks.message().await? {
                data.extend(chunk.data);
                version = version.max(chunk.version);
            }
            Ok((data, version))
        };
        let read: Result<_, Status> = read.await;
        if let Err(status) = &read {
            let mut refusals = self.system.refusals.lock().expect("lock");
            refusals.push(status.message().to_owned());
        }
        read
    }

    async fn plan(&mut self, scope: &v3::Scope, work: Option<v3::Work>) -> Result<Desired, Status> {
        let work = work.unwrap_or_default();
        let unit = scope.units.first().cloned().unwrap_or_default();
        self.target = scope.target.clone();
        let what = v3::r#ref::What::Rendered(v3::Rendered {});
        let (data, _) = self.read(what, &unit, &work.revision).await?;
        let given = v3::RenderedUnit::decode(data.as_slice())
            .map_err(|e| Status::internal(e.to_string()))?;
        let spec: Spec = serde_json::from_str(&given.spec).unwrap_or_default();
        let mut text = spec.text;
        for file in given.files {
            text.push_str(&String::from_utf8_lossy(&file.data));
        }
        let text = (!work.remove).then_some(text);
        let there = self.system.texts.lock().expect("lock").get(&unit).cloned();
        let kind = match (&there, &text) {
            (a, b) if a == b => None,
            (None, _) => Some(Kind::Create),
            (_, None) => Some(Kind::Delete),
            _ => Some(Kind::Update),
        };
        let lines = |sign: char, text: &Option<String>| {
            let lines = text.iter().flat_map(|t| t.lines());
            lines.map(|l| format!("{sign}{l}\n")).collect::<String>()
        };
        let steps: Vec<_> = kind
            .map(|kind| v3::Change {
                id: "note[text]".into(),
                kind: kind as i32,
                summary: format!("{kind:?} the note"),
                diff: lines('-', &there) + &lines('+', &text),
            })
            .into_iter()
            .collect();
        let says = match self.system.breaks {
            Some(Breaks::PlansDiffer) => format!("{unit} {:?}", std::time::Instant::now()),
            Some(Breaks::DigestsOfUnitsAreAlike) => format!("{} steps", steps.len()),
            _ => {
                let dropped = self.system.dropped.lock().expect("lock");
                let found = text.is_some() && dropped.get(&unit) == text.as_ref();
                format!("{unit} {steps:?} {found}")
            }
        };
        Ok(Desired {
            digest: buckle_core::Digest::of(says.as_bytes()).to_string(),
            revision: work.revision,
            unit,
            text,
            steps,
        })
    }

    async fn apply(
        &mut self,
        scope: &v3::Scope,
        apply: &v3::Apply,
        desired: Desired,
        tell: &impl Fn(From),
    ) -> Result<v3::Finished, Status> {
        let what = v3::r#ref::What::Rendered(v3::Rendered {});
        let before = self.read(what, &desired.unit, "").await.ok();
        let before = before.map(|(data, _)| {
            let given = v3::RenderedUnit::decode(data.as_slice()).unwrap_or_default();
            serde_json::from_str::<Spec>(&given.spec)
                .unwrap_or_default()
                .text
        });
        self.system.before.lock().expect("lock").push(before);
        for step in &desired.steps {
            tell(From::Status(v3::Status {
                scope: Some(scope.clone()),
                step: Some(v3::Step {
                    revision: desired.revision.clone(),
                    plan_digest: desired.digest.clone(),
                    id: step.id.clone(),
                    state: "running".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }));
        }
        if std::mem::take(&mut *self.system.dies.lock().expect("lock")) {
            tokio::time::sleep(Duration::from_millis(300)).await;
            return Err(Status::aborted("the plugin died"));
        }
        let mut error = self.system.fails.lock().expect("lock").clone();
        if error.is_none() {
            let mut texts = self.system.texts.lock().expect("lock");
            match &desired.text {
                Some(text) => {
                    let half = self.system.breaks == Some(Breaks::LeavesHalf);
                    let text = match half {
                        true => text.chars().take(text.chars().count() / 2).collect(),
                        false => text.clone(),
                    };
                    let was = texts.insert(desired.unit.clone(), text);
                    let was = was.filter(|was| was != desired.text.as_ref().unwrap_or(was));
                    if let Some(was) = &was
                        && self.system.breaks == Some(Breaks::LeavesDropped)
                    {
                        let mut dropped = self.system.dropped.lock().expect("lock");
                        dropped.insert(desired.unit.clone(), was.clone());
                    }
                    was
                }
                None => texts.remove(&desired.unit),
            };
        }
        if self.system.traits.state && error.is_none() {
            let kept = self.keep(&desired, &apply.run).await;
            if self.system.breaks != Some(Breaks::LosesStateSilently) {
                error = kept.err().map(|status| status.message().to_owned());
            }
        }
        let mut scope = scope.clone();
        if self.system.breaks == Some(Breaks::NamesAnotherDriver) {
            scope.driver = "paper".into();
        }
        Ok(v3::Finished {
            scope: Some(scope),
            run: apply.run.clone(),
            revision: desired.revision,
            plan_digest: desired.digest,
            succeeded: error.is_none(),
            error: error.unwrap_or_default(),
            ..Default::default()
        })
    }

    /// Keeps the unit's text as its state.
    async fn keep(&mut self, desired: &Desired, run: &str) -> Result<(), Status> {
        let newest = v3::r#ref::What::State(v3::Newest {});
        let (before, version) = self.read(newest, &desired.unit, &desired.revision).await?;
        if version > 0 {
            let before = String::from_utf8_lossy(&before).into_owned();
            self.system.states.lock().expect("lock").push(before);
        }
        let data = desired.text.clone().unwrap_or_default().into_bytes();
        let part = v3::Part {
            run: run.to_owned(),
            target: self.target.clone(),
            unit: desired.unit.clone(),
            what: Some(v3::part::What::State(v3::Version {
                replaces: version,
                digest: buckle_core::Digest::of(&data).to_string(),
                data,
                encrypted: false,
            })),
        };
        let parts = self.with_token(tokio_stream::iter([part]));
        self.client.write(parts).await?;
        Ok(())
    }
}

fn said_of(
    scope: v3::Scope,
    planned: Result<Desired, Status>,
    drift: bool,
    run: String,
) -> v3::Planned {
    let planned = match planned {
        Ok(d) => v3::Planned {
            revision: d.revision,
            digest: d.digest,
            steps: d.steps,
            ..Default::default()
        },
        Err(status) => v3::Planned {
            error: status.message().to_owned(),
            ..Default::default()
        },
    };
    v3::Planned {
        scope: Some(scope),
        drift,
        run,
        ..planned
    }
}
