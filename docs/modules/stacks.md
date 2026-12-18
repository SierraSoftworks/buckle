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

::: warning Status
This version of Buckle loads and validates stacks and keeps their [state](#state), but does not
plan or apply them yet: nothing waits for a stack, and its outputs have no value. Agents older than the version that added
`fleet.runners` cannot read a `buckle.yaml` that declares it, so upgrade them first.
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
  [`secrets`](./secrets.md) may, and shows as a fingerprint in plans.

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
