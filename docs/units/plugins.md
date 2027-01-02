# Plugins

A plugin is a program that teaches Buckle a driver for one more kind of system. Its units are planned,
approved, rolled out, checked and compared for drift as every other unit is. The
[agent](../agent/agent.md) is a plugin too, for the drivers that come with Buckle.

## Use one

A plugin's driver is the folder of its units and the `driver` of a target. The names in this example
are made up:

```yaml
# buckle.yaml
fleet:
  issuers:
    nomad: { jwks: 'http://nomad.home:4646/.well-known/jwks.json' }
  targets:
    garden:
      driver: sprinklers
      served_by: 'plugin.issuer == "nomad" && plugin.subject == "default/sprinklers"'
      spec: { url: https://sprinklers.home, key: "{{ secrets.sprinklers }}" }
```

```yaml
# sprinklers/lawn/unit.yaml
spec: { every: 2d, minutes: 15 }
```

- **`spec`** is the plugin's own. The server fills in [templates](./expressions.md) and secrets, and
  checks each commit with the schema that the plugin brings. `buckle validate` has no plugin to ask,
  and says so.
- **Identity**: the plugin signs in with the token of the job or pod it runs in, as an
  [in-cluster executor](../agent/server.md#in-cluster-executors) does. Nobody is let in who is not
  named in a target's [`served_by`](./fleet.md#trust). `GET /api/v1/plugins` lists who is waiting,
  each with the selector that would let it in.
- **Limits**: a plugin is given the secrets that its targets and units use, and no others. Its
  units have no [actions](./clusters.md#actions), no outputs for others to read, and no
  [`health`](./health.md) checks but the driver's own.

What [server.yaml](../agent/server.md) needs for it:

| Key | When |
|---|---|
| `agents.auth: [workload_identity, …]` | The plugin signs in with the identity of its job or pod. |
| `secrets.providers.env: {}` | A secret that the plugin uses comes from a variable. An `allow` there has to name the variable. |
| `stacks.state`, and [`fleet.state.key`](./fleet.md#terraform-spec) in the repository | The driver keeps state. |

A Nomad job for the plugin above:

```hcl
task "sprinklers" {
  driver = "docker"
  config { image = "ghcr.io/example/buckle-sprinklers:1.0.0" }

  identity {
    name = "buckle"
    aud  = ["buckle"]
    file = true
    ttl  = "1h"
  }

  env {
    BUCKLE_SERVER        = "https://buckle.home:7700"
    BUCKLE_IDENTITY_FILE = "${NOMAD_SECRETS_DIR}/nomad_buckle.jwt"
    BUCKLE_STATE_DIR     = "${NOMAD_ALLOC_DIR}/data"
  }
}
```

Two plugins that run beside each other need two names: `BUCKLE_NAME` sets one. Drift is looked for every 10
minutes, or as often as a unit's [`drift.every`](./README.md) says, from one minute up.

A plugin without such an identity is started once with a host's enrolment token in `BUCKLE_TOKEN`. The
server gives it one of its own in exchange, which it keeps in `BUCKLE_STATE_DIR`.

## Write one

The Go SDK, `github.com/SierraSoftworks/buckle/sdk/go`, speaks the protocol. A driver is a function
that says what it would do, in steps that can each do themselves:

```go
func main() {
	buckle.Main(buckle.Plugin{Name: "sprinklers", Version: "1.0.0", Drivers: []buckle.Driver{{
		Name:       "sprinklers",
		UnitSchema: schema,
		Plan: func(ctx context.Context, u *buckle.Unit) ([]buckle.Step, error) {
			// Compare u.Spec with the system. u.Removed: take away what it made.
			return []buckle.Step{{
				ID: "zone[" + u.Name + "]", Kind: buckle.Update,
				Summary: "Water " + u.Name + " every 2 days",
				Diff:    buckle.Diff(before, after),
				Do:      func(ctx context.Context) error { return client.Save(ctx, zone) },
			}}, nil
		},
	}}})
}
```

- **The driver's part**: `Plan`, and where they help `Check` (does the unit work?) and `Ready` (can the
  target take work?). `NeedsUser` makes an error that says what somebody can do about it.
- **The SDK's part**: it renews the identity, plans again before it applies, refuses a plan that nobody
  approved, looks for drift, and repeats a result until the server has it.
- **Approvals** are for the exact plan: if a word of it is different by the time it is applied, somebody
  is asked again. So a plan has to read the same while nothing changes. Put no time and no counter in it, or
  set `LooseApproval`, with which the same steps are enough.
- **What a commit takes out of a unit** stays on the system unless a step deletes it. Where a unit makes
  several things, compare it with `Unit.Applied`, which is the unit as the last apply that succeeded
  had it. What a failed one made since is not in it: keep that in a state, saved as each is made.
- **Secrets** may be in a plan. The server takes out the values that it knows, also those from before
  a change. What only the system knows, such as a password that it made up, the driver has to leave out.
- **Clients**: `Plan`, `Check` and `Ready` are called for each unit of each target, and often. Keep one client per
  target, behind a lock, where the system limits how often one can sign in.
- **A run that was cut short** is started again, so a step has to be safe to repeat. Where it can't be,
  set `NotTwice`: the unit then stays locked until somebody has looked and presses **Unlock…** on its
  page.
- **State**: a driver that has to remember what it made sets `KeepsState` and calls
  `Unit.SaveState`. The server encrypts the state, keeps it where its
  [`stacks.state`](../agent/server.md#stacks) says, and locks the unit as with `NotTwice`. The state
  goes once the unit is removed. Save an id as soon as the system has given it, and look for what is
  there by name where no state is: a run can end between the two.

[`examples/folder`](https://github.com/SierraSoftworks/buckle/tree/main/sdk/go/examples/folder) is a
whole plugin in one file. For another language, generate a client from
[`plugin.proto`](https://github.com/SierraSoftworks/buckle/blob/main/crates/buckle-proto/proto/buckle/v3/plugin.proto):
its comments say what each message promises.

### Change one

The server checks commits with the schema that a plugin with the driver brought last. So when the `spec`
changes its shape:

1. Release a version that takes the old and the new shape, and deploy it everywhere.
2. Commit units in the new shape.
3. Release a version without the old shape once no unit has it.

A commit that was refused for its shape is checked again as soon as a plugin brings another schema.

## Test one

`buckle plugin test` runs a plugin against a test server and checks what the real one relies on:
planning changes nothing, only an approved plan is applied, no result is lost, a lost unit is noticed,
and removed units leave nothing behind. It also kills the plugin in the middle of an apply.

```sh
SPRINKLERS_KEY=test buckle plugin test -c testdata --then testdata-changed ./sprinklers
```

- **`-c`** is a configuration repository with a `buckle.yaml`, a target and at least two units. **`--then`**
  is the same one with a changed `spec`, to try changes too. Secrets with an `env` source take the
  value of that variable. Every other one is made up.
- **The system** has to be one that is not in use: the units are really made there. Nothing is done if
  one is there already, unless `--remove-existing` says so. They are removed at the end, also after
  <kbd>Ctrl</kbd>+<kbd>C</kbd>, and whatever could not be is named.
- **Not tried**: whether the system is as the plans said, which only the driver's own tests can tell. They
  call `Plan` with a `Unit` they make, and do its steps. `Unit.KeepInMemory` stands in for the
  state.

If a live plugin fails to compare a unit for drift, the reason is in the server's log.

<CliCommand command="plugin test" />
