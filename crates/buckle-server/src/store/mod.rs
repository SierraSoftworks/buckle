//! Persistence: one SQLite database, written by one connection and read by
//! as many as ask at once.
//!
//! Writes go through [`Store::call`], which runs a closure against the
//! writing connection on tokio's blocking pool so the async runtime never
//! waits on disk; a [`Store::transaction`] wraps several repository calls
//! atomically. What only reads goes through [`Store::read`], which waits for
//! no writer and holds none up. The closures receive a [`Db`] from which the
//! per-aggregate repositories ([`Db::hosts`], [`Db::revisions`], …) are
//! borrowed.

mod approvals;
mod audit;
mod cache;
mod changes;
pub mod drift;
mod health;
mod hosts;
pub mod kv;
pub mod notifications;
mod paused;
mod placements;
mod plans;
mod reports;
pub mod retention;
mod revisions;
pub mod rollouts;
mod runs;
mod snapshot;

pub use approvals::{ApprovalRecord, Approvals};
pub use audit::{Audit, AuditFilter, NewAudit};
pub use changes::{ChangeFeed, Changed};
pub use drift::Drift;
pub use health::{HEALTH_EPOCHS, HEALTH_RETENTION, HealthEventRecord, HealthEvents};
pub(crate) use hosts::status_str as hosts_status_str;
pub use hosts::{Answer, HostRecord, Hosts, NewCluster, NewHost, WORKLOAD_IDENTITY};
pub use kv::Kv;
pub use notifications::Notifications;
pub use paused::PausedUnits;
pub use placements::{PlacementQuery, PlacementRecord, Placements};
pub use plans::{PlanDoc, Plans};
pub use reports::AgentReports;
pub use revisions::{Disposable, RevisionRecord, Revisions};
pub use rollouts::{Progress, RolloutHostRecord, RolloutRecord, Rollouts};
pub use runs::{ABANDONED, ActionRunRecord, RUNNING, RolloutRunIds, RunEvent, RunRecord, Runs};

use buckle_core::Result;
use cache::Caches;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Schema migrations, applied in order and recorded in `migrations`.
/// Never edit an entry once released; append a new one instead.
pub const MIGRATIONS: &[&str] = &[
    // 1: the initial schema (design §09).
    r#"
CREATE TABLE hosts (
    host_id TEXT PRIMARY KEY NOT NULL,
    agent_labels TEXT NOT NULL DEFAULT '{}',
    labels TEXT NOT NULL DEFAULT '{}',
    status TEXT NOT NULL DEFAULT 'pending',
    notes TEXT NOT NULL DEFAULT '',
    token_hash TEXT,
    platform TEXT,
    arch TEXT,
    agent_version TEXT,
    applied_revision TEXT,
    last_plan_digest TEXT,
    connection TEXT NOT NULL DEFAULT 'offline',
    auth_method TEXT,
    first_seen TEXT NOT NULL,
    last_seen TEXT,
    health TEXT NOT NULL DEFAULT 'unknown',
    health_at TEXT,
    drifted INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX hosts_token_hash ON hosts(token_hash) WHERE token_hash IS NOT NULL;

CREATE TABLE host_facts (
    host_id TEXT NOT NULL,
    facts TEXT NOT NULL,
    collected_at TEXT NOT NULL
);
CREATE INDEX host_facts_host ON host_facts(host_id, collected_at);

CREATE TABLE revisions (
    id TEXT PRIMARY KEY NOT NULL,
    commit_id TEXT NOT NULL,
    author TEXT NOT NULL DEFAULT '',
    message TEXT NOT NULL DEFAULT '',
    committed_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    tarball_digest TEXT,
    status TEXT NOT NULL,
    errors TEXT NOT NULL DEFAULT '[]',
    module_count INTEGER NOT NULL DEFAULT 0,
    source TEXT NOT NULL DEFAULT 'git'
);
CREATE INDEX revisions_created ON revisions(created_at);

CREATE TABLE revision_blobs (
    digest TEXT NOT NULL,
    revision TEXT NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (digest, revision)
);

CREATE TABLE rollouts (
    id TEXT PRIMARY KEY NOT NULL,
    revision TEXT NOT NULL,
    state TEXT NOT NULL,
    policy TEXT NOT NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    triggered_by TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX rollouts_started ON rollouts(started_at);

CREATE TABLE rollout_hosts (
    rollout TEXT NOT NULL,
    host TEXT NOT NULL,
    phase TEXT NOT NULL,
    wave INTEGER,
    state TEXT NOT NULL,
    plan_digest TEXT,
    plan TEXT,
    result TEXT,
    health TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (rollout, host)
);

CREATE TABLE approvals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    rollout TEXT NOT NULL,
    phase TEXT NOT NULL,
    approver TEXT NOT NULL,
    plan_digests TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    at TEXT NOT NULL
);
CREATE INDEX approvals_rollout ON approvals(rollout, phase);

CREATE TABLE health_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host TEXT NOT NULL,
    rollout TEXT,
    scope TEXT NOT NULL,
    module TEXT NOT NULL,
    check_name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT '',
    required INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL,
    reason TEXT,
    at TEXT NOT NULL
);
CREATE INDEX health_events_host ON health_events(host, at);

CREATE TABLE audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at TEXT NOT NULL,
    actor TEXT NOT NULL,
    action TEXT NOT NULL,
    outcome TEXT NOT NULL,
    subject TEXT,
    message TEXT NOT NULL,
    detail TEXT,
    trace_id TEXT
);

CREATE TABLE kv (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

CREATE TABLE runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host TEXT NOT NULL,
    rollout TEXT,
    revision TEXT NOT NULL,
    plan_digest TEXT NOT NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    outcome TEXT NOT NULL,
    changes INTEGER NOT NULL DEFAULT 0,
    removals INTEGER NOT NULL DEFAULT 0,
    error TEXT,
    trace_id TEXT,
    detail TEXT
);
CREATE INDEX runs_host ON runs(host, finished_at);

CREATE TABLE apply_events (
    host TEXT NOT NULL,
    plan_digest TEXT NOT NULL,
    step TEXT NOT NULL,
    event TEXT NOT NULL,
    at TEXT NOT NULL,
    PRIMARY KEY (host, plan_digest, step)
);
"#,
    // 2: durable agent reports (ApplyResult, LocalRollback) seen per host, so
    // a report the agent re-sends after a reconnect is stored once.
    r#"
CREATE TABLE agent_reports (
    host TEXT NOT NULL,
    report_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    at TEXT NOT NULL,
    PRIMARY KEY (host, report_id)
);
"#,
    // 3: what the latest drift pass found, per resource.
    r#"
CREATE TABLE host_drift (
    host_id TEXT NOT NULL,
    module TEXT NOT NULL,
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    summary TEXT NOT NULL,
    unified TEXT,
    detected_at TEXT NOT NULL,
    PRIMARY KEY (host_id, module, kind, key)
);
"#,
    // 4: run reports. Runs get a stable id and keep the agent's full
    // ApplyOutcome; a run is recorded as `running` from its first apply
    // event, and its events are kept per run (the latest per step) in
    // run_events, which replaces apply_events (runs from before the upgrade
    // keep no events).
    r#"
