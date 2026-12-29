# Install a PGArbor prerelease

Use disposable data on a trusted machine. Review [licensing](../LICENSING.md). The GitHub prerelease workflow targets Linux x64 (Ubuntu 24.04) and macOS ARM64. We do not publish to crates.io, npm or PyPI from this workflow.

## From source

```sh
cargo install --locked --git https://github.com/alliecatowo/pgarbor pgarbor-cli
pgarbor version
```

For the embedded Rust API use `pgarbor = { git = "https://github.com/alliecatowo/pgarbor" }` and pin a tested revision. For a versioned local build, download and verify the release below. The individual `.crate` archives are for registry staging. The source bundle includes all PGArbor dependencies and the CLI dashboard.

## Install from a GitHub release

Choose a published tag from [GitHub prereleases](https://github.com/alliecatowo/pgarbor/releases). Keep the same tag across your CLI, SDKs and container. These commands download every asset to a fresh directory so you can verify the complete checksum list. Stop if any check fails.

```sh
tag=v0.1.0-pre-alpha.5
gh release download "$tag" -R alliecatowo/pgarbor -D "packages-$tag"
cd "packages-$tag"
shasum -a 256 -c SHA256SUMS
```

| Host | Set the platform | Python wheel suffix |
| --- | --- | --- |
| Linux x86-64, tested on Ubuntu 24.04 | `platform=linux-x64` | `linux_x86_64.whl` |
| Apple Silicon, tested on macOS 15 | `platform=darwin-arm64` | `macosx_*_arm64.whl` |

Set `platform` from the table. The archive includes the CLI, C header, shared library, licenses and package version.

```sh
tar xzf "pgarbor-$platform.tar.gz"
cat pgarbor/VERSION
export PATH="$PWD/pgarbor:$PATH"
pgarbor version
pgarbor init quickstart.pga
pgarbor exec quickstart.pga -c "SELECT 42 AS answer"
```

### Build with Cargo

Use Rust 1.97, a C toolchain and CMake. From the verified download directory, unpack the Rust workspace and build the CLI. Cargo downloads external dependencies according to the lockfile.

```sh
tar -xzf "pgarbor-source-${tag#v}.tar.gz"
cargo install --locked --path "pgarbor-${tag#v}/crates/pgarbor-cli"
pgarbor version
```

To embed the engine, keep the extracted directory and run `cargo add pgarbor --path /absolute/path/to/pgarbor-0.1.0-pre-alpha.5/crates/pgarbor` in your application.

### Connect from your application

Install the Node tarball or Python wheel for your host. Both bundle the native library. Leave `PGARBOR_LIB` unset to use it. Python uses the equivalent version `0.1.0a5`.

```sh
npm install "./pgarbor-node-$platform.tgz"
node -e 'const db=require("pgarbor").connect("quickstart.pga"); console.log(db.exec("SELECT 42").rows); db.close()'
```

```sh
python3 -m venv .venv
.venv/bin/python -m pip install --no-index --find-links=. pgarbor==0.1.0a5
.venv/bin/python -c 'import pgarbor; db=pgarbor.connect("quickstart.pga"); print(db.execute("SELECT 42").fetchall()); db.close()'
```

The [Go adapter](../bindings/go) uses the CLI on your PATH. From your Go module run `go get "github.com/alliecatowo/pgarbor/bindings/go@$tag"`. For Rust, pin the same release in Cargo.toml.

```toml
[dependencies]
pgarbor = { git = "https://github.com/alliecatowo/pgarbor", tag = "v0.1.0-pre-alpha.5" }
```

See the [embedding guide](https://pgarbor.vercel.app/docs/embedding/) for query examples.

## Container

The container runs the wire server as UID 10001. It initializes a named volume once and requires a postgres password on first boot. Restarting with a different environment variable does not rotate it. The default connection is plaintext. To [require TLS](https://pgarbor.vercel.app/docs/cli#require-tls), mount the PEM files read-only for UID 10001 and pass the server settings after `serve`. Bind to loopback on a trusted development host and keep other containers off the network. The image excludes Node and the dashboard.

```sh
docker load -i pgarbor-image-linux-x64.tar.gz
# Set POSTGRES_PASSWORD in the environment first, or mount a secret and set POSTGRES_PASSWORD_FILE.
docker run --rm -e POSTGRES_PASSWORD -p 127.0.0.1:5432:5432 \
  -v pgarbor-data:/data "ghcr.io/alliecatowo/pgarbor:$tag"
```

Connect as postgres to database postgres. Only the password options above and the persistent data volume are implemented. Full PostgreSQL image compatibility is tracked in [#189](https://github.com/alliecatowo/pgarbor/issues/189).

## Release procedure

Set a fresh prerelease in [VERSION](VERSION), match the workspace version and internal pins in Cargo.toml, refresh Cargo.lock, update the examples here and run `mise run native` and `mise run crates-package`. Dispatch GitHub prerelease packages on main after review. The workflow derives the release, Go module and image tags from VERSION. The build verifies isolated installs, Go calls and a PostgreSQL client across a container restart. Publication runs only after both architectures, the Cargo install and the container pass. Check GitHub package visibility separately. The image archive remains available even if GHCR denies the push.

After publication, download the full release into a fresh directory. From the repository root run `mise exec -- python3 packaging/site-release.py packages-v0.1.0-pre-alpha.5` with the download directory as the argument. Review the generated manifest against the published GitHub digests before merging it. The [install page](https://pgarbor.vercel.app/install/) pins that verified release so it can render commands and check files without a live API call.
