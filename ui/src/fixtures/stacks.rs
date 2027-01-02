//! The demo's Terraform stacks: `dns`, whose plan in the rollout in progress
//! waits for approval, and the sites that read from it: in sync, drifted
//! and not taken over yet. With `?demo&stack=locked`, the host that applied
//! `dns` is gone.

use buckle_api::{
    ClusterInfo, DiffKind, DriftItem, HealthResultDto, HealthSummary, HostDetail,
    HostRolloutState as S, HostSummary, ModuleView, PlanView, RolloutDetail, RolloutHost,
    RunnerHost, StackDetail, StackInfo, StackList, StackLock, StackOutputView, StackRemoval,
    StackRollout, StackRunner, StackState, StackStateRef, StackSummary, State, Status, StepView,
    TargetKind,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use super::data::{self, NEW_REV, OLD_REV, STABLE_REV};
use crate::logic::units::{self, stack_target};

pub const PLAN_DNS: &str = "9d41b7e2c5f8a0b3d6e9f1c4a7b0d3e6f9a2c5b8d1e4f7a0b3c6d9e2f5a8b1c4";

/// The host that runs them all.
pub const RUNNER: &str = "pi-1";
const SELECTOR: &str = "plugin.host in [\"pi-1\", \"nas-1\"]";

/// A resource's type and address, what happens to it, and its diff (or for
/// a create, what it makes).
type Planned = (
    &'static str,
    &'static str,
    DiffKind,
    &'static str,
    Option<&'static str>,
);

const DNS_PLAN: [Planned; 5] = [
    (
        "cloudflare_workers_script",
        "module.cdn.cloudflare_workers_script.cdn",
        DiffKind::Replace,
        "replace: script_name cannot be changed in place",
        Some(
            "--- current\n+++ planned\n@@ -1,4 +1,4 @@\n compatibility_date = \"2024-11-01\"\n-etag = \"9f1c40d2\"\n+etag = (known after apply)\n main_module = \"worker.js\"\n-script_name = \"cdn-example\"\n+script_name = \"cdn\"\n",
        ),
    ),
    (
        "cloudflare_workers_custom_domain",
        "module.cdn.cloudflare_workers_custom_domain.cdn",
        DiffKind::Update,
        "update service",
        Some(
            "--- current\n+++ planned\n@@ -1,3 +1,3 @@\n hostname = \"cdn.example.com\"\n-service = \"cdn-example\"\n+service = \"cdn\"\n zone_id = \"41d0b2c7e2\"\n",
        ),
    ),
    (
        "cloudflare_dns_record",
        "module.mail.cloudflare_dns_record.dmarc",
        DiffKind::Create,
        "create",
        Some(
            "content = \"v=DMARC1; p=reject\"\nname    = \"_dmarc.example.com\"\ntype    = \"TXT\"",
        ),
    ),
    (
        "cloudflare_dns_record",
        "module.mail.cloudflare_dns_record.tracking",
        DiffKind::Delete,
        "delete: the .tf files no longer declare it",
        None,
    ),
    (
        "output",
        "cdn_url",
        DiffKind::Create,
        "publish",
        Some("cdn_url = (known after apply)"),
    ),
];

/// What the rollout in progress does to `dns`.
pub fn dns_plan() -> PlanView {
    let steps = DNS_PLAN
        .iter()
        .map(|(kind, key, diff, summary, shows)| StepView {
            unified: shows.filter(|_| *diff != DiffKind::Create).map(Into::into),
            preview: shows.filter(|_| *diff == DiffKind::Create).map(Into::into),
            destructive: matches!(diff, DiffKind::Delete | DiffKind::Replace),
            ..data::step("dns", kind, key, Some((*diff, summary)))
        })
        .collect();
    PlanView {
        revision: NEW_REV.into(),
        host: stack_target("dns"),
        digest: PLAN_DNS.into(),
        modules: vec![ModuleView {
            module: "dns".into(),
            needs: vec![],
            steps,
            handlers: vec![],
            deferred: false,
        }],
        ..PlanView::default()
    }
}

/// `dns` in a phase of the rollout in progress.
pub fn dns_row(mut entry: RolloutHost) -> RolloutHost {
    entry.unit = Some(path_of(&entry.host));
    entry.kind = TargetKind::Stack;
    entry.state = S::Planned;
    entry.plan_digest = Some(PLAN_DNS.into());
    entry.plan_changes = Some(DNS_PLAN.len() as u32);
    entry.plan_removals = Some(0);
    entry.executor = Some(RUNNER.into());
    entry
}

/// The path of the unit that a target id of the form `stack:NAME` is for.
fn path_of(target: &str) -> String {
    format!("terraform/{}", units::stack_name(target))
}

fn addresses(of: &[(&str, &[&str])]) -> Vec<String> {
    of.iter()
        .flat_map(|(at, names)| names.iter().map(move |n| format!("{at}{n}")))
        .collect()
}

fn dns_addresses() -> Vec<String> {
    addresses(&[
        (
            "module.cdn.",
            &[
                "cloudflare_workers_custom_domain.cdn",
                "cloudflare_workers_script.cdn",
            ],
        ),
        (
            "module.github.cloudflare_dns_record.",
            &["pages", "verification"],
        ),
        (
            "module.mail.cloudflare_dns_record.",
            &[
                "dkim[\"s1\"]",
                "dkim[\"s2\"]",
                "mx[\"in1.mail.example.net\"]",
                "mx[\"in2.mail.example.net\"]",
                "spf",
                "tracking",
            ],
        ),
        (
            "module.zones.cloudflare_zone.zones",
            &["[\"example.com\"]", "[\"example.dev\"]"],
        ),
    ])
}

fn site_addresses() -> Vec<String> {
    addresses(&[(
        "",
        &[
            "cloudflare_dns_record.root",
            "cloudflare_dns_record.www",
            "cloudflare_pages_domain.site",
            "cloudflare_pages_project.site",
        ],
    )])
}

struct Site {
    name: &'static str,
    description: &'static str,
    /// When it last applied; `None` before it has a state.
    applied: Option<Duration>,
    drift: Vec<DriftItem>,
}

/// What `GET /stacks` lists.
pub fn stacks(now: DateTime<Utc>) -> Vec<StackDetail> {
    let sites = [
        Site {
            name: "git-tool-site",
            description: "The site and redirects of git-tool.",
            applied: Some(Duration::days(21)),
            drift: vec![],
        },
        Site {
            name: "grey-site",
            description: "The site of grey.",
            applied: Some(Duration::days(9)),
            drift: vec![],
        },
        Site {
            name: "roadmap-site",
            description: "The roadmap's site.",
            applied: Some(Duration::days(21)),
            drift: vec![DriftItem {
                module: "roadmap-site".into(),
                kind: "cloudflare_dns_record".into(),
                key: "cloudflare_dns_record.www".into(),
                summary: "update proxied, ttl".into(),
                unified: Some(
                    "--- applied\n+++ current\n@@ -1,4 +1,4 @@\n name = \"www.roadmap.example.com\"\n-proxied = true\n+proxied = false\n-ttl = 1\n+ttl = 300\n type = \"CNAME\"\n"
                        .into(),
                ),
                detected_at: Some(now - Duration::hours(6)),
            }],
        },
        Site {
            name: "schemas-site",
            description: "Published JSON schemas.",
            applied: None,
            drift: vec![],
        },
    ];
    [dns(now), backups(now)]
        .into_iter()
        .chain(sites.into_iter().map(|s| site(s, now)))
        .collect()
}

fn info(description: &str) -> StackInfo {
    StackInfo {
        description: description.into(),
        runner: "home".into(),
        runner_hosts: SELECTOR.into(),
        removal: StackRemoval::Keep,
        drift_seconds: 24 * 3600,
    }
}

fn summary(name: &str, description: &str, serial: u64, applied: DateTime<Utc>) -> StackSummary {
    StackSummary {
        listed: None,
        standing: Default::default(),
        name: name.into(),
        info: info(description),
        declared: true,
        health: HealthSummary::Unknown,
        health_at: None,
        drift: vec![],
        drift_at: Some(Utc::now() - Duration::hours(6)),
        applied_revision: Some(STABLE_REV.into()),
        applied_at: Some(applied),
        state: Some(StackStateRef {
            generation: 1,
            serial,
        }),
        resources: None,
        lock: None,
        host: Some(RUNNER.into()),
        waiting: None,
        rollout: None,
        notes: String::new(),
    }
}

fn detail(summary: StackSummary, addresses: Vec<String>, states: Vec<StackState>) -> StackDetail {
    StackDetail {
        summary: StackSummary {
            resources: summary.state.map(|_| addresses.len() as u32),
            ..summary
        },
        outputs: vec![],
        needs: vec![],
        needed_by: vec![],
        addresses,
        states,
        store: Some("the bucket buckle-state".into()),
    }
}

fn dns(now: DateTime<Utc>) -> StackDetail {
    let state =
        |serial: u64, days: i64, operation: &str, revision: &str, resources: u32| StackState {
            state: StackStateRef {
                generation: 1,
                serial,
            },
            at: now - Duration::days(days),
            operation: operation.into(),
            host: RUNNER.into(),
            revision: revision.into(),
            resources: Some(resources),
        };
    let output =
        |name: &str, value: Option<Value>, fingerprint: Option<&str>, readers| StackOutputView {
            name: name.into(),
            value,
            fingerprint: fingerprint.map(Into::into),
            readers,
        };
    let sites = ["git-tool-site", "grey-site", "roadmap-site", "schemas-site"]
        .map(|s| format!("terraform/{s}"));
    let mut s = summary(
        "dns",
        "Zones, mail and the CDN.",
        87,
        now - Duration::days(3),
    );
    s.health = HealthSummary::Healthy;
    s.health_at = Some(now - Duration::hours(6));
    let atuin = "nomad/atuin".to_owned();
    let mut d = detail(
        s,
        dns_addresses(),
        vec![
            state(87, 3, "apply", STABLE_REV, 12),
            state(86, 9, "apply", OLD_REV, 11),
            state(85, 12, "import", OLD_REV, 11),
        ],
    );
    d.outputs = vec![
        output("cdn_url", None, None, vec![atuin.clone()]),
        output("upload_token", None, Some("41c7"), vec![]),
        output(
            "zone_ids",
            Some(json!({"example.com": "41d0b2c7e2", "example.dev": "9b3f5508aa"})),
            None,
            sites.to_vec(),
        ),
    ];
    d.needed_by = sites.into_iter().chain([atuin]).collect();
    if super::flag("stack").as_deref() == Some("locked") {
        d.summary.lock = Some(StackLock {
            host: RUNNER.into(),
            operation: "apply".into(),
            since: now - Duration::hours(2),
            finished: false,
            online: false,
            unsure: false,
        });
        d.summary.host = None;
        d.summary.waiting = Some(format!("{RUNNER} holds its lock and is offline"));
    }
    d
}

/// Reads nothing that changes: the rollout in progress has no plan of it.
fn backups(now: DateTime<Utc>) -> StackDetail {
    let s = summary(
        "backups",
        "The buckets backups go to.",
        6,
        now - Duration::days(40),
    );
    detail(
        s,
        addresses(&[("", &["b2_bucket.rustic", "b2_application_key.rustic"])]),
        vec![],
    )
}

/// A stack in a phase of the rollout in progress that has nothing to plan.
pub fn settled_row(mut entry: RolloutHost) -> RolloutHost {
    entry.unit = Some(path_of(&entry.host));
    entry.kind = TargetKind::Stack;
    entry.plan_digest = None;
    entry.plan_changes = Some(0);
    entry.plan_removals = Some(0);
    entry
}

fn site(site: Site, now: DateTime<Utc>) -> StackDetail {
    let needs = vec!["terraform/dns".to_owned()];
    let Some(age) = site.applied else {
        let mut s = summary(site.name, site.description, 0, now);
        s.applied_revision = None;
        s.applied_at = None;
        s.drift_at = None;
        s.state = None;
        s.host = None;
        return StackDetail {
            needs,
            ..detail(s, vec![], vec![])
        };
    };
    let at = now - age;
    let mut s = summary(site.name, site.description, 14, at);
    s.drift = site.drift;
    let state = StackState {
        state: StackStateRef {
            generation: 1,
            serial: 14,
        },
        at,
        operation: "apply".into(),
        host: RUNNER.into(),
        revision: STABLE_REV.into(),
        resources: Some(4),
    };
    StackDetail {
        needs,
        ..detail(s, site_addresses(), vec![state])
    }
}

pub fn list(stacks: &[StackDetail]) -> StackList {
    let host = |id: &str, opentofu: Option<&str>, problem: Option<&str>| RunnerHost {
        id: id.into(),
        opentofu: opentofu.map(Into::into),
        problem: problem.map(Into::into),
    };
    StackList {
        stacks: stacks.iter().map(|d| d.summary.clone()).collect(),
        // An empty demo declares no target either.
        runners: (!stacks.is_empty())
            .then(|| StackRunner {
                standing: Status::new(State::Ok, format!("Served by {RUNNER}")),
                counts: super::store::counts(stacks.iter().map(|d| &d.summary.standing)),
                name: "home".into(),
                description: String::new(),
                selector: SELECTOR.into(),
                parallel: 2,
                applying: vec![],
                hosts: vec![
                    host("nas-1", None, Some("has no OpenTofu")),
                    host(RUNNER, Some("1.13.2"), None),
                ],
            })
            .into_iter()
            .collect(),
    }
}

/// `stack` with its part in the rollout in progress, as the server joins it.
pub fn in_rollout(mut stack: StackDetail, active: Option<&RolloutDetail>) -> StackDetail {
    let target = stack_target(&stack.summary.name);
    stack.summary.rollout = active.and_then(|r| {
        let entry = r
            .phases
            .iter()
            .flat_map(|p| &p.hosts)
            .find(|h| h.host == target)?;
        Some(StackRollout {
            id: r.summary.id.clone(),
            name: r.summary.name.clone(),
            revision: r.summary.revision.clone(),
            phase: entry.phase.clone(),
            entry: entry.clone(),
        })
    });
    stack
}

/// The record of a stack among the targets: its checks and its runs.
pub fn record(stack: &StackDetail, like: &HostSummary, now: DateTime<Utc>) -> HostDetail {
    let s = &stack.summary;
    let summary = HostSummary {
        id: stack_target(&s.name),
        kind: TargetKind::Stack,
        no_machine: false,
        cluster: None::<ClusterInfo>,
        applied_revision: s.applied_revision.clone(),
        health: s.health,
        health_at: s.health_at,
        drifted: !s.drift.is_empty(),
        drift_at: s.drift_at,
        notes: s.notes.clone(),
        cluster_status: None,
        failing: Vec::new(),
        failed: Vec::new(),
        ..like.clone()
    };
    let checks: Vec<HealthResultDto> = (s.health != HealthSummary::Unknown)
        .then(|| HealthResultDto {
            scope: "drift".into(),
            module: s.name.clone(),
            check: "resolves".into(),
            kind: "http".into(),
            required: true,
            status: "pass".into(),
            reason: None,
            at: s.health_at.unwrap_or(now),
            rollout_id: None,
        })
        .into_iter()
        .collect();
    data::stack_record(summary, checks, s.drift.clone(), now)
}