DROP TABLE apply_events;
ALTER TABLE runs ADD COLUMN run_id TEXT;
ALTER TABLE runs ADD COLUMN outcome_json TEXT;
UPDATE runs SET run_id = 'run-' || id WHERE run_id IS NULL;
CREATE UNIQUE INDEX runs_run_id ON runs(run_id);
CREATE INDEX runs_rollout ON runs(rollout, host);

CREATE TABLE run_events (
    run_id TEXT NOT NULL,
    key TEXT NOT NULL,
    seq INTEGER NOT NULL,
    module TEXT,
    step_id TEXT,
    state TEXT,
    event TEXT NOT NULL,
    at TEXT NOT NULL,
    PRIMARY KEY (run_id, key)
);
CREATE INDEX run_events_seq ON run_events(run_id, seq);
"#,
    // 5: each check's aggregated status per host and epoch (the rollout and
    // revision applied when it ran), kept for the host's recent epochs.
    // Seeded from the latest stored reading of each check.
    r#"
CREATE TABLE health_status (
    host TEXT NOT NULL,
    rollout TEXT NOT NULL DEFAULT '',
    revision TEXT NOT NULL DEFAULT '',
    module TEXT NOT NULL,
    check_name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT '',
    required INTEGER NOT NULL DEFAULT 1,
    scope TEXT NOT NULL,
    status TEXT NOT NULL,
    reason TEXT,
    worst TEXT NOT NULL,
    readings INTEGER NOT NULL DEFAULT 1,
    first_at TEXT NOT NULL,
    last_at TEXT NOT NULL,
    PRIMARY KEY (host, rollout, revision, module, check_name)
);
INSERT INTO health_status (host, rollout, revision, module, check_name, kind, required, scope, status, reason, worst, readings, first_at, last_at)
SELECT e.host, COALESCE(e.rollout, ''), COALESCE(h.applied_revision, ''), e.module, e.check_name, e.kind, e.required, e.scope, e.status, e.reason, e.status, 1, e.at, e.at
FROM health_events e
LEFT JOIN hosts h ON h.host_id = e.host
WHERE e.id IN (SELECT MAX(id) FROM health_events GROUP BY host, module, check_name);
"#,
    // 6: approvals also bind the plans' intent digests (resources and
    // actions without rendered text), so content-only re-plans stay approved.
    r#"
ALTER TABLE approvals ADD COLUMN approval_digests TEXT NOT NULL DEFAULT '[]';
"#,
    // 7: cluster targets share the hosts table: `kind` tells them apart and
    // `cluster` holds the spec (JSON) of a cluster target.
    r#"
ALTER TABLE hosts ADD COLUMN kind TEXT NOT NULL DEFAULT 'host';
ALTER TABLE hosts ADD COLUMN cluster TEXT;
CREATE INDEX hosts_kind ON hosts(kind);
"#,
    // 8: the server version that validated a revision, so a rejected one is
    // validated again once the server is upgraded.
    r#"
ALTER TABLE revisions ADD COLUMN validated_by TEXT;
"#,
    // 9: runs of an operator's action (`module/action`); NULL for applies.
    r#"
ALTER TABLE runs ADD COLUMN action TEXT;
"#,
    // 10: how many workloads a revision declares; NULL until counted (the
    // server counts older revisions from their trees on start).
    r#"
ALTER TABLE revisions ADD COLUMN workload_count INTEGER;
"#,
    // 11: a rollout moves a cluster one workload placement at a time, so a
    // cluster has one row per workload: `workload` joins the key ('' for a
    // host's row and for a whole-cluster row). SQLite cannot alter a primary
    // key in place, so the table is rebuilt.
    r#"
CREATE TABLE rollout_hosts_v11 (
    rollout TEXT NOT NULL,
    host TEXT NOT NULL,
    workload TEXT NOT NULL DEFAULT '',
    phase TEXT NOT NULL,
    wave INTEGER,
    state TEXT NOT NULL,
    plan_digest TEXT,
    plan TEXT,
    result TEXT,
    health TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (rollout, host, workload)
);
INSERT INTO rollout_hosts_v11 (rollout, host, workload, phase, wave, state, plan_digest, plan, result, health, created_at, updated_at, detail)
SELECT rollout, host, '', phase, wave, state, plan_digest, plan, result, health, created_at, updated_at, detail FROM rollout_hosts ORDER BY rowid;
DROP TABLE rollout_hosts;
ALTER TABLE rollout_hosts_v11 RENAME TO rollout_hosts;
CREATE INDEX rollout_hosts_host ON rollout_hosts(host, state);
"#,
    // 12: a cluster target's steward (the host agent leasing it) and whether
    // the cluster answers it (`reachable`/`unreachable`, with the error).
    r#"
ALTER TABLE hosts ADD COLUMN steward TEXT;
ALTER TABLE hosts ADD COLUMN reachable TEXT;
ALTER TABLE hosts ADD COLUMN reachable_error TEXT;
"#,
    // 13: when the latest drift report arrived, so an operator who asked
    // for a drift check sees it answered.
    r#"
ALTER TABLE hosts ADD COLUMN drift_at TEXT;
"#,
    // 14: who ran an operator's action and what it is called, so the
    // Rollouts timeline can list one-off action runs across the fleet.
    r#"
ALTER TABLE runs ADD COLUMN actor TEXT;
ALTER TABLE runs ADD COLUMN action_label TEXT;
"#,
    // 15: what the attention list last announced, and the webhook outbox
    // that carries each opened and resolved edge to every webhook in order.
    r#"
CREATE TABLE attention_open (
    id TEXT PRIMARY KEY NOT NULL,
    item TEXT NOT NULL,
    opened_at TEXT NOT NULL
);
CREATE TABLE webhook_outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    hook TEXT NOT NULL,
    delivery TEXT NOT NULL,
    event TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_at TEXT NOT NULL,
    last_error TEXT
);
CREATE INDEX webhook_outbox_hook ON webhook_outbox(hook, id);
CREATE TABLE webhook_status (
    hook TEXT PRIMARY KEY NOT NULL,
    failing_since TEXT,
    last_error TEXT,
    last_success TEXT
);
"#,
    // 16: the ACL tags the server's tailscaled verified for a host (a JSON
    // list); NULL for a host not authenticated over the tailnet.
    r#"
ALTER TABLE hosts ADD COLUMN verified_tags TEXT;
"#,
    // 17: the units an operator suspended: a module on a host, or a
    // workload on a cluster target.
    r#"
CREATE TABLE paused_units (
    target TEXT NOT NULL,
    unit TEXT NOT NULL,
    note TEXT NOT NULL,
    actor TEXT NOT NULL,
    at TEXT NOT NULL,
    review_at TEXT,
    PRIMARY KEY (target, unit)
);
"#,
    // 18: a workload's newest placement row on a cluster, found by a seek
    // rather than a scan of the cluster's whole rollout history.
    r#"
