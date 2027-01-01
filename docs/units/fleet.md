# The fleet

`buckle.yaml`, at the root of the configuration repository, describes the fleet as a whole: how
hosts are grouped, which clusters and clouds it reaches, which variables apply where, which secrets
exist, and how a revision rolls out.

```yaml
version: 3

fleet:
  labels:
    reserved: [role]
  groups:
    pis:           'target.labels.site == "home" && target.facts.hardware.arch == "aarch64"'
    cloud:         'target.facts.cloud.provider in ["oci", "azure"]'
    nomad-clients: 'target.labels.role == "worker"'
    canary:        'target.labels.canary == true'
  targets:
    home:
      driver: nomad
      labels: { site: home }
      served_by: 'plugin.labels.role == "server"'
      hosts: 'target.labels.role in ["server", "worker"]'
    cloudflare:
      driver: terraform
      served_by: 'plugin.host == "pi-1"'
      needs: [host/opentofu]
  state: { key: STATE_KEY }
  identities:
    vault: { allow: 'plugin.labels.role == "server"' }

vars:
  - file: vars/defaults.yaml
  - when: 'target.facts.os.id == "ubuntu"'
    file: vars/platform-ubuntu.yaml
  - when: 'target.groups contains "cloud"'
    file: vars/group-cloud.yaml
  - when: 'target.id == "az-1"'
    values:
      swap_profile: large

secrets:
  TAILSCALE_AUTHKEY: { file: /secrets/TAILSCALE_AUTHKEY }
  STATE_KEY:         { env: STATE_KEY }
  NOMAD_ENCRYPT_KEY: { file: /secrets/NOMAD_ENCRYPT_KEY, allow: 'plugin.labels.role == "server"' }

rollout:
  phases:
    - { name: canary, select: 'target.groups contains "canary"', approval: required, bake: 10m }
    - { name: pis,    select: 'target.groups contains "pis"',    parallel: 2 }
    - { name: rest,   select: 'true',                            parallel: 50%, max_failures: 10% }
```

`version: 3` is required. Every other section is optional.

## Groups

Targets are never listed by name. `fleet.groups` maps a group name to a
[selector](./expressions.md) over a target's driver, labels and facts, and the result is available
everywhere as `target.groups`:

```yaml
when: 'target.groups contains "nomad-clients"'
```

