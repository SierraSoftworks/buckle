# Units

A unit is one thing the repository describes: a concern of a host (Nomad, the firewall), what a
cluster runs, a Terraform root module. It lives in the folder `DRIVER/ID/`, and that path is its
name everywhere.

<FileTree>

- buckle.yaml
- host/
    - docker/
        - unit.yaml
        - daemon.json.j2
- nomad/
    - grafana/
        - unit.yaml
        - grafana.nomad.hcl.j2
- kubernetes/
    - ingress/
        - unit.yaml
        - traefik.yaml
- terraform/
    - _shared/
        - record/
            - main.tf
    - dns/
        - unit.yaml
        - main.tf

</FileTree>

| Driver | Applies to | Its `spec` |
|---|---|---|
| `host` | the hosts an agent runs on | [tasks, handlers and actions](./host.md) |
| `nomad`, `kubernetes` | the clusters in [`fleet.targets`](./fleet.md#targets) | [the resources to register](./clusters.md) |
| `terraform` | the `terraform` targets in `fleet.targets` | [the process OpenTofu runs in](./terraform.md) |
| a [plugin's](./plugins.md) | the targets in `fleet.targets` that name it | the plugin's own |

The unit's own files sit beside its `unit.yaml`, in any folders below it. Folders
that start with `.` and a folder called `_shared/` are not units; `terraform/_shared/` holds the
modules that several `terraform` units use.

A unit's name is its path, `nomad/grafana`, wherever one is asked for. The commands that run on a
host take a host unit's id alone too: `buckle health --unit docker`.

## unit.yaml

```yaml
# nomad/grafana/unit.yaml
description: Dashboards
labels: { tier: web }
when: 'target.labels.site == "home"'
needs: [host/docker, nomad/postgres, terraform/dns]
vars: { version: "12.3" }
approval: if_destructive
bake: 5m
health:
  - http: { url: 'https://grafana.example.com/api/health' }
spec:                                    # the driver's own keys
  namespace: monitoring
  resources:
    - grafana.nomad.hcl.j2
```

These keys are the same for every driver. Unknown keys are refused, so a typo is an error that
names the file and the key.

| Key | Description |
|---|---|
| `description` | One line, shown in plans and the UI. |
| `labels` | Strings, numbers or booleans, read as `unit.labels.*` by [selectors](./expressions.md) and templates. |
| `when` | A [selector](./expressions.md) over `target.*` choosing which of the driver's targets the unit applies to. Absent: all of them. |
| `needs` | What must be in place [first](#needs). |
| `vars` | Defaults for the unit's [variables](./fleet.md#vars); every fleet overlay overrides them. |
| `approval` | When a plan that changes the unit waits for an operator: `auto` (the default), `if_destructive` or `required`. The stricter of this and the [phase's](./fleet.md#rollout) holds. |
| `parallel` | How many targets running the unit a rollout changes at once, across phases: a count or a percentage of them. Absent: only the phase's `parallel` applies. Not for `terraform`. |
| `max_failures` | Failed targets (a count or a percentage of those running the unit) a rollout tolerates before it starts no others and blocks what needs the unit. Default `0`. Not for `terraform`. |
| `bake` | How long a rollout watches a target whose run changed the unit, holding its `parallel` slot and what `needs` it ([Bake and promote](../operations/rollouts.md#_4-bake-and-promote)). Absent: until one passing reading. |
| `health` | [Checks](./health.md) beside the driver's own. Not for units of a [plugin](./plugins.md). |
| `removal` | What becomes of what the unit made once it leaves the repository or stops selecting a target: `remove`, `keep` or `purge` ([below](#removal)). |
| `drift.every` | How often the unit is compared with what exists, at least `1m`. A `terraform` unit is by itself (default `24h`). The others are as often as their target is, so this can only make it sooner, and for the whole target: a host by its agent's `drift.interval`, a cluster by its `watch.drift`. |
| `drift.approval` | When [drift](#drift) is put back without asking: `required` (the default, never), `if_destructive` or `auto`. |
| `spec` | The driver's own keys. |

## Drift

What was changed outside Buckle since a unit was applied. Buckle compares, reports it on the
target's page, and leaves it alone until someone
[repairs](../operations/rollouts.md#repair-what-drifted) it. A unit that should always be put back
says so:

```yaml
drift:
  approval: auto       # if_destructive: unless that would delete or replace something
```

Without asking, a unit is put back at most once an hour on a cluster, and on every drift pass on a
host.

- **The mark is the last check's.** It clears when a check finds the unit as configured again, or an
  apply of it succeeds.
- **A label or a secret changed in Buckle** shows as drift too, since the target no longer has what
  the configuration gives it. A `terraform` unit sees a changed secret at its own check only.
- **Not drift**: a step that runs every time, and a cluster's unit that is still on another revision.

## Needs

A need is a unit's path, or a group of targets:

| `needs` | Waits for |
|---|---|
| `DRIVER/ID` | That unit: where it runs on the same target or its cluster's hosts, else on every target that runs it. |
| `DRIVER/ID@TARGET` | A `nomad` or `kubernetes` unit on one target. |
| `group:NAME` | Every member of a fleet [group](./fleet.md#groups). |

- **Across drivers**: a Nomad unit may need a host unit, which may need a Terraform unit. The
  needed target applies and bakes first ([Order inside a phase](../operations/rollouts.md#order-inside-a-phase)).
- **Reading is needing**: a unit that reads another's [outputs](./terraform.md#outputs) waits for
  it without listing it.
- **No cycles**: `buckle validate` names the units of one.

A target can have `needs` too: every unit on it waits for those
([targets](./fleet.md#targets)).

## Removal

| `removal` | `host` | `nomad`, `kubernetes` | `terraform` | a [plugin's](./plugins.md) |
|---|---|---|---|---|
| `remove` | undoes what each task made (default) | stops what runs and keeps its data (default) | refused, as it does not say what becomes of the resources | the plugin removes what it made (default) |
| `keep` | leaves everything | leaves everything | leaves the resources and archives the state (default) | leaves everything, without asking the plugin |
| `purge` | refused, as a task has no data of its own | removes the data too | destroys the resources, once approved | refused |

Removals are listed in every plan. A unit whose `when` cannot be decided (it reads a fact that has
never been collected) is left alone, never treated as unselected.
