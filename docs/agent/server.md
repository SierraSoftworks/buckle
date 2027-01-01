# The server

The server watches a Git repository, builds a revision from every commit, orchestrates rollouts
across the agents, and serves the REST API and web UI. It is one process with its state in a
SQLite database under `data_dir`; a restart mid-rollout resumes where it left off.

## server

<CliCommand command="server" />

The server listens on two ports: gRPC for agents (`listen.grpc`, conventionally `7700`) and HTTP
for the API and UI (`listen.http`, conventionally `7701`). It shuts down gracefully on `SIGTERM`.

`GET /readyz` on the HTTP port says whether the server can do its work, for a scheduler's health
check; see [upgrading](../operations/upgrading.md#readiness), which also covers the database
snapshot an upgrade keeps and running the server as a unit of its own fleet.

## server.yaml

Values are YAML. Any string may contain `${{ env.NAME }}`, replaced with that environment variable
after parsing; an unset variable is a start-up error. Unknown keys are rejected.

```yaml
listen:
  grpc: "0.0.0.0:7700"
  http: "0.0.0.0:7701"
  tls:
    mode: auto                      # auto | files | none
    # cert: /secrets/server.crt     # mode: files
    # key:  /secrets/server.key
data_dir: /data

source:
  git:
    url: https://github.com/example/fleet-config.git
    branch: main
    poll: 30s
    fetch_timeout: 2m
    credentials: { token: "${{ env.GIT_TOKEN }}" }
    webhook_secret: "${{ env.GIT_WEBHOOK_SECRET }}"
  # path: /srv/buckle-config        # instead of git: a local directory

agents:
  auth: [tailscale, token]
  bootstrap_token: "${{ env.BUCKLE_BOOTSTRAP_TOKEN }}"
  registration: auto                # auto | approve
  tailscale:
    allowed_tags: ["tag:buckle"]
    allowed_users: ["ops@example.com"]
    provisioning:                   # Add an agent joins hosts to the tailnet
      client_id: "${{ env.TS_OAUTH_CLIENT_ID }}"
      client_secret: "${{ env.TS_OAUTH_CLIENT_SECRET }}"
  join:
    server_url: http://buckle.example.ts.net:7700
  # tailscale_socket: /var/run/tailscale/tailscaled.sock
  # trusted_proxies: ["tag:nomad-tailscale"]   # agents behind a Tailscale Service (PROXY protocol v2)
  # local_runs: { apply: off }      # no `buckle apply` from a host's own command line
  minimum_agent_version: "2.0.0"
  desired_version: "2.3.1"
  disconnect_timeout: 10m
  apply_timeout: 30m

web:
  base_url: https://buckle.example.com
  trust_proxy: true
  trusted_proxy_hops: 1
  user_acl:  'claims.email endswith "@example.com"'
  admin_acl: '"buckle-admins" in claims.groups'
  oidc:
    endpoint: https://auth.example.com
    client_id: buckle
    client_secret: "${{ env.OIDC_CLIENT_SECRET }}"
    scopes: [openid, profile, email, groups, offline_access]
  environment: { name: Production, colour: "#c62828" }

secrets:
  providers:
    file: { root: /secrets }
    env:
      allow: ["FLEET_*"]
      deny: [AWS_SECRET_ACCESS_KEY]
    # exec: { allow: ["op"] }       # local development only

telemetry:
  otlp_endpoint: http://otel-collector.example.internal:4317
  otlp_headers: { x-honeycomb-team: "${{ env.HONEYCOMB_KEY }}" }
  trace_url_template: https://ui.honeycomb.io/example/environments/prod/trace?trace_id={trace_id}

identity:
  issuer: https://buckle.example.ts.net
  ttl: 15m

stacks:
  state:
    store: s3                       # s3 | disk
    endpoint: https://s3.eu-central-003.backblazeb2.com
    region: eu-central-003
    bucket: example-stacks
    access_key_id: "${{ env.STACKS_KEY_ID }}"
    secret_access_key: "${{ env.STACKS_KEY }}"
  identity:
    issuer: https://identity.example.com
    publish:
      endpoint: https://s3.eu-central-003.backblazeb2.com
      region: eu-central-003
      bucket: example-identity
      access_key_id: "${{ env.IDENTITY_KEY_ID }}"
      secret_access_key: "${{ env.IDENTITY_KEY }}"
```

### listen

| Key | Default | Description |
|---|---|---|
| `grpc` | **required** | Address for agent connections: a tailnet address, a LAN address, or `0.0.0.0` in a container. |
| `http` | **required** | Address for the API and web UI. |
| `tls.mode` | `auto` | `auto` generates a certificate under `data_dir` on first start (agents pin its fingerprint); `files` uses `cert` and `key`; `none` is plaintext, for agents that only arrive over a tailnet. |
| `tls.cert`, `tls.key` | | PEM certificate and key for `mode: files`. |

`data_dir` (default `/data`) holds the database, the Git clone, built revisions and the generated
certificate. Back it up. An upgrade that changes the database's schema keeps a snapshot of it
there, which the previous version puts back when it is started again
([downgrading](../operations/upgrading.md#downgrading)).

### source

Exactly one of `git` and `path`.

| Key | Default | Description |
|---|---|---|
| `git.url` | **required** | The repository to watch. |
| `git.branch` | `main` | Every new commit on this branch becomes a revision, oldest first. |
| `git.poll` | `30s` | How often to fetch. |
| `git.fetch_timeout` | `2m` | A fetch running longer is interrupted and retried at the next poll. |
| `git.credentials` | | `{ token }` for HTTPS token auth, or `{ username, password }`. |
| `git.webhook_secret` | | Enables `POST /api/v1/webhooks/source`, verified with this HMAC secret (GitHub's `X-Hub-Signature-256`), which fetches at once. |
| `path` | | A local directory to watch instead, for development or a CI job that already checked out the repository. |

A commit that fails to load is stored as a **rejected** revision, shown in the UI with its errors,
and the fleet stays on the last valid one.

### agents

| Key | Default | Description |
|---|---|---|
| `auth` | `[tailscale, token]` | How agents may authenticate; chosen per connection. `workload_identity` admits [in-cluster executors](#in-cluster-executors). |
| `bootstrap_token` | | Lets a new host enrol over token auth. It only ever creates hosts: an id that is already registered must present its own per-host token. |
| `registration` | `auto` | `auto` makes a new host active at once; `approve` keeps every new host pending until an admin approves it. |
| `tailscale.allowed_tags` | `[]` | Tailnet nodes with one of these ACL tags may register (the `tag:` prefix is optional). |
| `tailscale.allowed_users` | `[]` | Tailnet nodes owned by one of these login names may register. With both lists empty, every new tailnet node waits for approval. |
| `tailscale.provisioning` | | A Tailscale OAuth app that issues the auth key a [join command](../operations/bootstrapping.md) uses to put a new host on the tailnet; see below. |
| `join.server_url` | `web.base_url`'s host, `listen.grpc`'s port | The gRPC URL join commands point agents at. |
| `join.install_url` | this server's release | The directory `install.sh` and `install.ps1` are fetched from (a mirror, say). |
| `join.ttl` | `1h` | How long a join command's single-use keys work; at most an hour. |
| `tailscale_socket` | `/var/run/tailscale/tailscaled.sock` | The `tailscaled` LocalAPI socket used to identify tailnet peers. |
| `trusted_proxies` | `[]` | TCP proxies in front of the gRPC port (a Tailscale Service host) whose connections may open with a PROXY protocol v2 header; whois then identifies the agent by the forwarded address. Entries are `tag:…` (matched by whois on the proxy), IP addresses or CIDR ranges. Other peers' headers are never read. |
| `local_runs.apply` | `on` | Whether root on a host may [re-apply the revision the host is on](./local.md#on-a-host-with-an-agent) with `buckle apply` there. `off` refuses it on every host; planning and health checks from the command line always work. |
| `minimum_agent_version` | | Older agents are refused (before anything is recorded, so they can enrol once upgraded). |
| `desired_version` | server's version | The version the UI offers when an admin upgrades an agent. |
| `disconnect_timeout` | `10m` | A host disconnected this long in the middle of its wave counts as failed, and a cluster whose steward stays away this long is leased to another host. |
| `apply_timeout` | `30m` | A host applying this long without a result counts as failed. |

#### In-cluster executors

An agent that serves a cluster from inside it, its executor (a Nomad job, a Kubernetes Deployment),
authenticates with the token its scheduler gives it rather than a per-host token, so nothing is kept
in the container. With `workload_identity` in `agents.auth`, an agent that presents such a token is
accepted when one of the fleet's [issuers](../units/fleet.md#issuers) signed it:

- the token is signed (RS, PS, ES or EdDSA) by a key from the issuer's `jwks` or `keys`, or a
  key set learned from the executor, and carries `aud: buckle`, a live `exp` and the issuer's
  `issuer`;
- `plugin.issuer` is the issuer's name, and `plugin.subject` is `namespace/job` from a Nomad
  identity's `nomad_namespace` and `nomad_job_id` claims, else `sub`.

The token says who the agent is, and each target's `served_by` whom it takes. The selector has to
name such an agent, by `plugin.issuer` and `plugin.subject`; one written for hosts never lets it in.

- **Selected** by a target, it is enrolled active under its `host_id` on first contact. It takes the
  [lease](../units/fleet.md#stewards) of those targets (over any outside host, as soon as it
  connects), runs no host units, and gets no host secrets.
- **Not selected**, it stays connected and idle, and the server stores nothing of it.
  `GET /api/v1/plugins` lists it with the selector that would let it serve; it starts once a
  commit has that.
- **Refused**, it is audited as `plugin.refused`, a few times an hour at most.
- **Revoked** by a commit that takes it out of `served_by`, or its key out of the issuer's `keys`,
  once the rollout of that commit is done: until then the one before is in force too. To stop a plugin
  at once, stop its job and revoke what it holds at the cluster. Deleting the service account alone is
  not enough: a token it already has counts until it ends.
- **Two of one name** end each other's sessions, which is audited as `plugin.contested`.

Its session ends with the token. The agent presents a renewed one from `token_file` within the
session, so a scheduler that renews the file in time keeps it connected. An enrolled `host_id`
belongs to one issuer and subject: after renaming the job or service account, forget the old one on
**Targets** or choose another `host_id`.

A server that cannot reach the cluster pins the issuer's `keys`, without a `jwks`. The agent relays the key set it
reads inside the cluster (`workload_identity.jwks_url`), and the server keeps it once the token has
verified against a key it already trusted and the relayed set holds that same key. So it follows key
rotation, for that one agent only, and a changed declaration starts from its own `keys` again. Each
set it brings is audited as `issuer.keys`, with the ids of its keys. A token counts for 24 hours at
most.

**Add a cluster** on **Targets** (or `GET /api/v1/targets/{id}/executor`) renders a Nomad
executor: a `buckle-executor` job running `ghcr.io/sierrasoftworks/buckle` with a `buckle`
workload identity and the Task API, the ACL policy attached to the job, the two commands that
install them (`nomad acl policy apply -job …`, `nomad job run …`), and the `fleet.issuers` entry and
`served_by` it goes by. Re-run the job with a newer image tag to upgrade it. Units that list a
namespace or a policy need a management token, which the executor's policy does not grant. For a
Kubernetes cluster it renders a `buckle-system` namespace with a `buckle-executor` ServiceAccount and
Deployment (the agent config in a ConfigMap, a projected token with audience `buckle`), a
ClusterRoleBinding to `cluster-admin`, and the `kubectl apply` commands; the server reads the
ServiceAccount keys from the API server's `/openid/v1/jwks`.

**For a `terraform` target**, give an executor a `state_dir` that outlives its container, and never
run two at once (`strategy: Recreate`, no canary): it keeps there what it has yet to hand over. One
that comes back without it fails the apply it had begun, and the unit stays locked until an operator
[unlocks it](../units/terraform.md#unlocking-by-hand).

#### Tailscale provisioning

With `tailscale.provisioning`, **Add an agent** puts a single-use Tailscale auth key into the join
command, so a new host joins the tailnet and enrols in one paste. The OAuth client secret never
leaves the server; the key works once and expires within the hour. `flow` picks how the key is
issued:

- **`app`** (default): Tailscale's [device provisioning](https://tailscale.com/docs/features/oauth-apps/device-provisioning)
  flow. Each command asks the admin creating it to consent in Tailscale.
  1. Create an OAuth app with scope `auth_keys:create:once` and redirect URI
     `{web.base_url}/api/v1/join/tailscale/callback`.
  2. The node is owned by the consenting admin and advertises one of `tags`, so `allowed_tags`
     admits it. The admin must own those tags in the tailnet policy's `tagOwners`.
- **`client`**: an [OAuth client](https://tailscale.com/kb/1215/oauth-clients) with the
  `auth_keys` scope and the tags assigned. The server mints a tagged, pre-approved key itself,
  with no consent step and no `web.base_url` needed.

```yaml
agents:
  tailscale:
    allowed_tags: ["tag:buckle"]
    provisioning:
      flow: client
      client_id: "${{ env.TS_OAUTH_CLIENT_ID }}"
      client_secret: "${{ env.TS_OAUTH_CLIENT_SECRET }}"
```

| Key | Default | Description |
|---|---|---|
| `flow` | `app` | `app` (admin consents per command) or `client` (server mints tagged keys). |
| `client_id`, `client_secret` | | The OAuth app's or client's credentials. |
| `tags` | `allowed_tags` | The tags the wizard offers; the first is the default. Required for `client`. |
| `node_attributes` | `[]` | `custom:…` attributes stamped on the node (`app` only); each must be on the app's `allowedNodeAttributes`. |

Per-host labels, pauses and notes are managed in the UI and stored in the database, not here.

### web

| Key | Default | Description |
|---|---|---|
| `base_url` | | The URL operators use; needed for the OIDC redirect. |
| `trust_proxy` | `false` | Take the client address from `X-Forwarded-For`. |
| `trusted_proxy_hops` | `1` | How many reverse proxies append to `X-Forwarded-For`; the client is the entry this many places from the right. |
| `user_acl` | everyone signed in | A filter over `claims.*`, `client_ip`, `method` and `path` deciding who may read. |
| `admin_acl` | nobody (with OIDC) | Who may approve, reject, pause, roll back and manage hosts. Without OIDC, absent means everybody. |
| `oidc.endpoint` | | The issuer; discovery is read from `/.well-known/openid-configuration`. |
| `oidc.client_id`, `oidc.client_secret` | | The confidential client registered for Buckle, with redirect URI `{base_url}/api/v1/auth/callback`. |
| `oidc.scopes` | `[openid, profile, email]` | Add `groups` (or whatever your provider calls it) for group-based ACLs, and `offline_access` for long sessions. |
| `environment.name` | | A tag beside the Buckle name in the UI and its tab title, e.g. `Production`. |
| `environment.colour` | neutral | The tag's fill, `#rgb` or `#rrggbb`; its text is black or white, whichever reads better. |

Sign-in uses the authorization code flow with PKCE; the session lives in HTTP-only cookies and
the browser never sees a token. Omitting `oidc` turns sign-in off for local development.

### secrets

Where the server may read the fleet secrets `buckle.yaml` references. See
[Secrets](../units/secrets.md).

| Key | Description |
|---|---|
| `providers.file.root` | `{ file: … }` references resolve under this directory and may not leave it. Without it, any file the server can read is allowed (and the server warns). |
| `providers.env.allow` | When set, the only variables `{ env: … }` may read: exact names, or prefixes ending in `*`. |
| `providers.env.deny` | Never readable; wins over `allow`. The server's own variables (`BUCKLE_*`, `GIT_TOKEN`, `OIDC_CLIENT_SECRET` and every `${{ env.NAME }}` this file reads) are always denied. |
| `providers.exec.allow` | Programs `{ exec: [...] }` may run. Off unless listed; meant for local development. |

### telemetry

| Key | Description |
|---|---|
| `otlp_endpoint` | Where to export traces, metrics and logs (logs also go to stdout). `--otel-endpoint` and `OTEL_EXPORTER_OTLP_*` take precedence. |
| `otlp_headers` | Extra OTLP headers, such as an API key. Values are redacted in logs. |
| `trace_url_template` | A link to one trace in your tracing UI, containing `{trace_id}`. The UI links every rollout and run to its trace. |

A rollout is one trace, from the server's `rollout.run` span down through every agent's unit,
task and health check spans. The server also exports two gauges: `buckle.rollout.hosts` (by
rollout, phase and state) and `buckle.agent.connected`.

### identity

The server issues short-lived JWTs that agents exchange for cluster credentials, so no Nomad or
Kubernetes token is stored anywhere. It signs; it holds nothing that can reach a cluster. The same
tokens serve any other service that trusts the issuer, through
[`fleet.identities`](../units/fleet.md#identities).

| Key | Default | Description |
|---|---|---|
| `issuer` | `web.base_url`, else `buckle` | The tokens' `iss`, and the base URL clusters fetch `/.well-known/openid-configuration` and `/.well-known/jwks.json` from. |
| `ttl` | `15m` | How long a token lives (1m to 1h). Agents fetch one before a plan, apply or health pass and reuse it while it lasts. |

**Issue.** An agent calls `IssueIdentity { target, purpose }`. The server grants it only for a
cluster target declared in a revision the host may fetch, with `identity: buckle_jwt`, and only
when the host matches the target's `served_by` selector (purposes `read`, `deploy`, `acl` and
`node`) or is one of its `hosts` (`drain`, for its own node). `served_by` is a
[trust selector](../units/fleet.md#trust), so nothing the agent reports about itself earns a
grant, and `acl` and `node` are never issued for a scoped target. `IssueIdentity { audience }` instead names a
`fleet.identities` entry, granted when the host matches its `allow`. Grants and refusals are
audited (`identity.issued`, `identity.denied`).

| Claim | Value |
|---|---|
| `iss` | `identity.issuer` |
| `sub`, `host` | The requesting host, e.g. `pi-1`. |
| `aud` | The cluster target, e.g. `home-nomad`, or the identity's audience. |
| `tags` | The host's verified Tailscale tags (`[]` when it did not connect over Tailscale). |
| `labels` | The host's [reserved labels](../units/fleet.md#trust), as set on the server, e.g. `{"zone": "home"}`. |
| `target`, `cluster` | Cluster tokens only: the target, and the cluster it is on (differs for a scoped target). |
| `purpose` | Cluster tokens only: `read`, `deploy`, `node`, `acl` or `drain`. |
| `rollout` | Cluster tokens only: the rollout the credential serves, when any. |

**Keys.** One ES256 key at `data_dir/identity/signing.key`, generated on first start and
published at `/.well-known/jwks.json` and, as PEM, at `/.well-known/buckle-identity.pem`. To
rotate, move `signing.key` to `retired.key` and restart (both keys are published, the new one
signs); delete `retired.key` and restart again once a TTL has passed.

**Nomad trust.** A `jwt` auth method holding Buckle's public keys (Nomad needs no URL) and a
binding rule per purpose; the agent logs in at `/v1/acl/login` with auth method `buckle`. Created
once with a management token, alongside the `buckle-read`, `buckle-deploy` and `buckle-drain`
ACL policies the rules bind to. Executors plan and apply with `deploy` (Nomad's job plan needs
`submit-job`; it has no plan-only capability), run actions with `deploy` too (a task
`action` block needs `alloc-exec`, which namespace `write` grants, and `alloc-node-exec` for
`raw_exec` tasks) and run health checks with `read`. Health reads
Buckle's index variable, which a namespace `read` policy does not grant, so `buckle-read` adds
variable reads:

```hcl
namespace "*" {
  policy = "read"
  variables {
    path "*" { capabilities = ["read", "list"] }
  }
}
node { policy = "read" }
```

```json
{
  "JWTValidationPubKeys": ["-----BEGIN PUBLIC KEY-----\n…\n-----END PUBLIC KEY-----\n"],
  "SigningAlgs": ["ES256"],
  "BoundIssuer": ["https://buckle.example.ts.net"],
  "BoundAudiences": ["home-nomad"],
  "ClaimMappings": { "purpose": "purpose", "host": "host" }
}
```

```sh
nomad acl auth-method create -name buckle -type JWT -max-token-ttl 15m \
  -token-locality global -config @buckle-auth.json
for purpose in read deploy drain; do
  nomad acl binding-rule create -auth-method buckle -bind-type policy \
    -bind-name "buckle-$purpose" -selector "value.purpose == \"$purpose\""
done
```

To bind on where a host sits as well, map the claims in (`"ClaimMappings": { "/labels/zone":
"zone" }`, a JSON pointer into `labels`; `"ListClaimMappings": { "tags": "tags" }`) and select on
them: `value.purpose == "deploy" and value.zone == "home"`, `"tag:nomad" in list.tags`.

Nomad serves and writes ACL policies only to management tokens, so a unit that lists a
`*.policy.hcl` plans and applies it with a separate `acl` credential, which executors request only
for those units. Bind it to a management token; without the rule, such a unit fails to
plan at login and every other unit is unaffected:

```sh
nomad acl binding-rule create -auth-method buckle -bind-type management \
  -selector 'value.purpose == "acl"'
```

**Kubernetes trust.** A structured authentication config trusting the issuer, with RBAC bound to
the mapped users (`buckle:pi-1`) or groups (`buckle:deploy`). The API server fetches the discovery
document over HTTPS, so `issuer` must be an HTTPS URL it trusts: serve the HTTP listener through
`tailscale serve` for a publicly trusted tailnet certificate, or pin a private CA in
`certificateAuthority`. k3s takes the file as `--kube-apiserver-arg=authentication-config=…`.

```yaml
apiVersion: apiserver.config.k8s.io/v1
kind: AuthenticationConfiguration
jwt:
  - issuer: { url: https://buckle.example.ts.net, audiences: [lab-k3s] }
    claimMappings:
      username: { claim: sub, prefix: "buckle:" }
      groups: { expression: '["buckle:" + claims.purpose]' }
```

Executors plan and apply as `buckle:deploy` (a dry-run apply needs the same rights as the apply)
and run health checks as `buckle:read`, which reads the objects and the index ConfigMap:

```sh
kubectl create clusterrolebinding buckle-deploy --clusterrole=cluster-admin --group=buckle:deploy
kubectl create clusterrolebinding buckle-read --clusterrole=view --group=buckle:read
kubectl create clusterrole buckle-nodes --verb=list --resource=nodes
kubectl create clusterrolebinding buckle-nodes --clusterrole=buckle-nodes --group=buckle:read
```

`view` leaves out nodes. Without `buckle-nodes` the target says that it cannot list its
[machines](../units/fleet.md#machines-and-readiness), and goes by its `hosts` alone.

#### Node operations

A [`cluster.node`](../units/tasks/commands.md#cluster-node) task reaches the server as
`NodeOperation { cluster, op }`. The server checks the host against the cluster's `hosts`, picks
a join's pool from [`pools`](../units/fleet.md#node-pools) and hands the operation to the
cluster's steward, which acts with a `node` credential. No host holds one. A rollout draining a
node around a disruptive run ([`maintenance`](../units/fleet.md#node-maintenance)) asks the
same steward with the same credential, so it needs nothing more.

- **Nomad**: bind `node` to a policy with `node { policy = "write" }`, which covers eligibility,
  drains and client introduction tokens:

  ```sh
  nomad acl policy apply buckle-node - <<< 'node { policy = "write" }'
  nomad acl binding-rule create -auth-method buckle -bind-type policy -bind-name buckle-node \
    -selector 'value.purpose == "node"'
  ```

  Introduction tokens only gate joining once the servers set
  `client_introduction { enforcement = "strict" }`.
- **Kubernetes**: bind the group `buckle:node` to a ClusterRole that may `get` and `patch`
  `nodes`, `list` and `delete` `pods` (a drain past its deadline), `create` `pods/eviction`, and
  a Role in `kube-system` that may `create` `secrets` (bootstrap tokens).
- **`drain`**: the older purpose that handed a node's own host `node:write` through
  `command.run`. Once a fleet's units use `cluster.node`, delete its binding rule and policy;
  the server keeps issuing it until then.

#### Scoped targets

A [scoped target](../units/fleet.md#scoped-targets) is only as narrow as the policy the cluster
binds to it. Its tokens have the target as `aud` and `target`, and the cluster as `cluster`.

- **Nomad**: list every target in `BoundAudiences`, map the claim in (`"ClaimMappings": {
  "target": "target", … }`), and bind per target. Binding rules add up, so the cluster's own rules
  must name it too, or a scoped token also matches them:

  ```sh
  nomad acl binding-rule create -auth-method buckle -bind-type policy -bind-name buckle-deploy \
    -selector 'value.target == "nomad" and value.purpose == "deploy"'
  nomad acl binding-rule create -auth-method buckle -bind-type policy -bind-name buckle-deploy-public \
    -selector 'value.target == "nomad-public" and value.purpose == "deploy"'
  ```

  ```hcl
  # buckle-deploy-public, for scope: { namespaces: [edge, public] }
  namespace "edge" {
    policy = "write"
    variables { path "*" { capabilities = ["read", "write", "destroy", "list"] } }
  }
  namespace "public" {
    policy = "write"
    variables { path "*" { capabilities = ["read", "write", "destroy", "list"] } }
  }
  ```

  The target's index variable (`buckle/<target>/index`) lives in the first namespace it lists.
- **Kubernetes**: list every target under `audiences`, put the target in the group
  (`'["buckle:" + claims.target + ":" + claims.purpose]'`), and bind it in each namespace with a
  RoleBinding instead of a ClusterRoleBinding (`kubectl create rolebinding buckle-deploy -n team-a
  --clusterrole=admin --group=buckle:lab-k3s-team-a:deploy`). The index ConfigMap lives in the
  first namespace listed.

An executor on a cluster node finds the API server and its CA in the node's kubeconfig
(`KUBECONFIG`, `/etc/rancher/k3s/k3s.yaml`, `~/.kube/config`), so `api` may be left out; with
`identity: local` it uses that kubeconfig's own credentials instead (root's on a k3s server).

### stacks

Where the state of the fleet's [`terraform` units](../units/terraform.md#state) is kept. Without `stacks.state`
the server runs none: a state cannot be made again, so where it goes is never a guess.

| Key | Default | Description |
|---|---|---|
| `state.store` | **required** | `s3` keeps it in a bucket (Backblaze B2, Garage, AWS); `disk` under `stacks/` in `data_dir`, which then has to be backed up. |
| `state.endpoint`, `state.region`, `state.bucket` | **required** for `s3` | The bucket, as the provider gives it. |
| `state.access_key_id`, `state.secret_access_key` | **required** for `s3` | A key that may list, read and write the bucket. It never needs to delete. |
| `state.prefix` | | Goes before every object's name, for a bucket shared with something else. |
| `state.path_style` | `true` | `false` puts the bucket in the host name instead of the path. |
| `identity.issuer` | **required** in `identity` | The `iss` of [`terraform` units' tokens](../units/terraform.md#signing-in-to-a-cloud): the public https address that serves what `publish` holds. |
| `identity.publish` | **required** in `identity` | The bucket the public keys go to, with the keys of `state` other than `store`. The access key only needs to write. |

- **The lock is the server's**, not the bucket's, so any S3 service will do. Point only one Buckle
  server at a prefix.
- **An unreachable bucket loses nothing**: a new state is on the server's disk before the runner
  is told it is safe, and is uploaded when the bucket answers. The unit stays locked until then.
- **States arrive encrypted** with a key only the runners get, so the bucket's owner cannot read
  them.

With `stacks.identity`, the server signs a token for each run of a `terraform` unit that declares an
`identity`, with a key that is not the one of [identity](#identity):

- **Keys**: one RSA key of 4096 bits (RS256, which Azure requires) at
  `data_dir/identity/stacks.key`, made on first start. A smaller one is refused. To rotate, move it
  to `stacks.retired.key` and restart; delete that a day later and restart again.
- **Published, not served**: a cloud reads `.well-known/openid-configuration` and
  `.well-known/jwks.json` under `issuer` over the internet, where the server need not be. It writes
  both to the bucket at start and daily, and logs a warning when `issuer` does not serve them.
- **Guard the bucket**: whoever can write those two files can sign in as any of them, so keep it
  apart from buckets that others write to.

### notifications

What the UI's **Needs attention** bell lists also leaves the server: each item sends
`attention.opened` once when it appears and `attention.resolved` once when it is gone (after a
minute's absence, so an agent that reconnects at once repeats nothing). The bell and webhooks
read the same list (`GET /api/v1/attention`).

```yaml
notifications:
  webhooks:
    - name: automate
      url: https://automate.example.ts.net/hooks/buckle
      secret: "${{ env.BUCKLE_WEBHOOK_SECRET }}"
      timeout: 10s
```

| Key | Default | Description |
|---|---|---|
| `webhooks[].name` | **required** | Unique; names the webhook in logs and on the attention list. |
| `webhooks[].url` | **required** | An http(s) URL. A tailnet address keeps the receiver off the internet. |
| `webhooks[].secret` | **required** | Signs each body as `X-Hub-Signature-256: sha256=<hex HMAC-SHA256>`, as GitHub does. |
| `webhooks[].timeout` | `10s` | How long one attempt may take. |

**Items.** Registrations waiting, agents offline for 10 minutes, unexpected agent versions,
failing health checks (informational ones included), held health, failing units on clusters, the
live rollout's failed, held or stale-plan hosts, plans waiting for approval, a paused rollout,
units that failed to apply and are not in it, clusters no connected agent serves, a schedule whose latest run was
skipped, a refused identity (for a day, or until a grant), a suspended unit past
its review date, and a webhook failing for 5 minutes.
Each has a stable `id` (`host/pi-1/offline`), a `kind`, a `tone` (`danger`, `warn`, `info`), a
`subject` (`{ kind: host|cluster|rollout|schedule|webhook, id }`), a `summary`, and `since` when
the condition's start is known.

**Delivery.** Events wait in an outbox in the database and go to each webhook in order, at least
once: a 2xx answer delivers, anything else retries after 15s, doubling to an hour, for a day.
Receivers dedupe by `X-Buckle-Delivery`. Sending never holds up a rollout.

```http
POST /hooks/buckle
Content-Type: application/json
X-Buckle-Event: attention.opened
X-Buckle-Delivery: 7f9c…
X-Hub-Signature-256: sha256=…

{"event": "attention.opened", "delivery": "7f9c…", "at": "2026-11-22T10:00:00Z",
 "item": {"id": "host/pi-1/offline", "kind": "offline", "tone": "warn",
          "subject": {"kind": "host", "id": "pi-1"}, "summary": "agent offline",
          "since": "2026-11-22T09:49:12Z", "opened_at": "2026-11-22T10:00:00Z"},
 "url": "https://buckle.example.ts.net/targets/pi-1",
 "server": {"url": "https://buckle.example.ts.net", "version": "2.18.0"}}
```

`attention.resolved` carries the item as last listed and `resolved_at`. `url` is absolute when
`web.base_url` is set.

## API

The UI is a client of the REST API under `/api/v1`, which you can script against with the same
session cookie or behind the same ACLs. Useful endpoints:

| Route | Purpose |
|---|---|
| `GET /api/v1/overview` | What the Overview shows, in one answer: the fleet, the rollout in progress (or the newest) without its diffs, the newest revisions with their rollouts, and what is suspended. Answers `304` to an `If-None-Match` naming its `ETag` while nothing changed. |
| `GET /api/v1/fleet` | Every host, cluster and `terraform` unit with its status, health and applied revision. |
| `GET /api/v1/attention` | What needs attention, worst first, as webhooks are told it (see [notifications](#notifications)). |
| `GET /api/v1/rollouts`, `GET /api/v1/rollouts/{id}` | Rollouts with their phases, hosts and timeline. |
| `GET /api/v1/rollouts/{id}/runs` | How far each target of a rollout is through its run, retries folded into one. |
| `POST /api/v1/rollouts/{id}/approve` and `…/pause`, `…/resume`, `…/retry`, `…/expedite`, `…/rollback`, `…/abort` | Rollout decisions (admin, CSRF-protected, audited). |
| `POST /api/v1/rollouts/{id}/hosts/{host}/retry`, `…/expedite`, `…/force`, `…/skip`, `…/continue` | Host decisions within a rollout (admin, CSRF-protected, audited). |
| `POST /api/v1/rollouts/{id}/phases/{phase}/expedite` | End the bake of every baking host in one phase (admin, CSRF-protected, audited). |
| `POST /api/v1/targets/{id}/steward` | Moves a cluster's lease to the host in the body (`{"host": …, "note": …}`), which must qualify now (admin, CSRF-protected, audited). |
| `GET /api/v1/placements` | Each unit on each target with its state, the most pressing first, 100 at a time (`after` takes an answer's `next`). Narrow with `target`, `unit`, `driver`, `state` and `q`; `sort=unit` lists by name. |
| `GET /api/v1/plugins` | The connected and known agents: which drivers each offers, what it serves, and the selector that names it. |
| `GET /api/v1/units` | The same, one row for each unit with its placements counted by state. |
| `GET /api/v1/changes?since=` | The placements, targets and rollouts that changed since an earlier answer's `next`, what is gone, and how many units and targets are in each state where those moved. `reset` means too much did: load the page again. |
| `POST /api/v1/repairs` | Starts a [repair](../operations/rollouts.md#repair-what-drifted) of `{"target": …, "units": […]}`; without `units` the whole target, without `target` the fleet (admin, CSRF-protected, audited). |
| `POST /api/v1/targets/{id}/drift` | Asks a host, or whoever serves a cluster or a `terraform` unit, to check for drift now; a body of `{"workload": …}` checks one placement (admin, CSRF-protected, audited). Needs agents that announce `check_drift`. |
| `POST /api/v1/units/suspend`, `POST /api/v1/units/resume` | Suspends or resumes a unit on hosts or clusters, by `target` or `selector`, with a required `note` ([suspending](../operations/hosts.md#suspending-a-unit); admin, CSRF-protected, audited). Needs agents that announce `unit_pause`. |
| `GET /api/v1/units/paused` | The suspended units, with their notes and review dates; one target's are `paused_units` of `GET /api/v1/hosts/{id}`. |
| `GET /api/v1/stacks`, `GET /api/v1/stacks/{name}` | The [`terraform` units](../units/terraform.md) with their targets; one unit's outputs, what reads them, its resources and the runs that changed its state. |
| `POST /api/v1/stacks/{name}/unlock` | Takes a `terraform` unit's lock away from a run that will not give it back ([unlocking](../units/terraform.md#unlocking-by-hand); admin, CSRF-protected, audited). |
| `GET /api/v1/catalog` | The task kinds, fact providers and health checks this server knows, with their JSON schemas. |
| `GET /api/v1/events` | Server-sent events for live updates. |
| `POST /api/v1/webhooks/source` | Git push notifications. |
| `GET /.well-known/openid-configuration`, `/.well-known/jwks.json`, `/.well-known/buckle-identity.pem` | The identity issuer's discovery document and public keys (unauthenticated). |
