# Managing hosts

**Targets** lists everything Buckle acts on, with its state: pick **Host** among the drivers for the
hosts alone, filter by state, or search by name, label or group. **Plugins**, beside it, lists the
agents with the drivers each offers and what it serves. Click a row to open it.

<Screenshot name="targets-list" alt="The Targets page: hosts, clusters and Terraform targets in one table, each with its state" />

## The host page

The host page shows its summary (platform, agent version, applied revision, groups and, for a
host the server authenticated over the tailnet, its [verified tags](../units/fleet.md#trust)),
operator notes, labels, health checks, drift and its latest run. Its actions are at the top right.

<Screenshot name="host-actions" alt="A host's page header with its Pause, Upgrade agent and Remove actions" />

| Action | What it does |
|---|---|
| **Approve registration…** | Admits a pending host ([Bootstrapping](./bootstrapping.md#_2-approve-the-registration)). |
| **Pause…** / **Resume** | A paused host stays in the fleet but is excluded from rollouts and drift correction until resumed. |
| **Upgrade agent…** | Installs another agent release ([Upgrading](./upgrading.md#agents)). |
| **Actions** | Runs one of the [actions](../units/host.md#actions) its units declare (a cluster's [too](../units/clusters.md#actions)); each unit's head in Health and Blueprint offers its own. |
| **Remove…** | Removes the host and its history from the server. |

An action runs at once, or asks for a reason first when it is declared with `confirm: true`. It
is refused while the host applies in a rollout, while it is paused or offline, and while another
action runs there. Its run appears under **Recent runs**, marked as an action, and the audit log
records who ran it and why. To run an action on many hosts at once, through the rollout phases, use
[Run action…](rollouts.md#action-rollouts) on **Targets**.

Pause a host before maintenance that Buckle would otherwise undo, such as a manual hotfix you are
testing, and resume it afterwards.

## Suspending a unit

Suspend is Pause with a narrower scope: one unit on one host or cluster, while the rest of the target carries on. It always asks for a note, shown with the suspended
unit and kept in the audit log.

Each unit's row on a target's page offers **Suspend…**, as does each target's row on the unit's. It asks for the reason and, if you like, a day to
look at it again. The row then reads **suspended** with the reason, who suspended it and when,
and offers only **Resume…**.

<Screenshot name="host-suspend" alt="The Suspend dialog for one unit of a host: its reason and an optional review day" />

**Overview** lists everything suspended across the fleet, the units due a review first, each
linked to where it is resumed.

<Screenshot name="overview-suspended" alt="The overview's Suspended panel: one unit with its reason, who suspended it and its review day" />

The API does the same for one unit or many:

```sh
jar=$(mktemp); token=$(curl -s -c "$jar" "$BUCKLE/api/v1/csrf" | jq -r .token)
curl -b "$jar" -H "x-csrf-token: $token" "$BUCKLE/api/v1/units/suspend" --json '{
  "selector": "target.id == \"nomad-public\"", "workload": true,
  "note": "CVE in the ingress image", "review_at": "2026-12-01T09:00:00Z"
}'
curl -b "$jar" -H "x-csrf-token: $token" "$BUCKLE/api/v1/units/resume" --json '{
  "target": "edge-1", "unit": "host/cloudflared", "note": "patched"
}'
```

* **Scope.** `target` names one host or cluster, or `selector` picks them (on a cluster each unit is read by
  itself, so `unit.*` works). `unit` names the unit by its path;
  without it, `"workload": true` takes every unit of the clusters matched. The response
  lists each unit with the run of its hook, or why it was left as it was.
* **While suspended.** Rollouts, repairs, local rollback and every action leave the
  unit alone, and a scheduled action waits for it or skips the run saying so. Its checks read
  `paused` and fail nothing. A unit's [`@suspend`](../units/host.md#suspend-and-resume-hooks)
  runs once the pause is in place; on a cluster the unit's jobs are stopped.
* **Resuming.** A unit's `@resume` runs first, and the pause lifts when it succeeded. The
  host's next drift pass then brings the unit to the applied revision; on a cluster it rejoins the stable
  revision's stragglers stage, under that stage's approval policy.
* **Limits.** The agent (a cluster's steward) keeps the pause, so it has to be connected and
  announce `unit_pause`, and the unit must not be changing in a rollout. `review_at` only puts
  the unit on the attention list once it has passed. `GET /api/v1/units/paused` lists what is
  suspended.

## Labels

Operator labels win over the labels the agent reports, and decide the host's groups and the
rollout phase it falls into. A [reserved label](../units/fleet.md#trust) is the operator's alone:
it has a row of its own under **Reserved**, where its value can change but not go, and the
agent's own value is ignored (and shown when it differs). The editor previews the result as you type.

<Screenshot name="host-labels" alt="The labels editor and its preview of phase and groups" />

Labels are the place for placement (`canary=true`, `site=cloud`); host-specific values belong in
[vars](../units/fleet.md). A change applies to the next rollout, never to one in flight.

## Drift

Every `drift.interval` the agent re-plans the revision it applied. Anything that changed outside
Buckle (a hand-edited file, a stopped service) is drift, listed on the host page with its diff.

<Screenshot name="host-drift" alt="The drift panel listing what differs from the applied revision, with diffs" />

It stays as it is until someone acts on it:

* **Put it back** with **Repair…**, for one unit or the whole target. It starts a
  [repair](./rollouts.md#repair-what-drifted), which shows its plan and waits for approval. A unit
  with [`drift.approval: auto`](../units/README.md#drift) is put back without asking.
* **Keep it** by putting the change in the configuration. Until then, the next commit that changes
  the unit puts the old value back, as its plan shows.

On the host itself, [`sudo buckle apply`](../agent/local.md#on-a-host-with-an-agent) repairs it by
hand; its run appears under **Recent runs** marked `local` with the user who ran it, and never replaces
the host's latest apply in the Units card.

**Check drift** (host and cluster page heads) runs that pass now instead of waiting for the timer;
**Drift checked** in the summary moves when its report arrives. A cluster is checked by its steward;
a unit's page checks every target it is on, and each row there its own.

## Health

**Health** lists each applied unit's checks with their latest result. A required check that fails
for longer than `settle` makes the host unhealthy, which holds it at the next rollout's baseline
(`health.baseline: hold`). The checks and their options are in [Health checks](../units/health.md).

## Removing a host

A host's history is kept for as long as the host is listed, though plans and run results go after
90 days. **Remove…** deletes the host and everything recorded about it: its state, changes, plans,
runs and health. The audit log keeps who removed it. The host's name must be typed to confirm, and
it cannot be undone.

Nothing on the host changes, so uninstall the agent first (or wipe the machine). One that connects
again registers as a new host.

To retire a host cleanly, skip or wait out any rollout it is in, stop and remove its agent, then
remove it.
