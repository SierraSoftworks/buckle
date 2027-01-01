# Terraform

A `terraform` unit is one Terraform root module with one state. Buckle plans and applies it with
[OpenTofu](https://opentofu.org) on a host that serves its [target](./fleet.md#terraform-spec),
beside the units that depend on what it creates. Commands, routes and tokens
call one a *stack*.

<FileTree>

- terraform/
    - grey-site/
        - unit.yaml
        - main.tf
        - .terraform.lock.hcl
    - _shared/
        - record/
            - main.tf

</FileTree>

The folder's name is made of lower-case letters, digits, `-` and `_`. The `.tf` files stay an
ordinary root module, so editors and `tofu fmt` keep working. Modules that several units share live
in `terraform/_shared/` and are used by path (`source = "../_shared/record"`).

```yaml
# terraform/grey-site/unit.yaml
description: DNS for grey.sierrasoftworks.com
labels: { tier: infra }
when: 'target.id == "cloudflare"'     # needed once the fleet has several terraform targets
needs: [nomad/grey]
vars:                                 # the root module's input variables
  zone_id: "{{ units['terraform/dns'].outputs.zone_ids['sierrasoftworks.com'] }}"
approval: if_destructive
health:
  - http: { url: 'https://grey.sierrasoftworks.com' }
spec:
  env:                                # provider credentials
    CLOUDFLARE_API_TOKEN: '{{ secrets.CLOUDFLARE_DNS_TOKEN }}'
```

The [shared keys](./README.md#unit-yaml) work as for any unit, with these differences:

| Key | For a `terraform` unit |
|---|---|
| `when` | Has to select exactly one target, as a root module has one state. |
| `vars` | The root module's input variables, which may be [templates](./expressions.md#templates) over `units`, `secrets`, the fleet's `vars` and `unit`, but not one another. A list or a mapping needs a `type` in the `.tf` files, and one set to `~` keeps its default. Each must be declared by a `variable` block, and each variable without a default must be set here or in a `.tfvars` file. |
| `approval` | `if_destructive` (the default) asks when the plan deletes or replaces something, `required` whenever it changes anything. `auto` is refused, since Terraform cannot undo a delete. |
| `health`, `bake` | [Checks](./health.md) that the host makes once the unit has applied, and how long a rollout watches them after a change. |
| `drift.every` | How often the unit is compared with what exists (default `24h`). |
| `removal` | `keep` (the default) leaves the resources alone and archives the state, `purge` destroys them once an operator approves. |

## spec

| Key | Description |
|---|---|
| `env` | Environment of the OpenTofu process, over the target's. The names Buckle sets itself (`TF_HTTP_*`, `TF_CLI_*`, `TF_DATA_DIR`, `TF_ENCRYPTION`, `TF_WORKSPACE`) and `TF_VAR_*` are rejected. |
| `identity.audience` | Has the server sign a token for each run, which `env` reads as `{{ identity.token }}`: see [signing in to a cloud](#signing-in-to-a-cloud). |
| `timeouts` | How long OpenTofu may take: `plan` (default `15m`) and `apply` (default `1h`). |

`buckle validate` also reads the `.tf` files. It rejects a `backend` or `cloud` block (Buckle keeps
the state), a `.tfstate` file, a file that does not parse and a shared module that is not in the
repository, and warns when `.terraform.lock.hcl` is missing. `tofu init` writes none for a unit without
providers, so the warning is fine there.

## Outputs

`units['terraform/NAME'].outputs.KEY` reads what a unit published when it last applied, in any
template of any unit:

```yaml
vars:
  zone_id: "{{ units['terraform/dns'].outputs.zone_id }}"
```

- **Reading is needing**: the reader waits for the unit as if it listed `terraform/NAME` in `needs`.
  So that Buckle can tell which unit that is, an output is always named in full: no loop over
  `units`, no name taken from a variable, and none in the fleet's [`vars`](./fleet.md#vars),
  which have no single reader.
- **Sensitive outputs are secrets**: one declared `sensitive = true` may be used only where
  [`secrets`](./secrets.md) may, and shows as a fingerprint in plans. It goes to every host whose
  units read it: unlike a declared secret, it has no `allow` to narrow that.

## Signing in to a cloud

A cloud that trusts Buckle's tokens needs no stored credential. The server signs one for each run,
once it is told [where to publish its keys](../agent/server.md#stacks):

```yaml
spec:
  identity: { audience: 'api://AzureADTokenExchange' }
  env:
    ARM_USE_OIDC: "true"
    ARM_OIDC_TOKEN: '{{ identity.token }}'
    ARM_CLIENT_ID: 00000000-0000-0000-0000-000000000000
    ARM_TENANT_ID: 00000000-0000-0000-0000-000000000000
    ARM_SUBSCRIPTION_ID: 00000000-0000-0000-0000-000000000000
```

- **Subject**: `stack:NAME:plan` for a plan or a drift check, and `stack:NAME:apply` for an apply.
  On Azure, add a federated credential for each to the app registration, with the server's
  `stacks.identity.issuer` as the issuer.
- **Lifetime**: as long as the run may take by the unit's `timeouts`, because a provider reads the
  token once and keeps using it.
- **A secret**: it is scrubbed from what a run shows, and only the unit's own `env` may read it.
  Each one is audited (`stack.identity`).

## Rolling out

A unit is a target of its own in a [rollout](../operations/rollouts.md), named `stack:NAME`. It
joins the first phase that selects it (`target.driver == "terraform"`, `unit.*` or `'true'`), and is planned
once what it needs has applied. Three things set it apart from a host.

### When it is planned

Only when something it is given has changed since it last applied: its files, the shared
ones it uses, its target's `env`, the fleet's `vars`, or an output it reads. A new value of a declared secret does not
count. A unit that is not planned shows as done in its phase. A
[repair](../operations/rollouts.md#repair-what-drifted) plans the units it names.

A host that the target's `served_by` selects does the work, its *runner*: one that is connected and
has OpenTofu. An agent that lives [in a cluster](../agent/server.md#in-cluster-executors) can be one
too. Until there is one, the unit says what each host lacks, and misses its phase as an offline host does. The host
applies nothing of its own meanwhile, and units on one target go up to its `parallel` at a time.

### What asks for approval

- **A delete or a replacement**, in any phase, as `approval` says.
- **The first apply** that would change anything: a unit that already exists elsewhere needs its
  [state](#stack-state-push) first, or it is made a second time. Push the state while the plan
  waits, then choose **Re-plan** on the unit itself. With few resources, `import` blocks in its
  `.tf` files take them over without a state to move: approve the plan if it only imports.
- **A destroy**, always.

The approval is for that very plan. The runner plans again before it applies, and refuses if
anything in it differs. The rest of the phase does not wait: only what needs the unit does.

### When something goes wrong

- **It fails**: what needs it waits. **Retry** plans what is left to do.
- **Its runner disappears during an apply**: the unit fails and stays locked, and no other host
  takes it over. When the runner returns it hands over the state it kept. If its agent was still
  running, the apply ends as usual. If the agent had ended too, nobody knows what the apply did last,
  so the unit stays locked until an admin has looked and unlocks it.
- **The rollout is aborted**: OpenTofu is interrupted, and stops once the resource it is working on
  is done.
- **The rollout is rolled back**: `terraform` units stay as they are, since undoing one may delete what it
  made. Rolling out the older revision plans it, and asks.

### Removing one

Once a rollout without the unit completes, its state is archived and its resources stay
(`removal: keep`). With `removal: purge` the rollout ends with a plan that destroys them, after
every other target has moved off what the unit provided. Set it, and let it apply, before the
commit that removes the directory: the last revision the unit applied is what counts. A unit that
comes back starts with no state.

### Drift

Every `drift.every` the runner plans the unit as it was last applied. A difference is shown on the
unit and stays until someone [repairs](../operations/rollouts.md#repair-what-drifted) it, once its
plan is approved.

## In the UI

**Units** lists each unit with its [state](../operations/README.md#the-overview) and why: changes
to approve, who holds its lock, drift, or in sync. A `terraform` target's own page, under
**Targets**, shows what keeps a host from serving it.

<Screenshot name="units-terraform" alt="The Units page with the Terraform units: each with its state, target and last apply" />

A unit's own page shows its outputs with what reads each one, its resources by module, its state's
versions and its runs. What drifted, and a rollout's plan for it, are told there too.

<Screenshot name="unit-terraform" alt="A Terraform unit's page: its runner, state and lock beside its outputs, and its resources by module" />

## State

A unit's state is kept by the server, in the [bucket or directory](../agent/server.md#stacks) its
server.yaml names. A runner fetches it for one run at a time and hands back every change.

- **Encrypted on the runner**, with the secret
  [`fleet.state.key`](./fleet.md#terraform-spec) names, before it leaves the host. The server
  refuses a state that is not.
- **One writer**: the server holds a lock for the whole run. A runner that loses its connection
  keeps what OpenTofu wrote on its own disk and hands it over when it returns, and the unit stays
  locked until then.
- **Every version is kept** as an object of its own, never overwritten. A state older than the
  newest one, or one with another history, is refused.

### Unlocking by hand

A runner that is gone for good never hands its lock back. An admin can take it away with
**Unlock…** on the unit's page, or `POST /api/v1/stacks/NAME/unlock` and a body of
`{"reason": …, "confirm": "NAME"}`; the reason goes into the audit log.

- **Make sure the run is over first.** If it still goes on, a second one can create the same
  resources twice.
- **What the lost run did may be missing from the state.** The next plan then offers to create it
  again: import it instead.

### stack state push

<CliCommand command="stack state push" />

Gives a unit that already exists elsewhere its state, so Buckle carries on with the same
resources. Run it as root on a host that serves the unit's target, once the unit is in the applied
revision:

```sh
terraform state pull | sudo buckle stack state push grey-site -
```

The unit must not have a state yet; `--replace` puts this one in its place (the old one stays in
the store). The import is in the audit log as `stack.import`, with who ran it.

### stack state pull

<CliCommand command="stack state pull" />

Prints the state decrypted, to inspect it or to take the unit back out of Buckle. It holds
whatever secrets the providers put in it, so it takes root and goes to standard output only.