CREATE INDEX rollout_hosts_workload ON rollout_hosts(host, workload, created_at);
"#,
    // 19: a target keeps only its latest facts (nothing reads older ones),
    // and health readings are stored run-length encoded: a reading equal to
    // its check's previous one extends that row (`last_at`, `readings`).
    // Existing rows are folded the same way.
    r#"
CREATE TABLE host_facts_v19 (
    host_id TEXT PRIMARY KEY NOT NULL,
    facts TEXT NOT NULL,
    collected_at TEXT NOT NULL
);
INSERT INTO host_facts_v19 (host_id, facts, collected_at)
SELECT host_id, facts, MAX(collected_at) FROM host_facts GROUP BY host_id;
DROP TABLE host_facts;
ALTER TABLE host_facts_v19 RENAME TO host_facts;

CREATE TABLE health_events_v19 (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host TEXT NOT NULL,
    rollout TEXT,
    scope TEXT NOT NULL,
    module TEXT NOT NULL,
    check_name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT '',
    required INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL,
    reason TEXT,
    at TEXT NOT NULL,
    last_at TEXT NOT NULL,
    readings INTEGER NOT NULL DEFAULT 1
);
INSERT INTO health_events_v19 (id, host, rollout, scope, module, check_name, kind, required, status, reason, at, last_at, readings)
SELECT MIN(id), host, rollout, scope, module, check_name, kind, required, status, reason, MIN(at), MAX(at), COUNT(*)
FROM (
    SELECT *, SUM(starts) OVER (PARTITION BY host, module, check_name ORDER BY id ROWS UNBOUNDED PRECEDING) AS span
    FROM (
        SELECT *, CASE WHEN LAG(id) OVER w IS NOT NULL
                        AND LAG(rollout) OVER w IS rollout AND LAG(scope) OVER w = scope
                        AND LAG(kind) OVER w = kind AND LAG(required) OVER w = required
                        AND LAG(status) OVER w = status AND LAG(reason) OVER w IS reason
                   THEN 0 ELSE 1 END AS starts
        FROM health_events
        WINDOW w AS (PARTITION BY host, module, check_name ORDER BY id)
    )
)
GROUP BY host, module, check_name, span
ORDER BY MIN(id);
DROP TABLE health_events;
ALTER TABLE health_events_v19 RENAME TO health_events;
CREATE INDEX health_events_host ON health_events(host, last_at);
CREATE INDEX health_events_check ON health_events(host, module, check_name, id);
CREATE INDEX health_events_last ON health_events(last_at);
"#,
    // 20: who ran a run started at the host's own command line (a local
    // run, see `RunRecord::local`).
    r#"
ALTER TABLE runs ADD COLUMN local TEXT;
"#,
    // 21: Terraform stacks as targets (`kind = 'stack'`).
    r#"
ALTER TABLE hosts ADD COLUMN stack TEXT;
"#,
    // 22: plan documents leave the rollout rows, which are rewritten on
    // every state change and read by every listing, for a table of their
    // own: `rollout_hosts.plan` and each earlier attempt's `plan` become
    // their ids. A rollout knows whether the controller still works on it
    // (`live`), and keeps what it changed once it has ended (`changes`).
    // The indexes answer a rollout's progress and a revision's latest
    // rollout without reading the rows.
    r#"
CREATE TABLE plans (
    id TEXT PRIMARY KEY NOT NULL,
    doc TEXT NOT NULL
);
INSERT INTO plans (id, doc)
SELECT 'row-' || rowid, plan FROM rollout_hosts WHERE plan IS NOT NULL AND plan != 'null';
UPDATE rollout_hosts SET plan = CASE WHEN plan = 'null' THEN NULL ELSE 'row-' || rowid END
WHERE plan IS NOT NULL;
INSERT INTO plans (id, doc)
SELECT 'row-' || h.rowid || '-' || e.key, json_extract(e.value, '$.plan')
FROM (SELECT rowid, detail FROM rollout_hosts WHERE json_valid(detail)) h, json_each(h.detail, '$.earlier') e
WHERE json_type(e.value, '$.plan') = 'object';
UPDATE rollout_hosts SET detail = json_set(detail, '$.earlier', json((
    SELECT json_group_array(json(CASE json_type(e.value, '$.plan')
        WHEN 'object' THEN json_set(e.value, '$.plan', 'row-' || rollout_hosts.rowid || '-' || e.key)
        ELSE json_remove(e.value, '$.plan') END))
    FROM json_each(rollout_hosts.detail, '$.earlier') e)))
WHERE json_valid(detail) AND json_type(detail, '$.earlier') = 'array';
CREATE INDEX rollout_hosts_state ON rollout_hosts(rollout, state);

ALTER TABLE rollouts ADD COLUMN live INTEGER NOT NULL DEFAULT 1;
ALTER TABLE rollouts ADD COLUMN changes TEXT;
UPDATE rollouts SET live = 0 WHERE state IN ('rolled_back', 'aborted', 'skipped')
    OR (state = 'completed' AND json_valid(detail) AND NOT COALESCE(json_extract(detail, '$.stragglers_open'), 0));
CREATE INDEX rollouts_live ON rollouts(started_at) WHERE live = 1;
CREATE INDEX rollouts_revision ON rollouts(revision, started_at);
"#,
    // 23: the audit log is kept for good and grows by an entry for every
    // identity issued: a rollout's timeline and the attention list's
    // refusals are found by a seek rather than a scan of it.
    r#"
CREATE INDEX audit_log_subject ON audit_log(subject);
CREATE INDEX audit_log_denied ON audit_log(at) WHERE action = 'identity.denied';
"#,
    // 24 (3.0): what each unit last applied on each target. Stacks bring
    // what `stack.applied/` held; a workload that runs on a cluster brings
    // its name alone, so that one the move to units drops is still removed.
    // A host's agent knows what it has applied itself, which may be older
    // than the revision a rollout found it to be on (`settled_revision`).
    // A re-apply is a repair of everything.
    r#"
