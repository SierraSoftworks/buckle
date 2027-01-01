# Maintenance commands

## catalog

<CliCommand command="catalog" />

Lists the task kinds, fact providers and health checks compiled into this binary. `--json` adds
each kind's JSON schema, the same document the server serves at `GET /api/v1/catalog` and that
this site's reference tables are generated from.

```text
$ buckle catalog
tasks (30):
  apt.package            Install, upgrade or remove Debian packages (present, latest, absent; pinned versions; .deb URLs).
  apt.repository         Add an apt repository (deb822 .sources file) and download its signing key.
  …
facts (10):
  cloud                  Cloud provider details (oci, azure) from the instance metadata service; null elsewhere.
  …
health (6):
  command                Run a command and check its exit status and output.
  …
```

```sh
buckle catalog --json | jq '.tasks[] | select(.kind == "file.line") | .schema.properties | keys'
```

## update

<CliCommand command="update" />

Downloads the release asset for this platform from GitHub, refuses it unless GitHub reports a
SHA-256 digest for it and the download matches, and moves it into place beside the running binary.
A running agent picks up the new binary when its service restarts:

```sh
sudo buckle update --to 2.3.1 && sudo systemctl restart buckle-agent
```

Agents connected to a server can be upgraded from the UI instead; see
[Upgrading Buckle](../operations/upgrading.md).
