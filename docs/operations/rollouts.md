# Rolling out changes

A commit on the watched branch becomes a **revision**, and a valid revision becomes a **rollout**
that moves through the phases in `buckle.yaml` ([The fleet](../units/fleet.md#rollout)).

```text
commit ─▶ revision ─▶ plans ─▶ phase 1 ─gate─▶ phase 2 ─gate─▶ … ─▶ stragglers ─▶ stable
            │ invalid: rejected, nothing rolls out
```

## 1. Push a commit

The server sees it within `source.git.poll`, or at once with a webhook to
`/api/v1/webhooks/source`. **Rollouts** lists every commit it has seen, each with how its rollout is going. A commit whose files do not
parse, or whose units, phases, secret references or templates do not check out, is **rejected**
with the errors, and nothing rolls out.

Operators' [actions](#action-rollouts) stand between the commits, shaped like them, by when they
ran: who ran which action where, how it went and how long it took. The head's toggle shows
**All**, only the **Repo**'s commits, or only the **Actions**.

<Screenshot name="rollouts-list" alt="Rollouts: a running commit, an action run on one host, a rejected commit with its validation errors, and an action rollout" />

Run `buckle validate` in CI so that a rejection is a failed check on a pull request rather than a
surprise after merging.

### Start a rollout by hand

With `rollout.trigger: manual`, or to re-run a revision, use **Start rollout…** on its row in
Rollouts. A revision that arrives while another rollout is running waits for it or replaces it,
according to `rollout.supersede`.

### Repair what drifted

A rollout plans only the units its commit changed, and those that a new label has since given to a
target, changed there or taken from it. What was changed outside Buckle elsewhere stays as it is. **Repair…** puts it back to the stable revision:

- **Where.** On the **Drift** panel of a target for one unit or all of it, on a unit's page for every
  target it drifted on or on one of its rows for that target, and on
  the stable revision's row for everything. `POST /api/v1/repairs` takes the same scope:
  `{"target": "pi-1", "units": ["host/sysctl"]}`, without `units` all of the target, `{}` everything.
- **What it asks.** Each target shows what would change and waits for approval, unless the unit's
  [`drift.approval`](../units/README.md#drift) allows it. The phases' own approvals do not apply;
  their order, `parallel` and bakes do.
- **Beside other rollouts.** It starts when none is under way, and a new commit takes over from it:
  what is being applied finishes, the rest stays as it was. It has nothing to roll back to: pause or abort it instead.

## 2. Watch the pipeline

Every targeted agent sends a plan, then each phase applies in waves of `parallel` hosts. The
pipeline shows each phase as a stage of blocks: its hosts first, then its
[`terraform`](../units/terraform.md) units, then each cluster's units, under a heading. A block shows its
state alone, whatever it stands for, also when its plan changes nothing or it is a `terraform` unit with
nothing new to plan (the stage counts those). One waiting for an earlier step, a need or its
cluster's steward is hollow and says what it waits for on hover. An approval gate sits before each
stage that needs one: approved, needs approval, or waiting. The health check between stages is drawn
only when it holds the rollout (paused).

<Screenshot name="rollout-pipeline" alt="The rollout pipeline: stages with a block per host, and the gates between them" />

A host's way through a phase:

| State | Meaning |
|---|---|
| plan pending, planned | The agent has not yet sent its plan, or has. |
| held | Unhealthy before its wave, with `health.baseline: hold`: waits for an operator to force or skip it. |
| applying | Applying its plan now. |
| rebooting | Applied, and rebooting for a [`system.reboot`](../units/tasks/system.md#system-reboot); fails if not back within its `timeout`. |
| baking | Applied (and back from any reboot); its health checks repeat for its bake (see below). |
| healthy | Passed its bake. |
| failed | The apply failed, or a required check failed for longer than `settle`. |
| rolled back | Back on the stable revision. |
| skipped | Excluded by an operator; converges later. |

A phase that exceeds `max_failures` stops according to `rollout.on_failure`; see
[Recovering from failures](./recovery.md).

### Placements

A cluster is rolled out one **placement** at a time: each unit the revision selects on it
is a row of its own (`cluster/workload`), planned, applied and baked on its own through
the cluster's steward, and placed in the first phase whose selector matches the unit (`unit.*`) and
its cluster (`target.*`). A phase
selecting `'true'` takes the placements no earlier phase named. A unit the cluster's applied
revision ran that the new revision no longer selects there is a **removal** placement: it removes
what the unit owned, after the placements that needed it (by the applied revision's `needs`),
in the latest of their phases. The cluster is on the revision once every placement is
(`rollout.target.converged`).

While a connected host that could serve a cluster runs an agent that predates placements,
the cluster is rolled as one row, as before: one plan covering every unit, one apply.

The placement that runs the Buckle server itself is the exception to its labels: it joins the last
phase and starts once every other target has applied and baked, since applying it restarts the
server ([upgrading the server as a unit](./upgrading.md#as-a-unit-of-its-own-fleet)).

### Order inside a phase

Within a phase, order comes from `needs`, target by target: a target starts as soon as everything
it needs has applied and baked, and a slot of the phase's `parallel` is free. There are no
barriers between layers, so a phase can be dense (many groups of hosts, a handful of ordering
rules) and the targets nothing holds back fill the slots the waiting ones leave.

| A `needs` entry | Waits for |
|---|---|
| a `host` unit the host runs | nothing in the rollout: the agent orders the host's own units |
| a `host` unit the host does not run | that unit on every host that runs it |
| `group:NAME` | every member of that fleet [group](../units/fleet.md#groups), fleet-wide. A member never waits for its own group. |
| `nomad/NAME` or `kubernetes/NAME` (on a `host` unit) | its placement on the cluster the host is a machine of, else on every cluster that runs it |
| `nomad/NAME` or `kubernetes/NAME` (on another such unit) | its placement on the same cluster, else on every cluster that runs it |
| `nomad/NAME@CLUSTER` | that one placement |
| `host/NAME` (on a unit of a cluster or a `terraform` target) | that unit on the target's own machines, else on every host that runs it |
| `terraform/NAME`, or an output of one | that [stack](../units/terraform.md#rolling-out) |

A host waits **whole**: all of its units apply in one run once every need of every unit is
met. Only a host that a cycle runs through is **split** (two hosts that each serve the other, a
node whose units sit on both sides of a cluster's). Its first run applies every unit whose
needs are met, the rest follow in later runs, and it shows as pending with what it waits for in
between. A cycle no split resolves (two units that need each other across hosts) refuses the
rollout, naming the cycle.

**Limits.** `parallel` on a [unit](../units/README.md#unit-yaml) caps how many targets that run it change at once across the
whole rollout, as a count or a percentage of them, on top of the phase's `parallel`:

```yaml
# host/ceph/unit.yaml
parallel: 1            # one Ceph host at a time, whatever the phase allows
# host/k3s-agent/unit.yaml
needs: [host/base, 'group:k3s-server']
parallel: 50%
```

Targets under no limit take the slots a limited unit cannot use. Where several could start, the
one with the longest chain of dependents goes first, then the one whose limit has the longest
queue. A target whose plan changes nothing counts against no limit.

While a limit is in use, has targets queued or has a failure charged to it, the unit
says so under **Changes** on the rollout page: how many of its places are in flight, how many a
failed target holds and how many targets queue behind it. `GET /api/v1/rollouts/{id}` carries the same as `limits`.

**Failures.** A failed target keeps its place in its limits, blocks what needs it, and by default
stops further targets that run the unit that failed (`max_failures: 0`). Raise
`max_failures` on the unit (a count or a percentage of its targets) to let that many
fail and the rest carry on; their dependents then miss the phase rather than block. The failure
is charged to the unit whose task or check failed, or to what the plan changed when that cannot
be told. The phase's own `max_failures` counts every failure as before. When nothing is running
and what remains waits on a failure, the rollout pauses naming it: retry or skip the failed
target, then resume. Under `on_failure: continue` the blocked targets miss the phase instead.

**Needs outside the phase.** A need on a target in a **later phase** (or one no phase selects)
cannot wait for it. `buckle validate` warns about such `needs` of a cluster's unit; the target starts only
when what it needs is already running (a placement applied and healthy, a host connected), and
otherwise misses its phase and converges in the stragglers stage. Under
`rollout.dependencies.across_phases: refuse` the revision is rejected instead, and a target whose
need turns out not to be running fails. A needed host that is **offline** holds its dependents the
same way, unless the need names several hosts (a group, a unit on other hosts) and at least one
of them made it: redundancy is assumed.

Every target is planned when the rollout starts, as a **preview** where it has to wait (later
phases, anything with a need outside its own host), and planned again when it starts, since it
depends on what came before. The fresh plan is what applies: one matching what the phase's
approval covered goes ahead, one that changed is marked *changed since preview* (audit
`rollout.target.plan_drifted`) and needs approval again under `approval: required` (or
`if_destructive` when destructive); auto phases apply it. A cluster with no free steward at the
start, or whose preview fails (something it needs provides what the plan reads), stays unplanned
until it starts. A split host's later runs are planned when they start. A cluster with no
connected host matching its `served_by` selector reads *No agent can run it yet*. After the
disconnect grace the rollout **pauses** if a later phase would go by what ran there, as for a cluster
that is [not ready](../units/fleet.md#machines-and-readiness), or if nothing else was applied. Otherwise
the unit misses its phase, like an offline host, and converges in the stragglers stage once an agent
appears.

Agents older than the release that added `group:` needs cannot plan a revision whose units use
them, or need a unit their host does not run; such a host fails with a note to upgrade its
agent. Upgrade the fleet's agents one revision before the first such `needs`.

## 3. Review and approve

A phase with `approval: required` (or `if_destructive`, when a plan removes or deletes something)
waits at its gate. The rollout's **Changes** section lists the units it changes, each
with how far it is and what it waits on. Open one to see:

- **What changes**: each resource it changes, with its diff, and what the plan warns of. A failure
  comes first, with what it stops and a **Retry**. Where a template put a host value that differs per
  host, it reads as a placeholder such as `«fact:target.id»`; hover it for the hosts' values. A `terraform` unit
  lists the resources it creates, updates, replaces and deletes, by address.
- **Progress**: how far each target is through those changes, and its health. Open one to see
  where each resource stands.
- **In the pipeline**: its targets stand out from the rest.

<Screenshot name="rollout-changes" alt="The Changes section: the units that change with their progress, and beside them the open one with its failure and diffs" />

Hover a block in the pipeline for one target: why it stands where it does, how far it is through what
it changes, and its actions. Click it to open its timeline and run report under **Changes**.

<Screenshot name="rollout-card" alt="A failed host's card beside its stage in the pipeline: the error, what to fix, its units and its actions" />

Secrets never appear in a plan: a rotated secret shows as a token such as
`«secret:nomad_server@3f9a»`, and a template that uses it as the lines it changes.

Approve from the **Approve…** button at the top right of the rollout, or the split button of the
overview's latest rollout card. It is disabled until every phase before it has finished, so an
approval is never given blind. The dialog names the hosts and units, the destructive steps, the plan's
warnings, the hosts without a plan yet and the plan digests it binds; destructive steps must be acknowledged first, and the note goes
into the audit log.

A `terraform` unit can also be approved alone, with **Approve…** where its plan is open under **Changes**; the
rest of its phase goes on waiting.

<Screenshot name="rollout-approve" alt="The approval dialog with its summary, destructive-step acknowledgement and audit note" />

An approval binds the plans' digests: an agent refuses to apply any other plan, and a host whose
plan changes after approval (its facts changed, say) asks again. The server refuses an approval
while an earlier phase is still running.

To refuse the plans instead, **Reject…** ends the rollout with your reason. Hosts updated in
earlier phases keep the new revision.

## 4. Bake and promote

Two independent bakes follow an apply:

- **The target's bake** follows what its run changed, and frees its `parallel` slot (and whatever
  `needs` it) when it passes.
- **The phase's `bake`** is a window counted from the phase's last apply of a target it changed,
  overlapping the targets' own bakes. The next phase starts once it has passed and every updated
  target passes the health gate.

```yaml
# host/nomad/unit.yaml
bake: 15m   # a run that changed nomad bakes for 15m
```

| The run changed | The target bakes for |
|---|---|
| nothing | no time: it is healthy as soon as its result arrives |
| units without their own `bake` | one health reading after the apply |
| a unit with a `bake` | the longest such `bake` (the row names the unit) |

A failing required check is followed through `settle` either way. So a phase whose targets all come
out unchanged moves on at once, low-risk changes move through a phase as fast as `parallel`
allows, and risky units hold their slots as long as they need while the phase's window soaks the
whole phase. **Expedite all…** in the menu of a baking target ends its phase's window as well as the
phase's bakes.

### Draining nodes

On a node of a cluster with [`maintenance`](../units/fleet.md#node-maintenance), a run that
disrupts the node (it reboots the host, or changes a unit marked `disrupts: node`) goes like
this:

1. **Baseline**: the host's checks are read first, as for any host. A host held at baseline is
   never drained.
2. **Drain**: the row shows as applying while the cluster's steward reads the node, takes it out of
   scheduling and the scheduler moves its work (`rollout.host.drained` on the timeline). The Apply
   is sent only then. A node already out of scheduling before the rollout, or one the scheduler
   does not know, is applied as it is and left so (`rollout.host.drain_skipped`).
3. **Apply, reboot, bake**: as for any host, including waiting for the reboot to come back. The
   node takes no work meanwhile.
4. **Undrain**: once the bake has passed, the row shows as baking while the steward hands the node
   back (`rollout.host.undrained`); only then is the host healthy and its slot free.

The row's `nodes` (in `GET /api/v1/rollouts/{id}`) say which cluster, why the run disrupts it, and
where the node is: `draining`, `drained`, `undraining`, `undrained`, `left_drained` or
`unmanaged`.

- **A failed drain**: one the steward refuses, or that is not done within the cluster's `deadline`
  and two minutes, fails the host before anything is applied, against the phase's
  `max_failures`. A node it took out of scheduling goes back.
- **A failed run**: a host whose apply, reboot or bake fails leaves its node out of scheduling
  (`rollout.host.node_left_drained`; the failed host's attention item says so). Retrying the host
  hands it back once the retry is healthy, and so does rolling the host back. Skipping it leaves
  the node drained: hand it back on the scheduler (`nomad node eligibility -enable`,
  `kubectl uncordon`).
- **Nothing applied**: a host skipped (or failed) before its Apply went out, and a rollout paused
  while the host drained, hand the node back at once; a paused host drains again when it resumes.
- **One at a time**: the drain is part of the host's run, so it holds the host's `parallel` slot
  from the drain to the undrain, and a phase with `parallel: 1` never has two nodes out at once.
  `bake` and `settle` work as for any host, while the node is still out; a unit's `bake` (or a
  phase's) is no longer needed to keep the next node from going down while this one's work moves
  back, so keep it to what the checks need.
- **Action rollouts**: an action that reboots (its task is a `system.reboot`, or it notifies a
  reboot handler) or belongs to a unit marked `disrupts: node` drains the node around it the same
  way, and so does a schedule rolling it out.

When the last phase completes, the revision is **promoted** to stable: it is what new hosts get and
what a rollback returns to. Hosts that missed their phase (offline, held or skipped) converge in the
**stragglers** stage, `stragglers.parallel` at a time.

A target that appears while the rollout runs (a host that connects enrolled and approved, a
cluster created through the API) joins the phase its selector names if the rollout has not reached
that phase yet, or a cluster in that phase is still not ready, and is planned and approved with it.
One whose phase is already running otherwise, or over, waits for the stragglers stage. A running rollout has first call on such a host: the stable
revision's stragglers stage takes it only when no phase does.

## Pausing

**Pause** in the split button's menu stops anything new from starting, also where a rollout would go
on by itself once a cluster is ready; hosts mid-apply finish their apply. The rollout's face then
offers **Resume**.

<Screenshot name="rollout-paused" alt="A paused rollout with Resume, Roll back and Abort in its menu" />

Pause before investigating anything surprising: it costs nothing, and every other decision is still
available from a paused rollout.

## Action rollouts

**Run action…** on **Targets** runs one unit's [action](../units/host.md#actions)
across the fleet as a rollout: pick the action, and optionally narrow its hosts with a selector
(`target.labels.role == "web"`). The actions of a unit on clusters roll out from the
unit's own page: its head runs one across every cluster the unit is on (each target's row keeps
its own, which runs on that cluster at once). The
rollout follows the stable revision's phases as a revision's
would, with the same approvals, waves of `parallel`, baseline and bake checks, failure budgets,
pause and abort, and reboots. The action's unit keeps its `parallel`, `max_failures`
and `needs` too ([Order inside a phase](#order-inside-a-phase)): each target runs the action once,
after what its unit needs on other targets, so a nightly reboot under `parallel: 1` takes one
Ceph host at a time. Needs that form a cycle are dropped for an action rollout (audit
`rollout.needs.cycle`) rather than refusing it.

- **Targets**: every active target whose applied revision offers the action and that the selector
  matches, frozen when the rollout starts. Each runs the action from the revision it runs.
- **On clusters**: a unit's action moves each cluster as that unit's placement, one row per
  cluster, phased by `unit.*` and the cluster's `target.*` as a revision's placement
  would be. Through the API (`POST /api/v1/rollouts` with `workload: true`) the selector sees the
  placement too: `unit.labels.tier == "web"` picks the clusters running such a unit.
- **Approval**: every target has the same plan (the action), so one approval covers a phase. An
  `if_destructive` phase asks for one when the action is declared with `confirm: true`.
- **Ending**: the rollout completes without promoting anything, and has no stragglers stage. It
  cannot be rolled back; a failed target is retried, skipped or left, and the rollout aborted.

An action rollout starts only while no other rollout is under way. A revision rollout started
during one waits for it (or replaces it, under `supersede: replace`).

Action rollouts, and actions run on one target from its page, appear on the Rollouts timeline
between the commits (`GET /api/v1/actions/runs` lists the one-off runs across the fleet).

## Scheduled actions

A file under `schedules/` rolls an action out on a cron schedule, as **Run action…** would. The
file's name is the schedule's.

```yaml
# schedules/weekly-upgrades.yaml
description: Upgrade the home hosts' packages early every Sunday.
cron: "0 4 * * SUN"          # five fields, six with seconds, or @daily, @weekly, ...
timezone: Europe/London       # IANA zone; UTC when absent
unit: host/packages           # or `nomad/grafana`, for an action on clusters
action: upgrade-reboot
select: 'target.groups contains "home"'   # optional, as Run action…'s selector
approval: auto                # phases (default) | auto
window: 2h                    # how late it may start; 1h when absent
note: Weekly package upgrades # audit note, required for a `confirm: true` action
```

- **Revision**: the stable revision's schedules run, so a new or changed one takes effect once
  its commit has rolled out. Validation checks the expression, the zone, and that the unit
  declares the action.
- **Approval**: `phases` waits wherever a phase asks for approval, as an operator's rollout
  would; `auto` lets every phase go ahead unattended (the commit declaring it is the sign-off).
- **Busy fleet**: an occurrence that finds a rollout under way waits for it, for up to `window`,
  then is skipped. After the server was down, only the latest occurrence starts, and only within
  its window. A schedule never starts an occurrence due before the server first saw it.

The **Schedules** page lists each schedule with when it fires next and how its latest run went;
a schedule's page shows the targets it picks (with their result in its latest run) and every
run it started or skipped (`GET /api/v1/schedules`, `GET /api/v1/schedules/{name}`). Their
rollouts appear on the Rollouts timeline with an alarm clock, named by their schedule, beneath
each schedule's next run.