CREATE TABLE placements (
    target TEXT NOT NULL,
    unit TEXT NOT NULL,
    inputs TEXT NOT NULL,
    revision TEXT NOT NULL,
    rollout TEXT,
    applied_at TEXT,
    -- How it stands (the order of `buckle_api::State`), and what the rollout
    -- changing it, or that last failed to, says of it.
    state INTEGER NOT NULL DEFAULT 4,
    message TEXT NOT NULL DEFAULT '',
    row_state INTEGER,
    row_message TEXT,
    PRIMARY KEY (target, unit)
) WITHOUT ROWID;
CREATE INDEX placements_state ON placements(state, unit, target);
CREATE INDEX placements_unit ON placements(unit, target, state);
ALTER TABLE hosts ADD COLUMN settled_revision TEXT;
INSERT INTO placements (target, unit, inputs, revision, applied_at)
SELECT 'stack:' || k.name, 'terraform/' || k.name, json_extract(k.value, '$.inputs'), COALESCE(h.applied_revision, ''), json_extract(k.value, '$.at')
FROM (SELECT substr(key, length('stack.applied/') + 1) AS name, value FROM kv WHERE key LIKE 'stack.applied/%' AND json_valid(value)) k
LEFT JOIN hosts h ON h.host_id = 'stack:' || k.name;
DELETE FROM kv WHERE key LIKE 'stack.applied/%';
INSERT INTO placements (target, unit, inputs, revision, rollout, applied_at)
SELECT r.host, json_extract(h.cluster, '$.kind') || '/' || r.workload, '', COALESCE(h.applied_revision, o.revision), r.rollout, r.updated_at
FROM rollout_hosts r JOIN rollouts o ON o.id = r.rollout JOIN hosts h ON h.host_id = r.host AND h.kind = 'cluster'
WHERE r.workload != '' AND json_valid(r.detail) AND NOT COALESCE(json_extract(r.detail, '$.removal'), 0)
AND r.rowid = (SELECT n.rowid FROM rollout_hosts n WHERE n.host = r.host AND n.workload = r.workload AND (n.state IN ('baking', 'healthy') OR (json_valid(n.detail) AND json_extract(n.detail, '$.applied_at') IS NOT NULL)) ORDER BY n.created_at DESC, n.rowid DESC LIMIT 1);
UPDATE rollouts SET detail = json_remove(json_set(detail, '$.repair', json('{}')), '$.reapply')
WHERE json_valid(detail) AND json_extract(detail, '$.reapply');

-- A check's readings become the stretches in which it read the same. What it
-- read under each recent rollout comes along; the raw readings do not.
CREATE TABLE health (
    id INTEGER PRIMARY KEY,
    host TEXT NOT NULL,
    module TEXT NOT NULL,
    check_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    required INTEGER NOT NULL,
    scope TEXT NOT NULL,
    status TEXT NOT NULL,
    reason TEXT,
    rollout TEXT,
    revision TEXT NOT NULL,
    at TEXT NOT NULL,
    until TEXT
);
INSERT INTO health (host, module, check_name, kind, required, scope, status, rollout, revision, at, until)
SELECT host, module, check_name, kind, required, scope, worst, NULLIF(rollout, ''), revision, first_at, first_at
FROM health_status WHERE worst != status;
INSERT INTO health (host, module, check_name, kind, required, scope, status, reason, rollout, revision, at, until)
SELECT host, module, check_name, kind, required, scope, status, reason, NULLIF(rollout, ''), revision, first_at,
    CASE WHEN ROW_NUMBER() OVER (PARTITION BY host, module, check_name ORDER BY last_at DESC, rowid DESC) > 1 THEN last_at END
FROM health_status;
-- What was last read of a unit that is gone since is not how it stands: one a
-- cluster no longer runs, or a failure from before a host's newest revision.
UPDATE health SET until = (SELECT MAX(s.last_at) FROM health_status s WHERE s.host = health.host AND s.module = health.module AND s.check_name = health.check_name)
WHERE until IS NULL AND CASE (SELECT kind FROM hosts WHERE host_id = health.host)
    WHEN 'cluster' THEN NOT EXISTS (SELECT 1 FROM placements p JOIN hosts h ON h.host_id = p.target
        WHERE p.target = health.host AND p.unit = json_extract(h.cluster, '$.kind') || '/' || health.module)
    WHEN 'host' THEN status != 'pass' AND revision IS NOT (SELECT s.revision FROM health_status s WHERE s.host = health.host ORDER BY s.last_at DESC LIMIT 1)
    ELSE 0 END;
DROP TABLE health_status;
DROP TABLE health_events;
CREATE UNIQUE INDEX health_now ON health(host, module, check_name) WHERE until IS NULL;
CREATE INDEX health_check ON health(host, module, check_name, at);
CREATE INDEX health_host ON health(host, at);

-- 2.x gave every target of a rollout a row, a plan and a run, changed or not.
-- Those that changed nothing become the number beside the ones that did; the
-- newest of each target stay, since they say what it is on.
CREATE TEMP TABLE idle AS
SELECT r.rowid AS row, r.rollout, CASE WHEN json_valid(r.detail) THEN json_extract(r.detail, '$.phase_index') END AS phase
FROM rollout_hosts r JOIN rollouts o ON o.id = r.rollout AND o.live = 0
WHERE r.state = 'healthy' AND json_valid(r.detail)
AND json_extract(r.detail, '$.plan_changes') = 0 AND COALESCE(json_extract(r.detail, '$.plan_removals'), 0) = 0
AND NOT COALESCE(json_extract(r.detail, '$.removal'), 0) AND json_type(r.detail, '$.earlier[0]') IS NULL
AND r.rowid NOT IN (SELECT rowid FROM (SELECT rowid, ROW_NUMBER() OVER (PARTITION BY host, workload ORDER BY created_at DESC, rowid DESC) AS n FROM rollout_hosts) WHERE n = 1)
AND r.rowid NOT IN (SELECT rowid FROM (SELECT rowid, ROW_NUMBER() OVER (PARTITION BY host, workload ORDER BY updated_at DESC, rowid DESC) AS n FROM rollout_hosts WHERE state = 'healthy') WHERE n = 1)
AND NOT EXISTS (SELECT 1 FROM placements p JOIN hosts h ON h.host_id = p.target
    WHERE p.target = r.host AND p.unit = json_extract(h.cluster, '$.kind') || '/' || r.workload AND p.rollout = r.rollout);
CREATE INDEX temp.idle_rollout ON idle(rollout, phase);
UPDATE rollouts SET detail = json_set(detail, '$.phases', json((
    SELECT json_group_array(json(json_set(p.value, '$.unchanged', COALESCE(json_extract(p.value, '$.unchanged'), 0)
        + (SELECT COUNT(*) FROM idle i WHERE i.rollout = rollouts.id AND i.phase = p.key))))
    FROM json_each(rollouts.detail, '$.phases') p)))
WHERE id IN (SELECT rollout FROM idle) AND json_valid(detail) AND json_type(detail, '$.phases') = 'array';
DELETE FROM rollout_hosts WHERE rowid IN (SELECT row FROM idle);
DROP TABLE idle;
DELETE FROM runs WHERE outcome = 'succeeded' AND changes = 0 AND removals = 0 AND action IS NULL
AND COALESCE(rollout, '') NOT IN (SELECT id FROM rollouts WHERE live = 1)
AND id NOT IN (SELECT MAX(id) FROM runs GROUP BY host);
DELETE FROM run_events WHERE run_id NOT IN (SELECT run_id FROM runs);
DELETE FROM plans WHERE id NOT IN (
    SELECT plan FROM rollout_hosts WHERE plan IS NOT NULL
    UNION
    SELECT json_extract(e.value, '$.plan') FROM rollout_hosts h, json_each(CASE WHEN json_valid(h.detail) THEN h.detail ELSE '{}' END, '$.earlier') e
    WHERE json_extract(e.value, '$.plan') IS NOT NULL);

