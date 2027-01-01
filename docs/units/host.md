# Hosts

A `host` unit is one concern of a machine: the tasks that configure it, the handlers they notify
and the health checks that prove it works. The agent on each host applies it.

```yaml
# host/nomad/unit.yaml
description: Nomad client, joined to the cluster over the tailnet.
when: 'target.groups contains "nomad-clients"'
needs: [host/tailscale, host/docker]   # applied after these, and planned against their facts

vars:                                  # defaults; fleet vars override them
  nomad_version: "1.9.3-*"
  nomad_data_dir: /opt/nomad/data

health:
  - name: api
    http: { url: 'http://127.0.0.1:4646/v1/agent/health', expect: { status: 200 } }
  - name: unit
    systemd: { unit: nomad, state: active, min_uptime: 30s }

spec:
  tasks:
    - apt.repository:
        name: hashicorp
        uri: https://apt.releases.hashicorp.com
        suites: ['{{ target.facts.os.codename }}']
        components: [main]
        signed_by: { url: https://apt.releases.hashicorp.com/gpg }
      tags: [network]
    - apt.package: { name: nomad, version: '{{ vars.nomad_version }}' }
    - file.directory: { path: '{{ vars.nomad_data_dir }}', mode: "0700" }
    - file.template:
        src: nomad.hcl.j2              # beside unit.yaml
        dest: /etc/nomad.d/nomad.hcl
        mode: "0640"
        validate: ["nomad", "config", "validate", "{path}"]
      notify: [restart]
    - systemd.unit: { name: nomad, enabled: true, active: true }
  handlers:
    restart: { systemd.restart: { name: nomad } }
```

## spec

