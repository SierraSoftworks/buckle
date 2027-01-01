# Nomad and Kubernetes

A `nomad` or `kubernetes` unit is one thing a cluster runs: one or more Nomad jobs with their
volumes, variables and policies, or a set of Kubernetes manifests with their secrets. It applies to
the clusters in [`fleet.targets`](./fleet.md#targets), which Buckle reaches through the cluster's
[steward](./fleet.md#stewards). The UI calls these units **workloads**, and one of them on one
cluster a *placement*.

```yaml
# nomad/paste/unit.yaml
description: The paste service and its volume.
labels: { tier: canary, web: true }
when: 'target.labels.site == "home"'
needs: [host/docker, nomad/traefik]
vars:
  version: "1.4"
health:
  - http: { url: 'https://paste.example.com/healthz' }
spec:
  namespace: apps
  resources:                                        # applied in this order
    - paste.volume.hcl                              # kind from the suffix: a volume
    - secret: nomad/jobs/paste                      # a Nomad variable at that path
      items: { db_password: '{{ secrets.PASTE_DB }}' }
    - { file: paste.policy.hcl, attach: { job: paste } }
    - { config: nomad/jobs/paste, files: [config.yaml] }   # files as items of that variable
    - { file: paste.nomad.hcl.j2, live_vars: [version], ignore: ['Meta[autoupdate.*]'] }
    - paste-cleanup.nomad.hcl                       # a second job
  restart_on: [nomad/jobs/paste]
```

The [shared keys](./README.md#unit-yaml) say where and when. On Nomad, a `vars` entry that a job
declares a `variable` for becomes its HCL2 variable; fleet overlays reach every target, and Nomad
refuses undeclared ones.

## spec

| Key | Description |
|---|---|
| `resources` | The objects the unit consists of, applied in list order and removed in reverse ([below](#resources)). |
| `namespace` | The namespace they live in, created if missing. Absent: the scheduler's default. Required on a [scoped target](./fleet.md#scoped-targets), which cannot create it: a unit on the cluster itself does. |
| `files` | Files passed to every job as string variables, by variable name (`files: { app_config: config.yaml }`, read as `var.app_config`); see [config files](#config-files). |
| `timeouts` | How long an apply waits on the scheduler: `placement` for a placement it cannot make yet (default `5m`; on Nomad a blocked evaluation, such as a static port the old allocation still holds; on Kubernetes a controller's pods left unschedulable) and `rollout` for the whole deployment (default `1h`; on Kubernetes the Deployment, StatefulSet or DaemonSet rollout; the job's `progress_deadline` or the Deployment's `progressDeadlineSeconds` usually ends it first). |
| `restart_on` | Resources (by file or secret name) whose change restarts the jobs even when their specs did not change. Accepted, and not acted on yet. |
| `actions` | Extra [actions](#actions) beside the implicit ones. |

## Resources

Each entry is a file beside `unit.yaml`, or an inline set of items. A bare file name is enough when
its suffix says what it is; `kind:` says it otherwise. Entries apply top to bottom, so entities
come before the jobs that use them; `buckle validate` warns when a job precedes a volume, variable
or policy of the same unit, and rejects an object listed twice. Several jobs may share one
unit: each is planned, deployed and health checked on its own, and all share the unit's
`vars`, `files` and `removal`.

| Kind | Suffix | Entry fields | Scheduler |
|---|---|---|---|
| `job` | `*.nomad.hcl`, `*.job.hcl` | `file`, `files`, `live_vars`, `ignore` | Nomad |
| `volume` | `*.volume.hcl` | `file` (dynamic host volumes and CSI volumes, created once by name) | Nomad |
| `policy` | `*.policy.hcl` | `file`, `attach` (a job, group or task), `name` (default: the file stem) | Nomad |
| `namespace`, `node_pool`, `quota` | `*.namespace.hcl`, `*.pool.hcl`, `*.quota.hcl` | `file`, `ignore` | Nomad |
| `manifest` | `*.yaml`, `*.yml`, `*.json` | `file`, `ignore` | Kubernetes |
| `secret` | inline `secret: NAME` | `items` (values may read `secrets.*`), `type` (Kubernetes, default `Opaque`) | both: a Nomad variable at the path `NAME`, or a Kubernetes Secret called `NAME` |
| `config` | inline `config: NAME` | `files` (a list, or `{ item: file }`), `items` (plain values) | both: a Nomad variable at the path `NAME`, or a Kubernetes ConfigMap called `NAME` |

A unit lists its own driver's kinds only; secrets and configs fit either. `.j2` may
follow any file suffix.

### Config files

A `config` entry carries files from the unit into the cluster as items of a Nomad variable or a
ConfigMap, named after the file (less `.j2`; `{ item: file }` renames). A `.j2` file is rendered
with the unit's `vars` first; a config is stored in clear, so a file or item that reads
`secrets.*` is rejected. A `config` and a `secret` may name the same Nomad variable: Buckle writes
both sets of items to it in one step, and items an operator added to the variable stay.

```yaml
resources:
  - { config: nomad/jobs/paste, files: [config.yaml] }
  - paste.nomad.hcl
```

A Nomad job reads the item in any `template`, where it mixes with lines consul-template renders;
inserted values are not rendered again, so the file needs no escaping:

```hcl
template {
  destination = "local/config.yaml"
  change_mode = "restart"
  data        = <<-EOT
    {{ with nomadVar "nomad/jobs/paste" }}{{ index . "config.yaml" }}{{ end }}
  EOT
}
```

A task reads `nomad/jobs/<job>`, `nomad/jobs/<job>/<group>` and `nomad/jobs/<job>/<group>/<task>`
without a policy, so a config meant for one job lives at one of those paths. A change to the file
changes the variable, not the job spec: consul-template restarts the task (`change_mode`), outside
the rollout's health gate. When a config change should be a deployment of its own, pass the file
as a job variable instead: `files: { config: config.yaml }` on the unit or the job entry, a
`variable "config" { type = string }` in the spec and `data = var.config` in the template. The file
is then part of the spec, so the change is a deployment Buckle waits for, and the submission
keeps it for tools that re-render the job.

### Values other tools own

Two fields keep Buckle from fighting a tool that changes the live object:

- `live_vars: [version]` on a job hands those HCL2 variables to whatever re-registers the job
  with new `-var` values once it runs (nomad-auto-update pinning an image digest or release tag).
  The plan renders the spec with the live submission's value, so the pin is not a change, and
  registers the job with that value, so it survives the apply. When the unit itself changes
  the variable, the unit's value wins once, then the tool owns it again (Buckle records what
  it last wrote in the target's index variable). A variable not listed is reset to the
  unit's value on every plan.
- `ignore: [path, …]` names fields of the live object that may differ from the spec: a
  difference there is neither a change nor drift, and the live value is carried into the apply
  (Terraform's `ignore_changes`). Paths are dotted segments with `[*]`, `[3]` or `[name]`
  selectors: `TaskGroups[*].Tasks[*].Config.image`, `Meta[autoupdate.*]` (a key with dots, or a
  prefix), `spec.replicas`.

A job is registered with its source and variable values (`/v1/job/:id/submission`), so tools that
re-render it can.

## Kubernetes

The same keys, with manifests where a Nomad unit has HCL:

```yaml
when: 'target.driver == "kubernetes"'
vars: { version: "11.4.0" }
spec:
  namespace: monitoring
  resources:
    - secret: grafana
      items: { GF_DATABASE_PASSWORD: '{{ secrets.GRAFANA_DB }}' }
    - { config: grafana, files: [grafana.ini] }
    - { file: grafana.yaml.j2, ignore: [spec.replicas] }
```

A manifest file may hold several documents (`---`) or a `kind: List`; each object is a step of its
own, applied in file order. Objects without a namespace land in the unit's `namespace`
(created when the cluster lacks it), else `default`. Helm or Kustomize output is committed as
plain YAML; Buckle runs neither.

- **Apply.** Server-side apply under the field manager `buckle`, forcing ownership of the fields
  the manifest sets: fields other controllers or operators set stay theirs, and a field dropped
  from the manifest is removed (unless another manager also owns it). An `ignore` path keeps the
  live value, as on Nomad.
- **Plan.** A dry-run apply, diffed over the fields Buckle owns before and after it, so server
  defaults and other managers' fields never show; the API server's validation and admission run
  at plan time. The apply carries the live `resourceVersion`, so an object that changed after the
  plan is refused. Objects whose namespace or CustomResourceDefinition the same apply creates
  plan without a dry run (a warning says so); the apply waits for a CRD to be established.
- **Rollouts.** A Deployment, StatefulSet or DaemonSet step lasts until the controller observed
  it and every replica is updated and available; a passed progress deadline fails it, and so does
  the rollout still running after 10 minutes.
- **Ownership.** Each object is labelled `buckle.sierrasoftworks.com/target` and `…/workload`; an
  object labelled by another target blocks the plan, an unlabelled one is adopted (with a
  warning). The ConfigMap `default/buckle-index-<target>` lists what was applied, so objects of a
  removed unit or document are found and planned as removals: `remove` deletes everything but
  Namespaces, PersistentVolumeClaims, Secrets, ConfigMaps and CRDs; `purge` deletes those too;
  `keep` leaves all.
- **Secrets.** A `secret` entry is a Secret whose keys Buckle owns; keys an operator added stay.
  Plans show values as keyed fingerprints. A `config` entry is a ConfigMap with plain values.
- **Health.** Each controller's rollout, its pods (one stuck in `CrashLoopBackOff` or
  `ImagePullBackOff` fails the check), failed Jobs and lost volume claims.

## Actions

Every unit with a job offers **Restart**, **Stop** and **Roll back** on its cluster's page,
run by the cluster's steward on each job the unit owns there:

| Action | What it does |
|---|---|
| `restart` | Restarts the jobs' running allocations in place. |
| `stop` | Stops the jobs (asks for a reason); volumes and variables stay, and the next rollout that changes the unit starts them again. |
| `revert` | Re-registers each job's newest stable version older than the running one (asks for a reason). |

`actions:` adds more, of the `dispatch` kind (a parameterized job with fixed meta and payload):

```yaml
spec:
  actions:
    backfill:
      dispatch: { job: paste-maintenance, meta: { task: backfill }, payload: '{{ vars.version }}' }
      confirm: true
      description: Re-index every paste
```

`job` and `meta` are rendered with the unit's vars; `namespace` defaults to the
unit's. An extra cannot take an implicit action's name, `notify` or `when`.

Such a unit declares no `'@suspend'` or `'@resume'`:
[suspending](../operations/hosts.md#suspending-a-unit) one stops its jobs as
`stop` does, and resuming it lets the stable revision's stragglers stage start them again. A
Kubernetes unit has no jobs to stop and is only paused.

### Nomad task actions

Each `action` block in a unit's job specs is one more implicit action, named after the block,
with nothing added to `unit.yaml`:

```hcl
task "auto-update" {
  action "check-now" {
    command = "/usr/bin/pkill"
    args    = ["-HUP", "-f", "nomad-auto-update -namespace="]
  }
}
```

- **Names.** The label (`check-now`), or `task.label` where two tasks share a label or it is
  already an implicit or declared action's name. The command line, when written as plain
  strings, is the action's description.
- **Allocations.** It runs in one running allocation of its group, or every one of a system job's.
  Where the group may run several (a system job, or a `count` other than a literal 1) the run
  dialog offers **One allocation** or **Every allocation**; every allocation runs in turn,
  stopping at the first non-zero exit.
- **Output.** Lines show on the step while it runs; the run keeps the last 64 KiB of stdout and
  stderr, scrubbed of known secrets, under **Show output**. The steward checks the registered
  job still defines the action first, so one a revision adds runs once that revision is applied.
- **Access.** Actions run with the steward's `deploy` identity, which needs `alloc-exec` in the
  job's namespace (`policy = "write"` grants it), and `alloc-node-exec` as well for `raw_exec`
  tasks.

Specs are read as written: an action inside a `dynamic` block, or in a `.j2` spec whose template
syntax is not HCL, is not offered.

## Secrets

A job spec or manifest is stored by the scheduler in clear, so `buckle validate` rejects one that
references `secrets.*`. Secret values travel through `secret` entries, which the steward writes
to the cluster's own secret store (a Nomad variable, a Kubernetes Secret); the job reads them from
there.