-- Nothing ever asked for a revision's files one by one.
DROP TABLE revision_blobs;

-- A rollout's rows find their runs by their plans.
DROP INDEX runs_rollout;
CREATE INDEX runs_rollout ON runs(rollout, host, plan_digest);
-- Runs are kept for as long as their target, and asked for newest first.
CREATE INDEX runs_newest ON runs(host);
CREATE INDEX runs_open ON runs(host, outcome);

-- The targets someone removed, until all that was recorded about them before
-- then is gone: a rollout still under way keeps its row until it has ended.
CREATE TABLE removed_targets (
    id TEXT PRIMARY KEY NOT NULL,
    at TEXT NOT NULL
);

-- What changed last, one row for each record that ever did: its number is
-- what a page that has an older one asks from. (Written by DELETE and INSERT:
-- the conflict clause of the statement that fires a trigger overrides its own.)
CREATE TABLE changes (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    part TEXT NOT NULL DEFAULT '',
    UNIQUE (kind, id, part)
);
CREATE TRIGGER placements_added AFTER INSERT ON placements BEGIN
    DELETE FROM changes WHERE kind = 'placement' AND id = NEW.target AND part = NEW.unit;
    INSERT INTO changes (kind, id, part) VALUES ('placement', NEW.target, NEW.unit);
END;
CREATE TRIGGER placements_changed AFTER UPDATE ON placements
WHEN (OLD.state, OLD.message, OLD.revision, OLD.rollout, OLD.applied_at) IS NOT (NEW.state, NEW.message, NEW.revision, NEW.rollout, NEW.applied_at) BEGIN
    DELETE FROM changes WHERE kind = 'placement' AND id = NEW.target AND part = NEW.unit;
    INSERT INTO changes (kind, id, part) VALUES ('placement', NEW.target, NEW.unit);
END;
CREATE TRIGGER placements_removed AFTER DELETE ON placements BEGIN
    DELETE FROM changes WHERE kind = 'placement' AND id = OLD.target AND part = OLD.unit;
    INSERT INTO changes (kind, id, part) VALUES ('placement', OLD.target, OLD.unit);
END;
CREATE TRIGGER hosts_added AFTER INSERT ON hosts BEGIN
    DELETE FROM changes WHERE kind = 'target' AND id = NEW.host_id AND part = '';
    INSERT INTO changes (kind, id) VALUES ('target', NEW.host_id);
END;
CREATE TRIGGER hosts_changed AFTER UPDATE ON hosts
WHEN (OLD.agent_labels, OLD.labels, OLD.status, OLD.notes, OLD.agent_version, OLD.applied_revision, OLD.settled_revision, OLD.connection, OLD.health, OLD.drifted, OLD.cluster, OLD.stack, OLD.steward, OLD.reachable, OLD.reachable_error, OLD.verified_tags)
  IS NOT (NEW.agent_labels, NEW.labels, NEW.status, NEW.notes, NEW.agent_version, NEW.applied_revision, NEW.settled_revision, NEW.connection, NEW.health, NEW.drifted, NEW.cluster, NEW.stack, NEW.steward, NEW.reachable, NEW.reachable_error, NEW.verified_tags) BEGIN
    DELETE FROM changes WHERE kind = 'target' AND id = NEW.host_id AND part = '';
    INSERT INTO changes (kind, id) VALUES ('target', NEW.host_id);
END;
CREATE TRIGGER hosts_removed AFTER DELETE ON hosts BEGIN
    DELETE FROM changes WHERE kind = 'target' AND id = OLD.host_id AND part = '';
    INSERT INTO changes (kind, id) VALUES ('target', OLD.host_id);
END;
CREATE TRIGGER rollouts_added AFTER INSERT ON rollouts BEGIN
    DELETE FROM changes WHERE kind = 'rollout' AND id = NEW.id AND part = '';
    INSERT INTO changes (kind, id) VALUES ('rollout', NEW.id);
END;
CREATE TRIGGER rollouts_changed AFTER UPDATE ON rollouts
WHEN (OLD.state, OLD.detail, OLD.finished_at) IS NOT (NEW.state, NEW.detail, NEW.finished_at) BEGIN
    DELETE FROM changes WHERE kind = 'rollout' AND id = NEW.id AND part = '';
    INSERT INTO changes (kind, id) VALUES ('rollout', NEW.id);
END;
"#,
    // Who a plugin is that proves itself with a token from where it runs, and
    // the drivers that each plugin offers. Until now the first was packed into
    // `auth_method`, in 2.x with the plugin's cluster alone.
    r#"
ALTER TABLE hosts ADD COLUMN issuer TEXT;
ALTER TABLE hosts ADD COLUMN subject TEXT;
ALTER TABLE hosts ADD COLUMN token_until TEXT;
ALTER TABLE hosts ADD COLUMN drivers TEXT;
UPDATE hosts SET issuer = 'target:' || substr(auth_method, 19), auth_method = 'workload_identity'
WHERE auth_method LIKE 'workload_identity:%' AND instr(auth_method, '|') = 0;
UPDATE hosts SET auth_method = substr(auth_method, instr(auth_method, '|') + 1) WHERE auth_method LIKE 'workload_identity:%';
UPDATE hosts SET issuer = substr(auth_method, 1, instr(auth_method, '|') - 1),
    subject = substr(auth_method, instr(auth_method, '|') + 1), auth_method = 'workload_identity'
WHERE instr(auth_method, '|') > 0;
-- Each session gives such a plugin a new one.
UPDATE hosts SET token_hash = NULL WHERE auth_method = 'workload_identity';
DELETE FROM kv WHERE key LIKE 'trust/%';
"#,
    // What a cluster says it runs on, and why it cannot take work yet. And the
    // run that a report is about.
    r#"
ALTER TABLE agent_reports RENAME TO agent_reports_2;
CREATE TABLE agent_reports (
    host TEXT NOT NULL,
    report_id INTEGER NOT NULL,
    run TEXT NOT NULL,
    kind TEXT NOT NULL,
    at TEXT NOT NULL,
    PRIMARY KEY (host, report_id, run)
) WITHOUT ROWID;
INSERT INTO agent_reports (host, report_id, run, kind, at) SELECT host, report_id, '', kind, at FROM agent_reports_2;
DROP TABLE agent_reports_2;
ALTER TABLE hosts ADD COLUMN waiting TEXT;
ALTER TABLE hosts ADD COLUMN machines TEXT;
DROP TRIGGER hosts_changed;
CREATE TRIGGER hosts_changed AFTER UPDATE ON hosts
WHEN (OLD.agent_labels, OLD.labels, OLD.status, OLD.notes, OLD.agent_version, OLD.applied_revision, OLD.settled_revision, OLD.connection, OLD.health, OLD.drifted, OLD.cluster, OLD.stack, OLD.steward, OLD.reachable, OLD.reachable_error, OLD.waiting, OLD.machines, OLD.verified_tags)
  IS NOT (NEW.agent_labels, NEW.labels, NEW.status, NEW.notes, NEW.agent_version, NEW.applied_revision, NEW.settled_revision, NEW.connection, NEW.health, NEW.drifted, NEW.cluster, NEW.stack, NEW.steward, NEW.reachable, NEW.reachable_error, NEW.waiting, NEW.machines, NEW.verified_tags) BEGIN
    DELETE FROM changes WHERE kind = 'target' AND id = NEW.host_id AND part = '';
    INSERT INTO changes (kind, id) VALUES ('target', NEW.host_id);
