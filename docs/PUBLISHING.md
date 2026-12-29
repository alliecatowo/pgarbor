# Publishing PGArbor

PGArbor publishes across GitHub-native registries with zero external secrets and supports public registries (PyPI, npmjs.org, crates.io) plus Homebrew via [`.github/workflows/publish.yml`](../.github/workflows/publish.yml).

## Ready Today (zero keys — `GITHUB_TOKEN` only)

These targets work immediately using the built-in `GITHUB_TOKEN` (`packages: write`):

- **GHCR containers**: `ghcr.io/alliecatowo/pgarbor` and `ghcr.io/alliecatowo/pgarbor-postgres-dropin`
- **GitHub Packages npm**: `@alliecatowo/pgarbor` and `@alliecatowo/pgarbor-wasm`
- **GitHub prerelease assets** (CLI tarballs, Node tarballs, Python wheels, Go module tag, Docker archive) via [`.github/workflows/prerelease.yml`](../.github/workflows/prerelease.yml)
- **Homebrew formula artifact**: rendered `pgarbor.rb` from [`packaging/homebrew/pgarbor.rb.tmpl`](../packaging/homebrew/pgarbor.rb.tmpl)
- **Verified installers & CI actions (Wave 32)**: [`packaging/install.sh`](../packaging/install.sh) (POSIX) and [`packaging/install.ps1`](../packaging/install.ps1) (Windows) with SHA256SUMS verification, composite actions [`.github/actions/setup-pgarbor`](../.github/actions/setup-pgarbor) and [`.github/actions/migration-review`](../.github/actions/migration-review), and `pgarbor bundle` OCI `.pga` archive manifests (`oras` push/pull helpers).

The current `packaging/VERSION` is `0.1.0-pre-alpha.5`. The zero-dependency VS Code / Cursor / Windsurf extension under [`editors/vscode/`](../editors/vscode/) is tested in-repo (`9/9` live `node --test`) and not yet published to the VS Code Marketplace.

The scoped Node package targets Linux x64. The WASM package ships an ES module with TypeScript declarations and a WebAssembly binary. The workflow installs the packed tarballs in a fresh directory, checks the PostgreSQL notice and runs SQL through both clients before publishing the same archives. Prereleases use the `next` dist-tag. To publish only these packages without replacing an existing container tag, run `mise exec -- gh workflow run publish.yml -f publish_github_npm=true -f dry_run=false`.

### Verify the published GitHub packages

Run `mise exec -- gh workflow run publish.yml --ref main -f verify_github_npm=true` to check the exact version in `packaging/VERSION` without publishing. This job also runs after a live GitHub npm publish. It downloads both archives with a fresh cache and read-only package access, removes the token from the environment, compares the notices and runs both clients in a temporary project. A pass confirms access from this repository. Other repositories may need separate package access.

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

Run `mise run crates-package` for a local install check. The task stages the public workspace in a fresh directory under `target`. It retains external lockfile pins, copies notices and `rust-toolchain.toml`, and removes the source-only regression feature from the release copy. It then unpacks Cargo's archives, builds with local overrides for the unpublished crates, installs the CLI, runs the dashboard launch check and tests branch isolation in a Rust application.

For a registry dry run, dispatch `mise exec -- gh workflow run publish.yml -f publish_crates=true -f dry_run=true`. The read-only job checks all crates together and stores the archives and SHA256SUMS on GitHub. A live run requires explicit registry access. Only the publishing job requests identity credentials. It verifies the source bundle and publishes the workspace with Cargo's dependency ordering.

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

Pushing a stable version tag matching `packaging/VERSION` triggers all jobs in `publish.yml` with `dry_run=false`. Prerelease tags skip crates.io, PyPI and npmjs.org. Use the GitHub prerelease workflow for pre-alpha builds.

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
python3 packaging/native.py --self-test
python3 packaging/npm-ghpkg.py --self-test
```

On the development checkout, `scripts/check_publish_readiness.py` reports `0` errors and `3` expected pre-release warnings (`pgarbor` optional dep on `publish = false` `pgarbor-regress`, Node `"private": true`, and Python `"Private :: Do Not Upload"`).

Use the package task to run strict crate validation on the staged release. Running the checker directly with `--strict-crates` against the development checkout also reports its private regression dependency.

```sh
mise run crates-package
```

### Common issues

| Symptom | Fix |
| --- | --- |
| `Tag 'vX.Y.Z' does not match packaging/VERSION` | Update `packaging/VERSION` before cutting the tag, or dispatch manually with `workflow_dispatch`. |
| `403 Forbidden` pushing to GHCR or GitHub Packages npm | Confirm repository workflow permissions allow `packages: write` and the package scope (`@alliecatowo`) matches the repository owner. |
| PyPI job rejects wheel for `Private :: Do Not Upload` | Remove `"Private :: Do Not Upload"` from `bindings/python/pyproject.toml` when ready to publish publicly. |
| `crates` job fails on unpublished internal crate or missing version | Add `version = "..."` to internal workspace deps in root `Cargo.toml` and verify `pgarbor` does not reference `publish = false` crates when packaging. |
| `crates` job hits dependency-not-found on crates.io | Check which versions are already published before retrying. Cargo handles dependency ordering within the workspace. |
| `npm publish --provenance` fails with auth/env error | Confirm `NPM_TOKEN` is set in Environment `npm` and the job has `id-token: write`. |
| `homebrew` artifact has `REPLACE_WITH_*_SHA256` | Run `prerelease.yml` first so the GitHub Release provides `SHA256SUMS`, then re-run `publish.yml`. |
