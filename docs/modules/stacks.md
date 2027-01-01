# Stacks

A stack is one Terraform root module with one state, in its own directory under `stacks/`. Buckle
plans and applies it with [OpenTofu](https://opentofu.org) on a host the fleet trusts for it (its
[runner](./fleet.md#runners)), beside the modules and workloads that depend on what it creates.

<FileTree>

- stacks/
    - grey-site/
        - stack.yaml
        - main.tf
        - .terraform.lock.hcl
- terraform/
    - record/
        - main.tf

</FileTree>

The directory name must equal the stack's `name`: lower-case letters, digits, `-` and `_`. The
`.tf` files stay an ordinary root module, so editors and `tofu fmt` keep working. Modules that
several stacks share live in `terraform/` and are used by path
(`source = "../../terraform/record"`).

::: warning Before the first stack
Agents older than the version that added `fleet.runners` cannot read a `buckle.yaml` that declares
it, so upgrade them all first. The server needs somewhere to keep the [state](../agent/server.md#stacks).
:::

## stack.yaml

```yaml
name: grey-site
description: DNS for grey.sierrasoftworks.com
runner: home                      # an entry of fleet.runners
labels: { tier: infra }           # stack.labels.* in phase selectors and groups
needs: ['workload:grey']
vars:                             # the root module's input variables
  zone_id: '{{ stacks.dns.outputs.zone_ids["sierrasoftworks.com"] }}'
env:                              # provider credentials
  CLOUDFLARE_API_TOKEN: '{{ secrets.CLOUDFLARE_DNS_TOKEN }}'
approval: if_destructive
health:
  - http: { url: 'https://grey.sierrasoftworks.com' }
```

| Key | Meaning |
|---|---|
| `runner` | **Required.** The [runner](./fleet.md#runners) that plans and applies the stack. |
| `labels`, `tags` | Read as `stack.labels.*` and `stack.tags` where a rollout phase or a group selects stacks, beside `stack.name`, `stack.runner` and `stack.groups`. A label is a string, number or boolean. |
| `needs` | What must apply first: another stack (a bare name or `stack:NAME`), `workload:NAME`, `module:NAME` or `group:NAME`. A stack whose [output](#outputs) is read is needed without being listed. Cycles are rejected. |
| `vars` | The root module's input variables, which may be [templates](./expressions.md#templates) over `stacks`, `secrets`, the fleet's `vars` and `stack`, but not one another. A list or a mapping needs a `type` in the `.tf` files, and one set to `~` keeps its default. Each must be declared by a `variable` block, and each variable without a default must be set here or in a `.tfvars` file. |
| `env` | Environment of the OpenTofu process, over the runner's. The names Buckle sets itself (`TF_HTTP_*`, `TF_CLI_*`, `TF_DATA_DIR`, `TF_ENCRYPTION`, `TF_WORKSPACE`) and `TF_VAR_*` are rejected. |
| `identity.audience` | Has the server sign a token for each run, which `env` reads as `{{ identity.token }}`: see [signing in to a cloud](#signing-in-to-a-cloud). |
| `approval` | `if_destructive` (default) asks when the plan deletes or replaces something, `required` whenever it changes anything. The stricter of this and the phase's own `approval` holds, so a delete asks even in an `auto` phase. |
| `health`, `bake` | [Checks](./health.md) the runner makes once the stack has applied, and how long a rollout watches them after a change. |
| `timeouts` | How long OpenTofu may take: `plan` (default `15m`) and `apply` (default `1h`). |
| `watch.drift` | How often the stack is compared with what exists (default `24h`). Drift is reported, never corrected. |
| `removal` | What happens when the stack leaves the repository: `keep` (default) leaves its resources alone and archives the state, `destroy` destroys them once an operator approves. |

`buckle validate` also reads the `.tf` files. It rejects a `backend` or `cloud` block (Buckle keeps
the state), a `.tfstate` file, a file that does not parse and a shared module that is not in the
repository, and warns when `.terraform.lock.hcl` is missing.

## Outputs

`stacks.NAME.outputs.KEY` reads what a stack published when it last applied, in any template of a
module, a workload or another stack:

```yaml
vars:
  zone_id: '{{ stacks.dns.outputs.zone_id }}'
  origin:  "{{ stacks['grey-site'].outputs.origin }}"    # a name with a hyphen is quoted
```

- **Reading is needing**: the reader waits for the stack as if it listed `stack:NAME` in `needs`.
  So that Buckle can tell which stack that is, an output is always named in full: no loop over
  `stacks`, no name taken from a variable, and none in the fleet's [`vars`](./fleet.md#vars),
  which have no single reader.
- **Sensitive outputs are secrets**: one declared `sensitive = true` may be used only where
  [`secrets`](./secrets.md) may, and shows as a fingerprint in plans. It goes to every host whose
  modules read it: unlike a declared secret, it has no `hosts` to narrow that.

## Signing in to a cloud

A cloud that trusts Buckle's tokens needs no stored credential. The server signs one for each run,
once it is told [where to publish its keys](../agent/server.md#stacks):

```yaml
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
- **Lifetime**: as long as the run may take by the stack's `timeouts`, because a provider reads the
  token once and keeps using it.
- **A secret**: it is scrubbed from what a run shows, and only the stack's own `env` may read it.
  Each one is audited (`stack.identity`).

::: warning Upgrade the agents first
Agents older than the version that added `identity` refuse a repository with a stack that
declares it.
:::

## Rolling out

A stack is a target of its own in a [rollout](../operations/rollouts.md), named `stack:NAME`. It
joins the first phase that selects it (`stack.*`; `'true'` selects every stack too), and is planned
once what it needs has applied. Three things set it apart from a host.

### When it is planned

Only when something it is given has changed since it last applied: its files, `terraform/`, its
runner's `env`, the fleet's `vars`, or an output it reads. A new value of a declared secret does not
count. A stack that is not planned shows as done in its phase. A
[re-apply](../operations/rollouts.md#re-apply-the-stable-revision) plans every stack.

A host its runner selects does the work: one that is connected and has OpenTofu. Until there is
one, the stack says what each host lacks, and misses its phase as an offline host does. The host
applies nothing of its own meanwhile, and stacks on one runner go up to its `parallel` at a time.

### What asks for approval

- **A delete or a replacement**, in any phase, as `approval` says.
- **The first apply** that would change anything: a stack that already exists elsewhere needs its
  [state](#stack-state-push) first, or it is made a second time. Push the state while the plan
  waits, then choose **Re-plan** on the stack itself. With few resources, `import` blocks in its
  `.tf` files take them over without a state to move: approve the plan if it only imports.
- **A destroy**, always.

The approval is for that very plan. The runner plans again before it applies, and refuses if
anything in it differs. The rest of the phase does not wait: only what needs the stack does.

### When something goes wrong

- **It fails**: what needs it waits. **Retry** plans what is left to do.
- **Its runner disappears during an apply**: the stack fails and stays locked, and no other host
  takes it over. When the runner returns it hands over the state it kept.
- **The rollout is aborted**: OpenTofu is interrupted, and stops once the resource it is working on
  is done.
- **The rollout is rolled back**: stacks stay as they are, since undoing one may delete what it
  made. Rolling out the older revision plans it, and asks.

### Removing one

Once a rollout without the stack completes, its state is archived and its resources stay
(`removal: keep`). With `removal: destroy` the rollout ends with a plan that destroys them, after
every other target has moved off what the stack provided. Set it, and let it apply, before the
commit that removes the directory: the last revision the stack applied is what counts. A stack that
comes back starts with no state.

### Drift

Every `watch.drift` the runner plans the stack as it was last applied. A difference is shown on the
stack and nothing is corrected; a re-apply does that, once its plan is approved.

## In the UI

**Stacks** lists each stack with its [state](../operations/README.md#the-overview) and why: changes
to approve, who holds its lock, drift, or in sync. Below them are the runners, with what keeps a host from running stacks.

<Screenshot name="stacks-list" alt="The Stacks page: each stack with its status, resources and last apply, and the runners below" />

A stack's own page shows its outputs with what reads each one, its resources by module, its state's
versions and its runs. What drifted, and a rollout's plan for it, are told there too.

<Screenshot name="stacks-stack" alt="A stack's page: its runner, state and lock beside its outputs, and its resources by module" />

## State

A stack's state is kept by the server, in the [bucket or directory](../agent/server.md#stacks) its
server.yaml names. A runner fetches it for one run at a time and hands back every change.

- **Encrypted on the runner**, with the secret
  [`fleet.stacks.state_key`](./fleet.md#runners) names, before it leaves the host. The server
  refuses a state that is not.
- **One writer**: the server holds a lock for the whole run. A runner that loses its connection
  keeps what OpenTofu wrote on its own disk and hands it over when it returns, and the stack stays
  locked until then.
- **Every version is kept** as an object of its own, never overwritten. A state older than the
  newest one, or one with another history, is refused.

### Unlocking by hand

A runner that is gone for good never hands its lock back. An admin can take it away with
**Unlock…** on the stack's page, or `POST /api/v1/stacks/NAME/unlock` and a body of
`{"reason": …, "confirm": "NAME"}`; the reason goes into the audit log.

- **Make sure the run is over first.** If it still goes on, a second one can create the same
  resources twice.
- **What the lost run did may be missing from the state.** The next plan then offers to create it
  again: import it instead.

### stack state push

<CliCommand command="stack state push" />

Gives a stack that already exists elsewhere its state, so Buckle carries on with the same
resources. Run it as root on a host the stack's runner selects, once the stack is in the applied
revision:

```sh
terraform state pull | sudo buckle stack state push grey-site -
```

The stack must not have a state yet; `--replace` puts this one in its place (the old one stays in
the store). The import is in the audit log as `stack.import`, with who ran it.

### stack state pull

<CliCommand command="stack state pull" />

Prints the state decrypted, to inspect it or to take the stack back out of Buckle. It holds
whatever secrets the providers put in it, so it takes root and goes to standard output only.