END;
"#,
];

/// A handle to the database. Cheap to clone.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    readers: Arc<Readers>,
    caches: Arc<Caches>,
    /// Moves on with every write; see [`Store::version`].
    version: Arc<AtomicU64>,
    restored: Option<Arc<Restored>>,
    /// The database file (`None` in memory), for its snapshots.
    path: Option<Arc<PathBuf>>,
}

/// The database was at a newer schema than this server knows (an older
/// server came back after an upgrade), and the snapshot taken before that
/// upgrade was put in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    /// The schema the newer server left.
    pub from: i64,
    /// The schema of the snapshot restored.
    pub to: i64,
    /// Where the newer database was moved to.
    pub set_aside: PathBuf,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Store(..)")
    }
}

/// Connections that only read, kept open for the next reader. In WAL mode a
/// reader sees the last commit, beside whatever is being written.
#[derive(Default)]
struct Readers {
    idle: Mutex<Vec<Connection>>,
}

/// How many readers stay open; a burst opens more and closes them after.
const IDLE_READERS: usize = 4;

impl Readers {
    fn take(&self, path: &Path) -> Result<Connection> {
        let idle = self.idle.lock().unwrap_or_else(|p| p.into_inner()).pop();
        match idle {
            Some(conn) => Ok(conn),
            None => connect_reader(path),
        }
    }

    fn give(&self, conn: Connection) {
        let mut idle = self.idle.lock().unwrap_or_else(|p| p.into_inner());
        if idle.len() < IDLE_READERS {
            idle.push(conn);
        }
    }
}

/// Borrowed access to the connection, handed to [`Store::call`] and
/// [`Store::read`] closures.
pub struct Db<'c> {
    conn: &'c Connection,
    caches: &'c Caches,
}

impl<'c> Db<'c> {
    /// The raw connection.
    pub fn conn(&self) -> &'c Connection {
        self.conn
    }

    /// Hosts and their enrolment.
    pub fn hosts(&self) -> Hosts<'c> {
        Hosts::new(self.conn, self.caches)
    }

    /// Revisions built from the source.
    pub fn revisions(&self) -> Revisions<'c> {
        Revisions::new(self.conn)
    }

    /// Rollouts and their per-host rows.
    pub fn rollouts(&self) -> Rollouts<'c> {
        Rollouts::new(self.conn, self.caches)
    }

    /// The plan documents rollout rows name.
    pub fn plans(&self) -> Plans<'c> {
        Plans::new(self.conn, self.caches)
    }

    /// Phase approvals.
    pub fn approvals(&self) -> Approvals<'c> {
        Approvals::new(self.conn)
    }

    /// Health check results.
    pub fn changes(&self) -> ChangeFeed<'c> {
        ChangeFeed::new(self.conn)
    }

    pub fn health(&self) -> HealthEvents<'c> {
        HealthEvents::new(self.conn)
    }

    /// The audit log.
    pub fn audit(&self) -> Audit<'c> {
        Audit::new(self.conn)
    }

    /// The attention list's open items and the webhook outbox.
    pub fn notifications(&self) -> Notifications<'c> {
        Notifications::new(self.conn)
    }

    /// Small key/value state.
    pub fn kv(&self) -> Kv<'c> {
        Kv::new(self.conn)
    }

    /// What each unit last applied on each target.
    pub fn placements(&self) -> Placements<'c> {
        Placements::new(self.conn)
    }

    /// The suspended units.
    pub fn paused(&self) -> PausedUnits<'c> {
        PausedUnits::new(self.conn)
    }

    /// Apply runs per host.
    pub fn runs(&self) -> Runs<'c> {
        Runs::new(self.conn)
    }

    /// What drift passes found per host.
    pub fn drift(&self) -> Drift<'c> {
        Drift::new(self.conn)
    }

    /// Durable agent reports already stored.
    pub fn reports(&self) -> AgentReports<'c> {
        AgentReports::new(self.conn)
    }
}

