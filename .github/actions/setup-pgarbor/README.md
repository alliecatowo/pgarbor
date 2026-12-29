# Setup PGArbor Action

Composite GitHub Action that downloads a PGArbor binary from GitHub Releases, verifies its digest against `SHA256SUMS`, caches it across workflow runs, adds it to `GITHUB_PATH`, and optionally starts a background `pgarbor serve` instance.

## Supported platforms

| Runner OS | Arch | Release asset |
| --- | --- | --- |
| Linux | x64 / arm64 | `pgarbor-linux-x64.tar.gz` / `pgarbor-linux-arm64.tar.gz` |
| macOS | arm64 / x64 | `pgarbor-darwin-arm64.tar.gz` / `pgarbor-darwin-x64.tar.gz` |
| Windows | x64 | `pgarbor-windows-x64.zip` |

> **Note:** Current prerelease workflows publish `linux-x64` and `darwin-arm64`. Other target asset names are mapped so the action works automatically as soon as those release assets are published; if an asset is absent from a release's `SHA256SUMS`, the action fails closed.

## Usage

### Install only

```yaml
- uses: alliecatowo/pgarbor/.github/actions/setup-pgarbor@main
  id: pgarbor
  with:
    version: v0.1.0-pre-alpha.5

- run: pgarbor version
```

### Install and start a branch-routed server

```yaml
- uses: alliecatowo/pgarbor/.github/actions/setup-pgarbor@main
  id: pgarbor
  with:
    version: v0.1.0-pre-alpha.5
    start-server: "true"
    branch-routing: "true"
    db-path: .pgarbor/ci.pga
    wal-level: logical
    port: "0"

- name: Run integration tests
  env:
    DATABASE_URL: ${{ steps.pgarbor.outputs.database-url }}
  run: pytest
```

## Inputs

| Input | Default | Description |
| --- | --- | --- |
| `version` | `v0.1.0-pre-alpha.5` | Tag, bare version, or `latest` (resolves latest stable release, falling back to latest prerelease). |
| `repository` | `alliecatowo/pgarbor` | GitHub repository (`owner/repo`) hosting releases. |
| `github-token` | `${{ github.token }}` | Token for GitHub API requests and release downloads. |
| `cache` | `"true"` | Cache the verified binary directory via `actions/cache`. |
| `install-dir` | `""` | Custom installation directory (defaults to `RUNNER_TOOL_CACHE`). |
| `start-server` | `"false"` | Initialize `db-path` if needed and start `pgarbor serve` in the background. |
| `db-path` | `.pgarbor/ci.pga` | Database file path when `start-server` is `"true"`. |
| `branch` | `""` | Optional branch to serve. |
| `branch-routing` | `"false"` | Pass `--branch-routing` to enable `database@branch` / `-c pgarbor.branch=NAME`. |
| `wal-level` | `""` | Optional `wal_level` setting passed via `-c wal_level=<value>`. |
| `host` | `127.0.0.1` | Bind host for `pgarbor serve`. |
| `port` | `"5432"` | TCP port (`"0"` picks a free port detected from `<db>.serve.json`). |
| `database` | `postgres` | Database name used in `database-url`. |
| `user` | `postgres` | Role name used in `database-url`. |
| `extra-args` | `""` | Extra flags appended to `pgarbor serve`. |

## Outputs

| Output | Description |
| --- | --- |
| `binary-path` | Full path to the installed `pgarbor` (`pgarbor.exe`) binary. |
| `version` | Version string reported by `pgarbor version --json` (or tag fallback). |
| `database-url` | PostgreSQL connection URL when `start-server` is `"true"`. |
| `pid` | Process ID of the background `pgarbor serve` process. |
