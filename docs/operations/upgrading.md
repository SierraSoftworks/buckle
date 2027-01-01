# Upgrading Buckle

Upgrade the server first, then the agents. Releases are on
[GitHub](https://github.com/SierraSoftworks/buckle/releases), with notes on anything that needs
attention.

## From 2.x to 3.0

Buckle 3 reads only the new [repository layout](../units/README.md), and Buckle 2 only the old one.
The repository moves by hand, in one commit.

### What changes

| In 2.x | In 3.0 |
|---|---|
| `modules/ID/module.yaml` | [`host/ID/unit.yaml`](../units/host.md), with `tasks`, `handlers` and `actions` under `spec` |
| `workloads/ID/workload.yaml` | [`nomad/ID/unit.yaml` or `kubernetes/ID/unit.yaml`](../units/clusters.md) |
| `stacks/ID/stack.yaml` | [`terraform/ID/unit.yaml`](../units/terraform.md) |
| `files/` of a module or a workload | beside `unit.yaml`; a stack's files were there already |
| `tags: [edge]` | `labels: { edge: true }`, read as `unit.labels.edge` |
| `terraform/X/`, shared by stacks | `terraform/_shared/X/`, read as `../_shared/X` |
| `fleet.clusters`, `fleet.runners` | [`fleet.targets`](../units/fleet.md#targets): `executors` is `served_by`, `nodes` is `hosts` |
| `fleet.stacks.state_key` | `fleet.state.key` |
| `trust` of a cluster | an entry of [`fleet.issuers`](../units/fleet.md#issuers), named in `served_by` |
| `hosts` of a secret or an identity | `allow`, over [`plugin.*`](../units/fleet.md#trust) |
| `host.*`, `cluster.*` / `module.*`, `workload.*` | [`target.*` / `unit.*`](../units/expressions.md#one-namespace-for-every-driver) |
| `stacks.NAME.outputs.KEY` | `units['terraform/NAME'].outputs.KEY`, in double quotes: `"{{ units['terraform/dns'].outputs.zone_id }}"` |
| `needs: [docker]`, `workload:web`, `stack:dns` | [`needs: [host/docker]`](../units/README.md#needs), `nomad/web`, `terraform/dns` |
| `removal: { policy: leave }`, or `cleanup`, `stop`, `destroy` | [`removal: keep`](../units/README.md#removal), or `remove`, `remove`, `purge` |

### The order

1. **Hold other merges**, Renovate's included, from the upgrade until the moved repository is in.
   Let the removals and the Terraform runs under way finish first.
2. **Upgrade the server**, then **the agents**, then **merge the moved repository**, in one sitting.
   A 2.x agent still connects, but only to be upgraded: its host needs you until it is. A 3.0 agent
   works with a 3.0 server alone. Nothing rolls out in between, and what runs keeps running, but an
   upgraded agent cannot read the old commit, so drift and health go unchecked until the new one is
   merged. A server that runs on its own fleet closes the rollout that upgraded it.
3. **See the first plan before it applies**: `approval: required` on the first phase of that commit.
4. **Going back** ends with the move: Buckle does not roll back to a commit in the old layout.

### Moving the repository

1. **List the work**: `buckle validate` of 3.0, run on the 2.x repository, names every file to move
   and every key and name to change, with its line.
2. **Move** the folders with `git mv`, and make the changes. Repeat until `validate` passes.
3. **Search** the repository for the old folder names in what Buckle does not read: CI, Renovate's
   file patterns, the README.
4. **Change nothing else** in that commit, comments inside deployed files included, and **remove no
   unit**: a `nomad`, `kubernetes` or `terraform` unit would stay where it runs, since the server
   cannot read the old commit to tell that it was there, and a host would undo its own at once.
5. **Check** the plan of its first rollout, waiting for approval: no changes. What Buckle stamps on
   jobs and objects, and what it remembers of each unit, keeps its name, so every unit is planned
   once more, to an empty plan. `buckle plan --config .` on a host shows less: it lacks the
   labels, secrets and outputs that the server holds.

### What the server holds itself

- **Clusters added on the Hosts page** keep their selectors as they were typed. Write those anew
  (`target.*` and `plugin.*`): until then they match nothing, and the server's log names them.
- **Keys learned from an executor** are learned again. Where an issuer gives `keys`, put the
  cluster's current ones in the moved repository, and for a cluster added on the Hosts page in its
  `trust` before the upgrade.
- **An executor inside a cluster** is refused between the upgrade and the merge, since who may serve
  the cluster is written in the repository. It connects by itself once that is read.
- **A Kubernetes steward lists the nodes**, which the role `view` leaves out: apply
  [`buckle-nodes`](../agent/server.md#identity) to each cluster.
- **The database** is rewritten on the first start, which needs free disk of about 2.3 times its
  size. The server snapshots it first and does not start the upgrade without one. What runs now and
  every run that changed something carry over.
- **Files of old revisions** go: those in use and the newest 20 stay, and their archives for 90 days.

## The server

1. **Back up `data_dir`.** It holds the database, Git clone, revisions and generated certificate.
2. **Pause or let finish** any running rollout. The controller resumes rollouts after a restart, but
   a quiet moment makes the upgrade easy to verify.
3. **Deploy the new version**: a new image tag (`ghcr.io/sierrasoftworks/buckle:<version>`), job
   version, or binary. Keep one instance; the database is single-writer.
4. **Check** that agents reconnect (the **Needs attention** bell) and that the server logs no
   migration errors.

```sh
docker run --rm -v buckle-data:/data -v "$PWD":/backup alpine \
  tar czf /backup/buckle-data-$(date +%F).tgz -C /data .
```

### Downgrading

A release that changes the database's schema keeps a snapshot of the database from before it does,
beside it in `data_dir` (`buckle.db.schema-N`; one is kept, the latest upgrade's, and removed once
it is seven days old, when it could no longer be restored).

- **Going back**: start the previous version. It finds the database at a schema it does not know,
  puts the snapshot back and sets the newer database aside (`buckle.db.schema-M.set-aside`). The
  audit log records it (`server.store.restored`).
- **What is lost**: whatever the newer version recorded since the upgrade. Agents report their
  state again when they reconnect.
- **When it refuses**: without a snapshot (it is removed after seven days), or with one more than
  seven days old, the previous version does not start and says what to do. Restore a backup, or
  copy the snapshot in place by hand to accept the loss.

### Retention

The server sweeps its database hourly and returns the space it frees to the file system.

- **Health**: a check is written when what it reads changes, and what it read before is kept 90 days.
- **Facts**: the latest report per target only.
- **Rollouts and runs**: after 90 days a finished rollout's plans and a run's outcome and step
  events are dropped; the rows and their summaries stay for as long as the target does (see
  [Removing a host](./hosts.md#removing-a-host)). What each unit last applied from keeps everything.

The first start of a release with this sweep compacts the database once (a `VACUUM`), which needs
free space for a copy of it.

### Readiness

`GET /readyz` answers `200` once the server can do its work (the database answers, the rollout
controller runs, the agent listener serves) and `503` naming what cannot. It needs no sign-in. Point
the scheduler's health check at it, so that a version that starts but cannot serve its fleet fails
its deployment.

### As a workload of its own fleet

The server can run as a [workload](../units/clusters.md) of a cluster it manages: its version is
then a line in Git, and an upgrade is a commit that rolls out like any other.

- **It knows its placement.** Buckle stamps the jobs it applies with their target and workload, and
  Nomad passes those to the task, so nothing is configured. Elsewhere, set `BUCKLE_SERVER_TARGET`
  and `BUCKLE_SERVER_WORKLOAD` in the server's environment.
- **It goes last and alone.** Applying that placement restarts the server, so a rollout moves it to
  the last phase and starts it once every other target has applied and baked. Nothing else starts
  while it is under way.
- **The server that comes up settles it.** The apply is never sent twice. The steward follows the
  deployment and its result reaches whichever server is up. A server that restarts while its
  placement bakes asks the steward to plan it again: nothing to change means the cluster runs the
  revision, anything else means an earlier version is back, so the placement fails and the rollout
  stops as `rollout.on_failure` says. A server whose database was put back by a
  [downgrade](#downgrading) fails the placement at once.

Let the scheduler undo a bad release by itself, with the readiness check deciding:

```hcl
group "buckle" {
  update {
    max_parallel = 1
    auto_revert  = true
  }

  service {
    name     = "buckle"
    port     = "http"
    provider = "nomad"

    check {
      type     = "http"
      path     = "/readyz"
      interval = "10s"
      timeout  = "3s"
    }
  }
}
```

With an `update` block the steward's apply follows the deployment, so the placement succeeds only
once the new server is ready, and fails when Nomad reverts it. The cluster's steward needs agents
that roll [placements](./rollouts.md#placements).

## Agents

Agents are upgraded from the server, one host at a time, without SSH. Set the version the fleet
should run in `server.yaml` (it defaults to the server's own):

```yaml
agents:
  desired_version: "2.3.1"
```

Hosts on another version are listed under the **Needs attention** bell. On each host's page,
**Upgrade agent…** offers the desired version (or any other):

<Screenshot name="host-upgrade" alt="The Upgrade agent dialog with the version to install" />

The agent downloads the release from GitHub, verifies its digest, swaps its binary once nothing
else is queued, and restarts into it. The host shows *upgrading to …* until it reconnects on the new
version, or *upgrade failed*.

Upgrade a canary host first, the same way changes go through phases. Raise
`agents.minimum_agent_version` only once every host is upgraded: the server refuses older agents.

## Standalone hosts

Without a server, update the binary in place:

```sh
sudo buckle update            # the latest release
sudo buckle update --to 2.3.1 # a specific one
```

See [`buckle update`](../agent/maintenance.md#update). Re-run `buckle up` afterwards if the binary moved, so the service runs the new path.