impl Store {
    /// Opens (creating if needed) the database at `path` and migrates it.
    ///
    /// Before a migration changes an existing database, a snapshot of it is
    /// kept beside it (`buckle.db.schema-N`, N being the schema it was at).
    /// A server that finds the database at a newer schema than it knows (it
    /// was downgraded) puts that snapshot back, setting the newer database
    /// aside, rather than run against tables it does not understand; see
    /// [`Store::restored`].
    pub async fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, MIGRATIONS).await
    }

    /// [`Store::open`] for a server that knows `migrations`.
    pub(crate) async fn open_with(
        path: &Path,
        migrations: &'static [&'static str],
    ) -> Result<Self> {
        let path = path.to_path_buf();
        let file = path.clone();
        let (conn, restored) =
            tokio::task::spawn_blocking(move || -> Result<(Connection, Option<Restored>)> {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        buckle_core::error::wrap_user(
                            e,
                            format!("Could not create the data directory {}.", parent.display()),
                            &["Check that `data_dir` in server.yaml is writable by the server."],
                        )
                    })?;
                }
                let restored = snapshot::prepare(&path, migrations.len() as i64)?;
                let conn = connect(&path)?;
                migrate(&conn, migrations)?;
                if migrations.len() >= 24 {
                    Placements::new(&conn).restate_unsaid()?;
                }
                incremental_vacuum(&conn)?;
                Ok((conn, restored))
            })
            .await
            .map_err(join_error)??;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            readers: Default::default(),
            caches: Default::default(),
            version: Default::default(),
            restored: restored.map(Arc::new),
            path: Some(Arc::new(file)),
        })
    }

    /// An in-memory database, migrated (tests and ephemeral runs).
    pub async fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(db_error)?;
        configure(&conn, false)?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            readers: Default::default(),
            caches: Default::default(),
            version: Default::default(),
            restored: None,
            path: None,
        };
        store.migrate().await?;
        Ok(store)
    }

    /// Applies every migration not yet recorded. Idempotent.
    pub async fn migrate(&self) -> Result<()> {
        self.call(|db| migrate(db.conn, MIGRATIONS)).await
    }

    /// Set when opening the database put back the snapshot from before an
    /// upgrade: what the newer server wrote since is not in it.
    pub fn restored(&self) -> Option<&Restored> {
        self.restored.as_deref()
    }

    /// A store that says it was restored, as an older server's is.
    #[cfg(test)]
    pub(crate) fn mark_restored(&mut self, restored: Restored) {
        self.restored = Some(Arc::new(restored));
    }

    /// Counts the writes: a value read before a [`Store::read`] that is
    /// still current later says that the read would answer the same.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Runs `f`, which only reads, on a connection of its own (see
    /// [`Readers`]), against one consistent state of the database. A write
    /// fails. In memory there is one connection, which it borrows.
    pub async fn read<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: for<'c> FnOnce(&Db<'c>) -> Result<T> + Send + 'static,
    {
        let Some(path) = self.path.clone() else {
            return self
                .call(move |db| {
                    let _only = ReadOnly::new(db.conn)?;
                    f(db)
                })
                .await;
        };
        let (readers, caches) = (self.readers.clone(), self.caches.clone());
        on_disk(move || {
            let conn = readers.take(&path)?;
            conn.execute_batch("BEGIN").map_err(db_error)?;
            let out = f(&Db {
                conn: &conn,
                caches: &caches,
            });
            // One that will not end its transaction is dropped, not reused.
            if conn.execute_batch("COMMIT").is_ok() {
                readers.give(conn);
            }
            out
        })
        .await
        .map_err(join_error)?
    }

    /// Runs `f` against the writing connection on the blocking pool.
    pub async fn call<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: for<'c> FnOnce(&Db<'c>) -> Result<T> + Send + 'static,
    {
        let conn = self.conn.clone();
        let (caches, version) = (self.caches.clone(), self.version.clone());
        on_disk(move || {
            // A panic inside an earlier closure poisons the lock; the
            // connection itself is still sound, so recover rather than
            // refuse every later call, and roll back whatever transaction
            // the panic left open.
            let guard = conn.lock().unwrap_or_else(|poisoned| {
                tracing::error!("an earlier database call panicked; recovering the connection");
                conn.clear_poison();
                poisoned.into_inner()
            });
            if !guard.is_autocommit() {
                tracing::warn!("rolling back a transaction an earlier call left open");
                let _ = guard.execute_batch("ROLLBACK");
            }
            let before = guard.total_changes();
            let out = f(&Db {
                conn: &guard,
                caches: &caches,
            });
            if guard.total_changes() != before {
                version.fetch_add(1, Ordering::Release);
            }
            out
        })
        .await
        .map_err(join_error)?
    }

    /// Runs `f` inside a transaction, committing when it returns `Ok`.
    pub async fn transaction<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: for<'c> FnOnce(&Db<'c>) -> Result<T> + Send + 'static,
    {
        self.call(move |db| {
            db.conn.execute_batch("BEGIN IMMEDIATE").map_err(db_error)?;
            match f(db) {
                Ok(v) => match db.conn.execute_batch("COMMIT") {
                    Ok(()) => Ok(v),
                    Err(e) => {
                        // A failed COMMIT can leave the transaction open;
                        // never let the next caller write into it.
                        let _ = db.conn.execute_batch("ROLLBACK");
                        Err(db_error(e))
                    }
                },
                Err(e) => {
                    let _ = db.conn.execute_batch("ROLLBACK");
                    Err(e)
                }
            }
        })
        .await
    }
}

/// Runs `f` on the blocking pool, inside the caller's span: its time counts
/// as the span's own work rather than as waiting.
fn on_disk<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> tokio::task::JoinHandle<Result<T>> {
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || span.in_scope(f))
}

/// Opens the database file at `path`.
fn connect(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).map_err(|e| {
        buckle_core::error::wrap_user(
            e,
            format!("Could not open the database at {}.", path.display()),
            &["Check that `data_dir` in server.yaml is writable by the server."],
        )
    })?;
    configure(&conn, true)?;
    Ok(conn)
}

/// Opens a connection that only reads the database file at `path`.
fn connect_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(db_error)?;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(db_error)?;
    Ok(conn)
}

/// Keeps a connection from writing while it lives.
struct ReadOnly<'c>(&'c Connection);

impl<'c> ReadOnly<'c> {
    fn new(conn: &'c Connection) -> Result<Self> {
        conn.pragma_update(None, "query_only", true)
            .map_err(db_error)?;
        Ok(Self(conn))
    }
}

impl Drop for ReadOnly<'_> {
    fn drop(&mut self) {
        let _ = self.0.pragma_update(None, "query_only", false);
    }
}

/// The latest migration recorded in the database (0: none yet).
fn schema(conn: &Connection) -> Result<i64> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS migrations (id INTEGER PRIMARY KEY NOT NULL, applied_at TEXT NOT NULL)",
    )
    .map_err(db_error)?;
    conn.query_row("SELECT COALESCE(MAX(id), 0) FROM migrations", [], |r| {
        r.get(0)
    })
    .map_err(db_error)
}

/// The most the WAL keeps on disk after a checkpoint.
const JOURNAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// How long a statement waits for a lock another connection holds.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn configure(conn: &Connection, on_disk: bool) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT).map_err(db_error)?;
    // Takes effect on a new database only; an existing one is converted by
    // `incremental_vacuum` after migrating.
    conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")
        .map_err(db_error)?;
    if on_disk {
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(db_error)?;
        conn.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT)
            .map_err(db_error)?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(db_error)?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(db_error)?;
    Ok(())
}

/// Converts a database created before `auto_vacuum` was set, so that the
/// space retention frees goes back to the file system: a one-off VACUUM,
/// which rewrites the file (and needs room for a copy of it).
fn incremental_vacuum(conn: &Connection) -> Result<()> {
    let mode: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .map_err(db_error)?;
    if mode == 2 {
        return Ok(());
    }
    tracing::info!(
        "compacting the database once so that freed space is returned to the file system"
    );
    conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")
        .map_err(db_error)?;
    conn.execute_batch("VACUUM").map_err(db_error)
}

fn migrate(conn: &Connection, migrations: &[&str]) -> Result<()> {
    let applied = schema(conn)?;
    for (index, sql) in migrations.iter().enumerate() {
        let id = index as i64 + 1;
        if id <= applied {
            continue;
        }
        conn.execute_batch("BEGIN IMMEDIATE").map_err(db_error)?;
        let result = conn.execute_batch(sql).and_then(|_| {
            conn.execute(
                "INSERT INTO migrations (id, applied_at) VALUES (?1, ?2)",
                rusqlite::params![id, Utc::now().to_rfc3339()],
            )
        });
        match result {
            Ok(_) => conn.execute_batch("COMMIT").map_err(db_error)?,
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(buckle_core::error::wrap_system(
                    e,
                    format!("Database migration {id} failed."),
                    &[
                        "The database may be from a newer Buckle; restore a backup or upgrade the server.",
                    ],
                ));
            }
        }
    }
    Ok(())
}

/// Converts a SQLite error into a system error.
pub(crate) fn db_error(e: rusqlite::Error) -> buckle_core::Error {
    buckle_core::error::wrap_system(
        e,
        "A database operation failed.",
        &[
            "Check the server's data directory for disk space and permissions; report the issue if it persists.",
        ],
    )
}

