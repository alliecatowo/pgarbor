# Publishing PGArbor

PGArbor publishes across GitHub-native registries with zero external secrets and supports public registries (PyPI, npmjs.org, crates.io) plus Homebrew via [`.github/workflows/publish.yml`](../.github/workflows/publish.yml).

## Ready Today (zero keys — `GITHUB_TOKEN` only)

These targets work immediately using the built-in `GITHUB_TOKEN` (`packages: write`):

- **GHCR containers**: `ghcr.io/alliecatowo/pgarbor` and `ghcr.io/alliecatowo/pgarbor-postgres-dropin`
- **GitHub Packages npm**: `@alliecatowo/pgarbor` and `@alliecatowo/pgarbor-wasm`
- **GitHub prerelease assets** (CLI tarballs, Node tarballs, Python wheels, Go module tag, Docker archive) via [`.github/workflows/prerelease.yml`](../.github/workflows/prerelease.yml)
- **Homebrew formula artifact**: rendered `pgarbor.rb` from [`packaging/homebrew/pgarbor.rb.tmpl`](../packaging/homebrew/pgarbor.rb.tmpl)

### Dry-run GHCR + GitHub Packages npm (no pushes)

```sh
gh workflow run publish.yml \
  -f publish_ghcr=true \
  -f publish_github_npm=true \
  -f dry_run=true
```

### Live publish GHCR + GitHub Packages npm

```sh
gh workflow run publish.yml \
  -f publish_ghcr=true \
  -f publish_github_npm=true \
  -f dry_run=false
```

### Existing GitHub prerelease assets (CLI, C ABI, Go tag, Docker archive)

```sh
gh workflow run prerelease.yml --ref main
```

> After the first push to GHCR or GitHub Packages, verify package visibility under **GitHub -> Packages** (new packages default to private on some org/user settings).

---

## 3-Minute Setup for Public Registries

Create the three GitHub Environments under **Settings -> Environments** in `alliecatowo/pgarbor`:

| Registry | GitHub Environment | Auth Mechanism | Required Secret | Permissions |
| --- | --- | --- | --- | --- |
| PyPI (`pgarbor`) | `pypi` | OIDC Trusted Publishing | None | `id-token: write` |
| npmjs.org (`pgarbor`) | `npm` | Granular/Automation token + provenance | `NPM_TOKEN` | `id-token: write` |
| crates.io (`pgarbor-*`) | `crates` | OIDC Trusted Publishing **or** token | Optional `CARGO_REGISTRY_TOKEN` | `id-token: write` |

### 1. PyPI (OIDC Trusted Publishing)

In **PyPI -> Your Account -> Publishing -> Add a new pending publisher**:

| Field | Value |
| --- | --- |
| PyPI Project Name | `pgarbor` |
| Owner | `alliecatowo` |
| Repository name | `pgarbor` |
| Workflow name | `publish.yml` |
| Environment name | `pypi` |

Before live PyPI upload, remove `"Private :: Do Not Upload"` from `bindings/python/pyproject.toml`. The `pypi` job verifies the built wheel metadata and fails cleanly if that classifier is still present.

### 2. crates.io (OIDC Trusted Publishing or Token)

In **crates.io -> Crate Settings -> Trusted Publishing** (for each publishable crate in `scripts/check_publish_readiness.py --print-crate-order`):

| Field | Value |
| --- | --- |
| Repository owner | `alliecatowo` |
| Repository name | `pgarbor` |
| Workflow filename | `publish.yml` |
| Environment name | `crates` |

Fallback: set `CARGO_REGISTRY_TOKEN` as a secret inside the `crates` GitHub Environment. When present, the `crates` job uses it instead of `rust-lang/crates-io-auth-action`.

Before the first live crates.io upload:
1. Add explicit `version` fields alongside workspace path dependencies in root `Cargo.toml`.
2. Ensure publishable crates do not depend on `publish = false` crates (check `pgarbor`'s optional `pgarbor-regress` dependency).

### 3. npmjs.org (`--provenance`)

1. Create an npm **Automation** or **Granular Access Token** with read/write publish permission for `pgarbor` (and bypass 2FA for automated publish).
2. Store it as secret `NPM_TOKEN` inside GitHub Environment `npm`.
3. Trigger a dry run first:
   ```sh
   gh workflow run publish.yml -f publish_npmjs=true -f dry_run=true
   ```
4. Then publish:
   ```sh
   gh workflow run publish.yml -f publish_npmjs=true -f dry_run=false
   ```

### 4. Homebrew Tap

Every run of `publish.yml` renders [`packaging/homebrew/pgarbor.rb.tmpl`](../packaging/homebrew/pgarbor.rb.tmpl) and uploads `homebrew-formula` (`pgarbor.rb`) as a workflow artifact. When a matching GitHub Release with `SHA256SUMS` exists, the SHA256 values are populated automatically; otherwise, replace the `REPLACE_WITH_*_SHA256` placeholders after downloading the release checksums. Copy the rendered file into `Formula/pgarbor.rb` of your tap repository (e.g., `alliecatowo/homebrew-pgarbor`).

### 5. Tag-Triggered Full Release

Pushing a version tag matching `packaging/VERSION` triggers all jobs in `publish.yml` with `dry_run=false`:

```sh
git tag -s "v$(cat packaging/VERSION)" -m "PGArbor v$(cat packaging/VERSION)"
git push origin "v$(cat packaging/VERSION)"
```

Use GitHub Environment **required reviewers** on `pypi`, `npm`, and `crates` if you want manual approval gates on tag pushes.

---

## Preflight & Troubleshooting

Run these local checks before dispatching `publish.yml`:

```sh
python3 scripts/check_publish_readiness.py --self-test
python3 scripts/check_publish_readiness.py
python3 scripts/check_publish_readiness.py --print-crate-order
python3 packaging/npm-ghpkg.py --self-test
```

Use `--strict-crates` to fail on crates.io prerequisites (unversioned workspace path dependencies and optional dependencies on `publish = false` crates):

```sh
python3 scripts/check_publish_readiness.py --strict-crates
```

### Common issues

| Symptom | Fix |
| --- | --- |
| `Tag 'vX.Y.Z' does not match packaging/VERSION` | Update `packaging/VERSION` before cutting the tag, or dispatch manually with `workflow_dispatch`. |
| `403 Forbidden` pushing to GHCR or GitHub Packages npm | Confirm repository workflow permissions allow `packages: write` and the package scope (`@alliecatowo`) matches the repository owner. |
| PyPI job rejects wheel for `Private :: Do Not Upload` | Remove `"Private :: Do Not Upload"` from `bindings/python/pyproject.toml` when ready to publish publicly. |
| `crates` job fails on unpublished internal crate or missing version | Add `version = "..."` to internal workspace deps in root `Cargo.toml` and verify `pgarbor` does not reference `publish = false` crates when packaging. |
| `crates` job hits dependency-not-found on crates.io | Wait for crates.io index propagation (the workflow sleeps 15s between crates); rerun the failed job if needed. |
| `npm publish --provenance` fails with auth/env error | Confirm `NPM_TOKEN` is set in Environment `npm` and the job has `id-token: write`. |
| `homebrew` artifact has `REPLACE_WITH_*_SHA256` | Run `prerelease.yml` first so the GitHub Release provides `SHA256SUMS`, then re-run `publish.yml`. |
