# Selectors and templates

Buckle uses two small languages, each for what it is good at:

- **Selectors** ([filt-rs](https://github.com/SierraSoftworks/filters)) decide *whether*: unit and
  task `when`, groups, phase `select`, the `filter` health check, UI and API ACLs, and `--select`.
- **Templates** ([minijinja](https://github.com/mitsuhiko/minijinja), a Jinja2 implementation)
  decide *what text*: `.j2` files and any string field of a task or var that contains `{{` or `{%`.

## Selectors

```yaml
when: 'target.groups contains "nomad-clients" && target.facts.os.family == "debian"'
when: 'target.facts.hardware.arch in ["x86_64", "aarch64"]'
when: 'target.labels.canary == true || target.id like "pi-*"'
when: '!(target.facts.tailscale.tags contains "tag:no-backup")'
when: 'target.facts.hardware.disk.root.free_percent > 10'
```

| Operator | Meaning |
|---|---|
| `&&`, `\|\|`, `!` | And, or, not. |
| `==`, `!=` | Equality; strings compare case-insensitively. |
| `>`, `>=`, `<`, `<=` | Ordering. |
| `contains`, `in` | A string contains a substring, or a list contains a value (`a in b` is `b contains a`). |
| `startswith`, `endswith` | String prefix and suffix tests. |
| `like` | Glob match with `*` and `?`. |
| `matches` | Regular expression match. |
| `contains_cs`, `in_cs`, `startswith_cs`, `endswith_cs`, `like_cs` | Case-sensitive variants. |

A property that does not exist is `null`, which is falsy, so `target.facts.cloud.provider == "oci"`
is simply false on a host without a cloud provider. Write YAML selectors in single quotes so the
double quotes inside them survive.

### What a selector can read

| Key | Value |
|---|---|
| `target.id` | The name of the target: a host, a cluster or a `terraform` target. |
| `target.driver` | `host`, `nomad`, `kubernetes`, `terraform` or a [plugin's](./plugins.md). |
| `target.labels.*` | Its labels. A host's are the agent's seed labels, overridden by those set in the UI, and typed like YAML scalars. A [reserved](./fleet.md#trust) label is only ever the server's. |
| `target.groups` | The [groups](./fleet.md#groups) it belongs to (a list, for `contains`). |
| `target.facts.*` | A host's [facts](../agent/facts.md), flattened to dotted keys. Lists can be tested with `contains` but not indexed. |
| `unit.id`, `unit.path`, `unit.driver`, `unit.labels.*` | The unit in hand (`unit.path` is `nomad/grafana`). |
| `vars.*` | The target's variables (scalars and lists). |
| `secrets.NAME` | A secret, comparable but never printable; `secrets.NAME.present` and `secrets.NAME.fingerprint` for "is it set" and "did it rotate". |
| `task.kind`, `task.id`, `task.tags` | The task in hand, in a task's `when` and for `--select`. |

`buckle validate` refuses any other key, and says what a 2.x name is called now.

### One namespace for every driver

A unit's `when` only ever sees its own driver's targets. Groups and rollout phases see all of them:

- **Hosts** are rolled out whole, so `unit.*` is `null` for them: `unit.labels.tier == "web"`
  matches no host.
- **Clusters and `terraform` targets** are rolled out one unit at a time, so both `target.*` and
  `unit.*` are set.
- **`target.driver`** tells them apart. Without it, a selector such as
  `target.labels.site == "home"` takes the hosts, clusters and `terraform` targets of that site.

```yaml
- name: canary
  select: 'target.labels.canary == true || unit.labels.tier == "staging"'
- name: infrastructure
  select: 'target.driver == "terraform"'
```

A negation is true for whatever lacks the key, so name the driver beside it:
`target.driver == "host" && !(target.labels.canary == true)`.

### Trust selectors

A target's `served_by`, a pool's `when`, and the `allow` of an identity or a secret decide who is
handed something. They read `plugin.*` and nothing else: see [Trust](./fleet.md#trust).

## Templates

Task fields are templated only when they contain `{{` or `{%`, so plain values cost nothing:

```yaml
- apt.repository:
    name: hashicorp
    uri: https://apt.releases.hashicorp.com
    suites: ['{{ target.facts.os.codename }}']
- swap.file:
    path: /swapfile
    size_mb: '{{ vars.swap_mb }}'       # rendered, then converted to the number the field expects
```

A rendered field takes the type its schema declares, so `'{{ vars.swap_mb }}'` reaches `swap.file`
as the number `512`. A template can read `target`, `unit` and
`vars`, and the [outputs](./terraform.md#outputs) of `terraform` units as
`units['terraform/NAME'].outputs.KEY`; templates (`.j2` files) can also read `secrets`.

```jinja2
{# host/nomad/nomad.hcl.j2 #}
# {{ buckle_managed }}
datacenter = "{{ vars.nomad_datacenter }}"
data_dir   = "{{ vars.nomad_data_dir }}"
bind_addr  = "{{ target.facts.tailscale.ips | first }}"

server {
  enabled = {{ "true" if "nomad-servers" in target.groups else "false" }}
  encrypt = "{{ secrets.NOMAD_ENCRYPT_KEY }}"
  server_join {
    retry_join = {{ vars.nomad_server_peers | to_json }}
  }
}
```

Undefined variables are errors (strict mode), which fail the plan of the unit that uses them and
leave every other unit alone. When the missing value is a fact that a unit this one `needs`
will provide during the same run, the unit is deferred instead.

Templates may `{% include %}` and `{% import %}` other `.j2` files of the same unit, by their
path in the unit's folder.

### Filters

Every [minijinja built-in filter](https://docs.rs/minijinja/latest/minijinja/filters/index.html)
(`default`, `join`, `items`, `map`, `select`, `sort`, `upper`, `replace`, `indent`, `first`, …) is
available, plus:

| Filter | Example | Result |
|---|---|---|
| `to_json` | `vars.peers \| to_json` | Compact JSON. |
| `to_nice_json` | `vars.config \| to_nice_json` | Indented JSON. |
| `to_yaml` | `vars.config \| to_yaml` | YAML. |
| `bool` | `vars.flag \| bool` | `"yes"`, `"on"`, `"1"`, `"true"` → `true`. |
| `ternary` | `vars.enabled \| ternary("on", "off")` | The first value when truthy, else the second. |
| `regex_replace` | `target.id \| regex_replace("-\\d+$", "")` | Replace every match. |
| `regex_search` | `vars.version \| regex_search("^2\\.")` | Whether the pattern matches. |
| `basename`, `dirname` | `vars.path \| basename` | Path components. |
| `comment` | `vars.notice \| comment("// ")` | Prefix every line (default `# `). |

`buckle_managed` is a global holding a "Managed by Buckle. Local changes will be overwritten."
banner for the top of generated files.