fn join_error(e: tokio::task::JoinError) -> buckle_core::Error {
    buckle_core::error::wrap_system(
        e,
        "A database task panicked or was cancelled.",
        &["Report this issue with the server logs."],
    )
}

/// Serialises a value to JSON for a TEXT column.
pub(crate) fn to_json<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|e| {
        buckle_core::error::wrap_system(
            e,
            "A value could not be serialised for the database.",
            &["Report this issue."],
        )
    })
}

/// Parses a JSON TEXT column, falling back to the default on corruption is
/// not acceptable: corruption is reported as a system error.
pub(crate) fn from_json<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|e| {
        buckle_core::error::wrap_system(
            e,
            "A value stored in the database could not be read.",
            &["The database may be corrupt or from an incompatible Buckle version."],
        )
    })
}

/// Formats a timestamp for storage (RFC 3339, sortable).
pub(crate) fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// Parses a stored timestamp.
pub(crate) fn parse_ts(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| {
            buckle_core::error::wrap_system(
                e,
                format!("A timestamp stored in the database ('{s}') could not be read."),
                &["The database may be corrupt."],
            )
        })
}

pub(crate) fn parse_ts_opt(s: Option<String>) -> Result<Option<DateTime<Utc>>> {
    s.map(|s| parse_ts(&s)).transpose()
}

/// How SQLite would answer `query`, step by step.
#[cfg(test)]
pub(crate) fn query_plan(
    db: &Db<'_>,
    query: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<String>> {
    db.conn()
        .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
        .and_then(|mut s| s.query_map(params, |r| r.get(3))?.collect())
        .map_err(db_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_events_replace_apply_events() {
        let store = Store::in_memory().await.unwrap();
        let tables: Vec<String> = store
            .call(|db| {
                let mut stmt = db
                    .conn()
                    .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
                    .map_err(db_error)?;
                let names = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(db_error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_error)?;
                Ok(names)
            })
            .await
            .unwrap();
        assert!(tables.iter().any(|t| t == "run_events"), "{tables:?}");
        assert!(!tables.iter().any(|t| t == "apply_events"), "{tables:?}");
    }

    #[tokio::test]
    async fn migrations_are_idempotent_on_an_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buckle.db");
        {
            let store = Store::open(&path).await.unwrap();
            store.call(|db| db.kv().set("k", "v")).await.unwrap();
        }
        let store = Store::open(&path).await.unwrap();
        store.migrate().await.unwrap();
        let (count, value) = store
            .call(|db| {
                let count: i64 = db
                    .conn()
                    .query_row("SELECT COUNT(*) FROM migrations", [], |r| r.get(0))
                    .map_err(db_error)?;
                Ok((count, db.kv().get("k")?))
            })
            .await
            .unwrap();
        assert_eq!(count, MIGRATIONS.len() as i64);
        assert_eq!(value.as_deref(), Some("v"));
    }

    #[tokio::test]
    async fn a_failed_commit_rolls_back_and_leaves_no_transaction_open() {
        let store = Store::in_memory().await.unwrap();
        store
            .call(|db| {
                db.conn()
                    .execute_batch(
                        "CREATE TABLE p (id INTEGER PRIMARY KEY); \
                         CREATE TABLE c (pid INTEGER REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED);",
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        let result = store
            .transaction(|db| {
                db.kv().set("a", "1")?;
                db.conn()
                    .execute("INSERT INTO c (pid) VALUES (99)", [])
                    .map_err(db_error)?;
                Ok(())
            })
            .await;
        assert!(result.is_err(), "the deferred foreign key fails the COMMIT");
        let (open, value) = store
            .call(|db| Ok((!db.conn().is_autocommit(), db.kv().get("a")?)))
            .await
            .unwrap();
        assert!(!open, "no transaction is left open");
        assert_eq!(value, None, "nothing from the failed transaction is kept");
        store.call(|db| db.kv().set("b", "2")).await.unwrap();
        assert_eq!(
            store.call(|db| db.kv().get("b")).await.unwrap().as_deref(),
            Some("2")
        );
    }

    #[tokio::test]
    async fn a_panic_inside_a_call_does_not_brick_the_store() {
        let store = Store::in_memory().await.unwrap();
        let panicked: Result<()> = store
            .call(|db| {
                db.conn().execute_batch("BEGIN").map_err(db_error)?;
                db.kv().set("half", "written")?;
                panic!("a bug in a repository");
            })
            .await;
        assert!(panicked.is_err());
        store.call(|db| db.kv().set("k", "v")).await.unwrap();
        let (k, half) = store
            .call(|db| Ok((db.kv().get("k")?, db.kv().get("half")?)))
            .await
            .unwrap();
        assert_eq!(k.as_deref(), Some("v"));
        assert_eq!(
            half, None,
            "the panicking call's transaction was rolled back"
        );
    }

    #[tokio::test]
    async fn failed_transactions_roll_back() {
        let store = Store::in_memory().await.unwrap();
        let result: Result<()> = store
            .transaction(|db| {
                db.kv().set("a", "1")?;
                Err(buckle_core::error::user("nope", &[]))
            })
            .await;
        assert!(result.is_err());
        assert_eq!(store.call(|db| db.kv().get("a")).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_reader_neither_waits_for_a_writer_nor_sees_half_its_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("buckle.db")).await.unwrap();
        store.call(|db| db.kv().set("k", "before")).await.unwrap();
        let (wrote, writing) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let writer = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .transaction(move |db| {
                        db.kv().set("k", "after")?;
                        wrote.send(()).unwrap();
                        finished.recv().unwrap();
                        Ok(())
                    })
                    .await
            })
        };
        tokio::task::spawn_blocking(move || writing.recv().unwrap())
            .await
            .unwrap();
        let (version, read) = (store.version(), store.read(|db| db.kv().get("k")));
        let during = tokio::time::timeout(std::time::Duration::from_secs(10), read)
            .await
            .expect("the reader does not wait for the writer");
        assert_eq!(during.unwrap().as_deref(), Some("before"));

        finish.send(()).unwrap();
        writer.await.unwrap().unwrap();
        assert_eq!(
            store.read(|db| db.kv().get("k")).await.unwrap().as_deref(),
            Some("after")
        );
        assert!(store.version() > version, "a write moves the version on");
        let version = store.version();
        store.call(|db| db.kv().get("k")).await.unwrap();
        assert_eq!(store.version(), version, "a read does not");
    }

    #[rstest::rstest]
    #[tokio::test]
    async fn a_read_cannot_write(#[values(true, false)] on_disk: bool) {
        let dir = tempfile::tempdir().unwrap();
        let store = match on_disk {
            true => Store::open(&dir.path().join("buckle.db")).await.unwrap(),
            false => Store::in_memory().await.unwrap(),
        };
        assert!(store.read(|db| db.kv().set("k", "v")).await.is_err());
        store.call(|db| db.kv().set("k", "v")).await.unwrap();
        assert_eq!(
            store.read(|db| db.kv().get("k")).await.unwrap().as_deref(),
            Some("v")
        );
    }
}