The [shared keys](./README.md#unit-yaml) say where and when; `spec` says what.

| Key | Description |
|---|---|
| `tasks` | The ordered list of [tasks](./tasks/README.md). |
| `handlers` | Named tasks run at the end of the unit when a task notifies them. |
| `actions` | Named tasks an operator runs on demand ([below](#actions)). |
| `disrupts` | `node`: a run that changes this unit disrupts the work a cluster schedules on the host (the scheduler's own agent, its container runtime). A rollout drains the host's node first where the cluster's [`maintenance`](./fleet.md#node-maintenance) says so; on a host that is no cluster's node it changes nothing. |
| `facts.provides` | Fact providers to refresh after this unit applies (for example `[tailscale]`), so that units after it see the new values. |

## Tasks

Each task is one kind key (its spec) plus any of these reserved keys:

```yaml
- file.template: { src: conf.d/server.hcl.j2, dest: /etc/nomad.d/conf.d/server.hcl, mode: "0640" }
  id: nomad-server-config
  name: Nomad server settings
  when: 'target.groups contains "nomad-servers"'
  notify: [restart]
  tags: [config]
  removal: remove
  retry: { limit: 3, delay: 5s }
```

| Key | Description |
|---|---|
| `id` | A stable identity. Buckle otherwise identifies a resource by its kind and key (a path, a package name), so give an `id` to a task whose key is templated or that you may rename. |
| `name` | A readable name for plans and the UI. |
| `when` | Skip this task on hosts where the selector is false. Its resource is then removed like any other that left the configuration. |
| `notify` | Handlers to run if this task changes something: `restart`, or `host/docker:restart` for another unit's handler. |
| `tags` | Labels for `--select 'task.tags contains "network"'`. |
| `removal` | `remove` or `keep`, overriding the unit and the kind. |
| `retry` | `{ limit, delay }`: retry a failing task, for downloads and lock contention. Default no retries, `5s` apart. |

Tasks in a unit run one at a time, in order. Units run in parallel when `needs` allows, and
task kinds that share a resource (two units installing packages, say) hold a lock so they take
turns.

## Handlers

A handler runs once, at the end of its unit, and only if a task that notifies it really changed
something. Handlers are deduplicated, and run in the order `systemd.daemon_reload`, then restarts,
then reloads, then the rest; a restart of a systemd unit also covers a reload of it.

```yaml
spec:
  tasks:
    - file.template: { src: daemon.json.j2, dest: /etc/docker/daemon.json }
      notify: [restart, host/nomad:restart]     # nomad's handler runs once, at the end of nomad
  handlers:
    restart: { systemd.restart: { name: docker } }
```

A [`system.reboot`](./tasks/system.md#system-reboot) handler reboots the host once, after the whole
run has finished and been reported, and a rollout waits for the host to come back. On a node of a
cluster with [`maintenance`](./fleet.md#node-maintenance), a run that notifies one drains the node
first.

## Actions

An action is a task an operator runs on demand from the host page, outside any rollout. It is
written like a handler, plus two keys of its own:

```yaml
spec:
  actions:
    upgrade:
      apt.upgrade: { autoremove: true }
      name: Upgrade packages
      notify: [reboot-if-required]
    drain:
      command.run: { run: [nomad, node, drain, -self, -enable, -yes] }
      confirm: true
      description: Move this node's allocations elsewhere
  handlers:
    reboot-if-required: { system.reboot: { only_if: "test -f /run/reboot-required" } }
```

* **Running.** The action is planned and run from the host's applied revision, with the
  handlers it notifies and, when it changed something, the unit's health checks. A
  `system.reboot` it notifies reboots the host as after a rollout's run.
* **State.** Nothing is recorded: an action owns no resource, so `id`, `removal` and `after`
  are rejected, and the next rollout never sees it.
* **Confirmation.** `confirm: true` asks the operator for a reason, kept in the audit log.
  `name` labels the button; `when` and `retry` work as on a task.

[`apt.upgrade`](./tasks/packages.md#apt-upgrade) is meant for an action.

### Suspend and resume hooks

[Suspending](../operations/hosts.md#suspending-a-unit) a unit pauses it on one
host. Two reserved actions say what else that takes; a unit with neither is only paused.

```yaml
spec:
  actions:
    '@suspend':
      command.run: { run: [systemctl, stop, cloudflared] }
    '@resume':
      command.run: { run: [systemctl, start, cloudflared] }
```

* **Names.** `'@suspend'` and `'@resume'` are quoted (YAML reserves a leading `@`); any other
  name that starts with `@` is rejected.
* **Running.** `@suspend` runs once the unit is paused; `@resume` runs while it still is, and
  the pause lifts when it succeeded. Neither is offered as an action, run in an action rollout
  or named by a schedule.
* **Health.** The unit's checks do not run after either hook: they read `paused` until the
  unit is resumed.

## Removal

Buckle records every resource it applies. When a task leaves the configuration, or its unit or
`when` stops selecting a host, the next run **removes** what it created: deletes the file it wrote,
stops and disables the service it enabled, removes the package it installed, restores the line it
replaced. Removals are listed as warnings in every plan, and removing a package, user or group is
flagged as needing care.

The policy that applies is the task's `removal`, else the unit's, else the kind's default
(`remove` for every kind except the handler-style `apt.update` and `systemd.daemon_reload` /
`restart` / `reload`). Choose `keep` when something should outlive
Buckle's management of it:

```yaml
- command.run:
    run: ["nomad", "node", "eligibility", "-enable", "-self"]
    unless: "nomad node status -self -json | grep -q '\"SchedulingEligibility\": \"eligible\"'"
  removal: keep          # keep whatever eligibility an operator last set
```

Removal is careful by design:

- A file is only deleted while its content still matches what Buckle wrote; a hand-edited file is
  left alone and reported as drift.
- A task that moves to another unit, or a resource taken over by a different task (a `file.copy`
  replaced by a `file.template` of the same path), is re-homed rather than removed and re-created.
- A unit whose selection cannot be decided (a fact it reads has never been collected) is left
  alone entirely, never treated as unselected.

## Blocked steps

A step whose tool is missing (no `apt-get`, no systemd as PID 1, a `validate` program that is not
installed yet) plans as **blocked** with the reason rather than failing. At apply time it is planned
again after earlier steps ran, so a task that installs a package can be followed by one that uses
it. A run that ends with blocked steps changed nothing it should not have, but needs attention.

## Facts and ordering

When a unit changes something other units read, declare it. `needs` orders units, and
`facts.provides` refreshes a fact provider after the unit applies:

```yaml
spec:
  facts:
    provides: [tailscale]    # re-read target.facts.tailscale.* once this unit has applied
  tasks:
    - apt.package: { name: tailscale }
    - command.run:
        run: 'tailscale up --auth-key="$TS_AUTHKEY" --hostname={{ target.id }}'
        unless: "tailscale ip -4 >/dev/null 2>&1"
        env: { TS_AUTHKEY: '{{ secrets.TAILSCALE_AUTHKEY }}' }
      removal: keep
```

A unit that reads `target.facts.tailscale.*` and `needs: [host/tailscale]` is **deferred** until those
facts are refreshed on a host's first install, instead of failing against a fact that does not
exist yet.