- **Any driver**: a group holds hosts, clusters and `terraform` targets alike; add
  `target.driver == "host"` to keep it to one. One that reads `unit.*` also holds single
  [placements](../operations/rollouts.md#placements).
- **Uncertain**: a group whose selector reads a fact that has never been collected is uncertain for
  that host, and so is every unit whose `when` reads `target.groups`. Those units are left alone
  until the fact arrives, rather than treated as unselected and removed.

## Trust

A label an agent reports and a fact it collects are that host's own word. They are fine for
choosing what a host converges to, and not for deciding what it is handed: a compromised host could
report its way into a cluster credential or a secret. So whatever hands something out (a target's
`served_by`, a pool's `when`, an identity's or a secret's `allow`) is a *trust selector*. It reads
`plugin.*`, which holds only what the server itself verified about the agent that asks:

| Key | Established by |
|---|---|
| `plugin.host` | The agent's enrolment (its certificate, or its tailnet node). Absent for one that runs inside a cluster. |
| `plugin.tags` | Tailscale: the node's ACL tags as the server's own tailnet lookup returns them, for agents connected [over Tailscale](../agent/server.md#agents). Empty for every other. |
| `plugin.labels.KEY` | An operator, for a `KEY` in `fleet.labels.reserved`: a label that only the server may set. |
| `plugin.issuer`, `plugin.subject` | The signed token of an agent that runs [inside a cluster](../agent/server.md#in-cluster-executors): an entry of [`fleet.issuers`](#issuers), and who it says the agent is. |

`buckle validate` refuses a trust selector that reads anything else. Prefer positive selectors:
`plugin.labels.zone != "public"` is true for a host whose zone is unknown.

```yaml
fleet:
  labels:
    reserved: [zone, role]
```

A reserved label:

- **ignores the agent**: the host's own `--label zone=…` is dropped (and audited as
  `host.label_conflict` when it disagrees), for selection as well as trust;
- **is set on the server**: in the UI's label editor, with `PATCH /api/v1/hosts/{id}`, or on a
  join token (the Add an agent wizard), and cannot be removed while it is reserved;
- **is required of new hosts**: a host that enrols without a value for every reserved label
  waits as pending, and cannot be approved until they are set. Hosts already in the fleet are
  not held back; trust selectors simply do not match them until the label is set.

Reserving a label that hosts already report therefore needs its value set on the server first,
or a `served_by` that reads it stops matching.

## Targets

`fleet.targets` names the systems that units other than `host` ones apply to. Hosts are targets too,
but they join by enrolling and are not written here.

```yaml
fleet:
  targets:
    home:
      driver: nomad                                 # nomad, kubernetes, terraform or a plugin's
      labels: { site: home }
      served_by: 'plugin.labels.role == "server"'   # which agents may plan and apply here
      needs: [host/nomad]                           # what every unit on it waits for
      hosts: 'target.groups contains "nomad-clients"'  # its machines
      spec:                                         # the driver's own keys
        api: http://127.0.0.1:4646
    azure:
      driver: terraform
      served_by: 'plugin.host == "az-1"'
      needs: [host/opentofu]
      spec: { env: { ARM_USE_MSI: "true" } }        # the host's own managed identity
```

| Key | Description |
|---|---|
| `driver` | **Required.** `nomad`, `kubernetes`, `terraform`, or one that a [plugin](./plugins.md) brings. |
| `description` | One line, shown in the UI. |
| `labels` | Read as `target.labels.*`. A cluster's are seed labels, as an agent's are for a host: operators may add to them in the UI. |
| `served_by` | **Required**, except on a [scoped target](#scoped-targets). Which agents may plan and apply on the target: a [trust selector](#trust). |
| `needs` | What each unit on the target waits for. A `host` unit is waited for on the target's own [machines](#machines-and-readiness), or for `terraform` on the hosts that serve it. |
| `hosts` | More machines of a cluster than [it lists itself](#machines-and-readiness), a [selector](./expressions.md) over `target.*`. Only these may [join or drain](./tasks/commands.md#cluster-node) their own node. Not for `terraform`. |
| `spec` | The driver's own keys. |

### Machines and readiness

A cluster says which machines it runs on and whether it can take work. Both are read by its
[steward](#stewards).

- **Machines** are the cluster's nodes, and the hosts that `hosts` selects: a host about to join is
  no node yet. A need between a `host` unit and a unit on the cluster is about these. A rollout
  matches nodes to hosts once, when it first orders the cluster, by id, full name or short name.
  - A node **without an agent** holds nothing up, and the target counts it.
  - A name that **fits two machines** matches neither, and the target says so.
  - Where **none** of its nodes is a host, a need on a `host` unit is about every host that has it.
- **Ready** means that its API answers and, for Nomad, that it has a leader and a node that takes
  work. Until then its units wait, and say why. What is being removed does not.
  - After [`agents.disconnect_timeout`](../agent/server.md) the **rollout pauses**, so that no later
    phase goes ahead. Resuming gives the cluster that long again, and skipping leaves the unit out.
    Under `on_failure: continue` the rollout goes on without it instead.
  - The first machines of a **new cluster** join the phase that waits for them when they enrol.

### Cluster spec

| Key | Description |
|---|---|
| `api` | The cluster's API as its steward reaches it. Absent: the scheduler's local default. |
| `ui` | The cluster's own web UI, for the links beside each unit on the cluster's page. Defaults to `api` when that is an HTTP URL. |
| `identity` | How the steward signs in to the API: a token Buckle issues (`buckle_jwt`, the default, see [identity](../agent/server.md#identity)), the host's own credentials (`local`), the scheduler's workload identity (`workload`), or a declared secret (`secret://NAME`). |
| `watch` | How often the steward reads the cluster when nothing wakes it: `health` (default `60s`) covers a dropped long poll, `drift` (default `10m`) re-plans the applied revision. |
| `pools` | The [node pools](#node-pools) a host may join the cluster in. |
| `maintenance` | Whether a rollout [drains a host's node](#node-maintenance) before a run that disrupts it, and hands it back once the host is healthy. Needs `hosts`. |
| `cluster`, `namespaces` | Makes this a [scoped target](#scoped-targets): a part of another cluster. |

### Terraform spec

| Key | Description |
|---|---|
| `parallel` | How many units run at once (default `1`). |
| `env` | Environment of every OpenTofu process on the target, under the unit's own `env`. It is where a provider is told to use the host's identity, or where a secret that all its units share goes. |

- **OpenTofu comes from the host**: Buckle does not ship it. Install 1.10 or later with a host unit
  on the hosts that serve the target, and name that unit in the target's `needs`.
- **`fleet.state.key` is required** once the repository has a `terraform` unit. It names the
  [secret](./secrets.md) (at least 16 characters) that every state and plan is encrypted with before
  it leaves the host. Keep a copy elsewhere: without it, no state can be read again.

### Scoped targets

A scoped target is a slice of a cluster with a credential of its own, so that a unit placed
on it cannot touch the rest of the cluster even by mistake: the token Buckle issues carries the
target's name, and the cluster binds that name to a policy limited to its namespaces
([trust setup](../agent/server.md#scoped-targets)).

```yaml
fleet:
  targets:
    nomad:        { driver: nomad, served_by: 'plugin.tags contains "tag:boundary"' }
    nomad-public: { driver: nomad, spec: { cluster: nomad, namespaces: [edge, public] } }
```

- **Inherits**: `served_by`, `needs`, `hosts`, `api`, `ui`, `identity` and `watch` default to the
  cluster's, so the same stewards serve it, under its own lease. It has no `pools` or `maintenance`
  of its own, and a namespace belongs to one target.
- **Holds only its namespaces**: every object a unit renders must land in one of them. What
  belongs to no namespace (Nomad namespaces, node pools, quotas and ACL policies; Kubernetes
  cluster-scoped objects) stays with the cluster's own target, which in turn keeps out of the
  namespaces it handed over. `buckle validate` reports what `unit.yaml` shows, and the
  steward blocks the rest in the plan. A scoped target is never issued an `acl` identity.
- **Explicit placement**: a unit names its target (`when: 'target.id == "nomad-public"'`)
  and sets `spec.namespace`. Its `needs` reach units on the cluster's other targets, so it can
  wait for the one that creates its namespace.

Stewards must run an agent that holds targets to their bounds (it announces the `scopes`
capability); an older one is never leased a scoped target or its cluster.

### Node pools

`pools` decides which pool a [`cluster.node`](./tasks/commands.md#cluster-node) `join` token is
for. The server picks; the host has no say.

- **Order**: a list read top to bottom; the first entry the host matches wins.
- **Entry**: a pool's name, or `{ name, when }`. `when` is a [trust selector](#trust). An entry
  without one takes every node, so `pools: [home]` puts all of them in `home`, and `buckle
  validate` warns about entries after it.
- **No match**: no token. With no `pools` at all, tokens are for the scheduler's default pool.
- **`hosts` is not trust**: it reads what agents report, so an entry without `when` hands a token
  to any host that claims to be a node. Give every entry a `when` where joining must be earned.

### Node maintenance

`maintenance` has a rollout take a host's node out of scheduling before a run that would disrupt
the work the cluster runs on it, and hand it back once the host is healthy. It is declared once,
on the cluster; the units say what disrupts the node, and the plan says whether a run does.

```yaml
fleet:
  targets:
    labk3s:
      driver: kubernetes
      served_by: 'plugin.labels.role == "k3s-server"'
      hosts: 'target.labels.role in ["k3s-server", "k3s-agent"]'
      spec:
        maintenance: { drain: disruptive, deadline: 10m }
```

```yaml
# host/k3s-agent/unit.yaml
spec:
  disrupts: node   # a run that changes this unit restarts what the node's pods run on
```

| `drain` | Drains the node before |
|---|---|
| `never` (default) | nothing: the node keeps its work through every run, as without `maintenance`. |
| `disruptive` | a run that reboots the host, or changes a unit marked [`disrupts: node`](./host.md#spec). |
| `always` | every run that changes something on the host. |

- **What reboots**: a [`system.reboot`](./tasks/system.md#system-reboot) task that plans a reboot,
  or a `system.reboot` handler a changing task notifies. A handler with `only_if` decides only when
  it runs (after `apt.upgrade`, say), so being notified is enough. A unit planned only at apply
  time counts when it is marked, or could reboot.
- **Nothing to change, nothing drained**: a host whose plan changes nothing is never drained,
  whatever `drain` says.
- **Who drains**: the cluster's [steward](#stewards), with its `node` credential, as for a
  [`cluster.node`](./tasks/commands.md#cluster-node) task; the host holds no cluster credential.
  The steward may be the host itself (a k3s server draining its own node).
- **`deadline`**: how long the node's work gets to move (default `1h`). The rollout waits for the
  drain to finish, that long and two minutes more, before it fails the host.
  - **Nomad**: the drain's deadline, after which Nomad stops what is left.
  - **Kubernetes**: the steward cordons the node and asks each pod to leave (not DaemonSet or
    static pods), then, every time the rollout reads the node, asks again for the pods a
    disruption budget held. The drain is done once only DaemonSet, static and finished pods are
    left, pods still shutting down included. Past the deadline the steward deletes what is left,
    budget or not, as Nomad does; each pod keeps its termination grace period. While the drain
    runs the node carries the annotation `buckle.sierrasoftworks.com/drain-deadline`.
- **Not a task**: a `cluster.node` task or handler that drains or undrains a node of such a
  cluster would undo the rollout's drain in the middle of a run, so `buckle validate` refuses it.
  Actions may still drain or undrain on demand.

[Rolling out changes](../operations/rollouts.md#draining-nodes) shows what a drained host looks
like in a rollout, and what happens when its run fails.

### Stewards

Each cluster is *leased* to one host agent at a time, its steward, which runs the cluster's
placements and watches it between rollouts. The server picks it among the connected hosts that
match `served_by`: an [agent running inside the cluster](../agent/server.md#in-cluster-executors)
first, else the current holder while it still qualifies, else the first by name. The lease is
sticky across server restarts and survives a disconnect up to `agents.disconnect_timeout`; then
it moves, and any placement in flight is planned again through the new steward.

The steward watches the cluster from one lane per lease, beside its own host's work:

- **health on change**: Nomad's jobs, allocations and deployments are long polled, and the
  Kubernetes watch stream is followed (with a full re-sync whenever the steward's identity is
  re-issued); each change re-reads the applied units' health once it settles, and the
  `watch.health` timer covers a dropped poll;
- **drift** every `watch.drift`, or sooner if a unit's `drift.every` asks: the applied revision is
  planned again and a non-empty plan is reported, and [repaired](./README.md#drift) where the unit
  allows it;
- **reachability**: whether the cluster's API answers, shown on its page and reported as it
  changes.

The cluster's page shows its steward under **Served by**, and **Serve from another agent…** or `POST /api/v1/targets/{id}/steward` with `{"host": …}`
moves the lease to another qualifying host (an in-cluster agent keeps it while connected).

Declared clusters appear under **Targets** in the UI and `GET /api/v1/targets`, with their
spec and seed labels following the repository. Operators can also create clusters that are not in
the repository with `POST /api/v1/targets` (`kind: cluster`), and pause, relabel or remove those
through the same routes as hosts. A cluster taken out of `buckle.yaml` stays listed with its history
until it is [removed](../operations/hosts.md#removing-a-host).

## Issuers

`fleet.issuers` lists systems whose signed tokens say who an agent is. A cluster signs one for each
job or pod, which is how an agent [inside it](../agent/server.md#in-cluster-executors) proves itself:

```yaml
fleet:
  issuers:
    nomad: { jwks: 'http://nomad.home:4646/.well-known/jwks.json' }
  targets:
    home:
      driver: nomad
      served_by: 'plugin.issuer == "nomad" && plugin.subject == "default/buckle-executor" || plugin.host == "boundary"'
```

| Key | Description |
|---|---|
| `jwks` | Where the server reads the signing keys (Nomad `/.well-known/jwks.json`, Kubernetes `/openid/v1/jwks`). |
| `keys` | The keys themselves, a JWKS document, for an issuer that the server cannot reach. |
| `issuer` | The `iss` its tokens must carry. Absent: any. |

`plugin.subject` is `namespace/job` for Nomad and the service account
(`system:serviceaccount:NAMESPACE:NAME`) for Kubernetes. A `served_by` that reads `plugin.issuer`
has to read `plugin.subject` too, or anything the cluster runs could speak for it.

Let in an agent outside the cluster as well (`… || plugin.host == "boundary"`). If the only one runs
on the cluster itself, a bad rollout can take away what would repair it; `buckle validate` warns
about that.

## Identities

`fleet.identities` lets hosts prove who they are to a service that is not a cluster (Vault, a
cloud provider's workload federation, an internal API): the server issues the same short-lived
JWT it issues for clusters, for an audience the service trusts.

```yaml
fleet:
  identities:
    vault:                                      # the entry's name, and its audience by default
      allow: 'plugin.labels.zone == "internal"'   # a trust selector: who may ask
    cloud-backup:
      audience: https://sts.example.com
      allow: 'plugin.tags contains "tag:backup"'
```

- **Ask**: a `command.run` with [`identity: { audience: vault }`](./tasks/commands.md) receives
  the token in its environment.
- **Claims**: `sub` and `host` name the host, `tags` its verified Tailscale tags and `labels` its
  reserved labels, for the service to bind on; see [identity](../agent/server.md#identity).
- **Limits**: an audience may not be the name of a cluster target, and every grant and refusal
  is audited (`identity.issued`, `identity.denied`).

## Vars

Variables reach templates and task fields as `vars.NAME`. They are layered, lowest precedence
first:

1. a unit's own `vars` (its defaults);
2. each `buckle.yaml` overlay, in list order (later wins);
3. the host's own `vars` in [`agent.yaml`](../agent/agent.md#agent-yaml), for the rare host-specific value.

Each overlay is either a `file` (relative to the repository root; it may not leave it) holding a
mapping, or inline `values`, optionally gated by `when`. An overlay's `when` may read facts,
labels, groups and the vars layered before it. Order them from broad to narrow, so the specific
case wins:

```yaml
vars:
  # 1. base: every host
  - file: vars/defaults.yaml
  # 2. platform: what the machine is
  - when: 'target.facts.hardware.arch == "aarch64"'
    file: vars/platform-arm64.yaml
  # 3. group: what the machine is for
  - when: 'target.groups contains "cloud"'
    file: vars/group-cloud.yaml
  # 4. host: the exception, inline
  - when: 'target.id == "oci-2"'
    values:
      nomad_node_class: batch
```

Values are typed YAML: lists and maps stay lists and maps in templates. A var may reference other
vars and facts with templates (`'{{ vars.tailnet }}'`); it is rendered lazily, a reference cycle is
an error naming the cycle, and a var may never reference a secret.

## Secrets

`secrets` declares secrets by name, with where to read each value from. The repository only ever
holds the reference; see [Secrets](./secrets.md).

```yaml
secrets:
  NOMAD_ENCRYPT_KEY: { file: /secrets/NOMAD_ENCRYPT_KEY }   # a file; one trailing newline trimmed
  RUSTIC_PASSWORD:   { env: RUSTIC_PASSWORD }               # an environment variable
  DEV_TOKEN:         { exec: [op, read, "op://dev/token"] } # a command, only where explicitly allowed
  EDGE_API_KEY:      { env: EDGE_API_KEY, allow: 'plugin.labels.zone == "public"' }
```

`allow` is a [trust selector](#trust) capping who may ever receive the secret, whatever units
reference it.

## Rollout

`rollout` decides how a revision moves through the fleet when a server is in charge. Every key is
optional.

```yaml
rollout:
  trigger: auto            # auto | manual
  supersede: latest        # latest | sequential | replace
  on_failure: pause        # pause | rollback | continue
  settle: 2m
  health:
    bake: 5m
    baseline: hold         # hold | skip | ignore
  local_rollback:
    enabled: true
    after: 5m
    on_health: true
  stragglers:
    parallel: 1
    approval: auto
  dependencies:
    across_phases: warn    # warn | refuse
  phases:
    - name: canary
      select: 'target.labels.canary == true || unit.labels.tier == "canary"'
      parallel: 1
      approval: required   # auto | required | if_destructive
      bake: 10m
      max_failures: 0
    - name: fleet
      select: 'true'
      parallel: 50%
      approval: if_destructive
      max_failures: 10%
```

| Key | Default | Description |
|---|---|---|
| `trigger` | `auto` | `auto` starts a rollout for every valid revision; `manual` waits for an operator to start one from the Rollouts page. |
| `supersede` | `latest` | A revision that arrives mid-rollout waits for the current one. `latest` then rolls only the newest waiting revision, `sequential` rolls each in turn, and `replace` aborts the current rollout and starts the new one at once. |
| `on_failure` | `pause` | When a phase exceeds its failure budget: `pause` for an operator, `rollback` automatically, or `continue`. |
| `settle` | `2m` | A required check must fail continuously this long before it counts, so a restarting service is not blamed. |
| `health.bake` | `5m` | How long each phase waits after its last apply of a changed target before the next phase starts, unless a phase sets its own `bake`. A target's own bake comes from the `bake` of what its run changed (one health reading without one; see [Bake and promote](../operations/rollouts.md#_4-bake-and-promote)). |
| `health.baseline` | `hold` | A host already unhealthy before its wave: `hold` waits for an operator to force or skip it, `skip` leaves it out, `ignore` applies anyway. |
| `local_rollback.enabled` | `true` | Let an agent that loses the server after an apply roll itself back. |
| `local_rollback.after` | `5m` | How long without a session before it does. |
| `local_rollback.on_health` | `true` | Also require failing health checks (so a server outage alone never triggers it). |
| `stragglers.parallel` | `1` | Hosts that missed their phase converge in a final stage after promotion, this many at a time. |
| `stragglers.approval` | `auto` | Approval policy for that stage. |
| `dependencies.across_phases` | `warn` | A unit that needs one its cluster rolls out in a later phase: `warn` accepts the revision (the placement waits for the need to be running, else finishes in the stragglers stage); `refuse` rejects it. |

Each phase:

| Key | Default | Description |
|---|---|---|
| `name` | **required** | Unique; `stragglers` is reserved. |
| `select` | **required** | A [selector](./expressions.md#one-namespace-for-every-driver) over `target.*` and `unit.*`. Hosts roll out whole; clusters and `terraform` targets one unit at a time ([placements](../operations/rollouts.md#placements)). Each belongs to the **first** phase whose selector matches it, and only that one. |
| `parallel` | `1` | Targets applied at once: a count, or a percentage of the phase's targets (rounded up). Targets whose plan changes nothing run alongside, outside the count. |
| `approval` | `auto` | `required` stops for an operator to approve the phase's plans; `if_destructive` only when a plan removes or deletes something. A [unit's own](./README.md#unit-yaml) `approval` can only be stricter. |
| `bake` | `health.bake` | The phase's window: how long after its last apply the next phase waits. |
| `max_failures` | `0` | Failed hosts tolerated (a count or a percentage) before the phase pauses. |

Without `phases`, one implicit phase selects every target, one at a time. Hosts and placements
that no phase selects are reported on the rollout and left on their current revision, so end with
a `select: 'true'` phase if everything should follow.

Inside a phase, [needs](./README.md#needs) that reach beyond a target order its targets one by one,
and a unit's own `parallel` caps it fleet-wide, so one dense phase can replace several ordered ones; see [Order inside a phase](../operations/rollouts.md#order-inside-a-phase).

See [Rolling out changes](../operations/rollouts.md) for what each phase does, step by step.
