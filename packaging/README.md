# Install a PGArbor prerelease

Use disposable data on a trusted machine. Review [licensing](../LICENSING.md). The GitHub prerelease workflow targets Linux x64 (Ubuntu 24.04) and macOS ARM64. We do not publish to crates.io, npm or PyPI from this workflow.

## From source

```sh
cargo install --locked --git https://github.com/alliecatowo/pgarbor pgarbor-cli
pgarbor version
```

For the embedded Rust API use `pgarbor = { git = "https://github.com/alliecatowo/pgarbor" }` and pin a tested revision. Registry publication still requires versioned internal dependency metadata, self-contained crate assets (the CLI and catalog embed workspace files), ordered publication and trusted publishing configuration.

## From GitHub after publication

Download the assets from [GitHub prereleases](https://github.com/alliecatowo/pgarbor/releases). Check SHA256SUMS before installation. The following example uses Linux x64. On Apple Silicon choose the darwin-arm64 archive and tarball and the macosx arm64 wheel.

```sh
gh release download v0.1.0-pre-alpha.3 -R alliecatowo/pgarbor -D packages
cd packages
shasum -a 256 -c SHA256SUMS
tar xzf pgarbor-linux-x64.tar.gz
export PATH="$PWD/pgarbor:$PATH"
pgarbor version
npm install ./pgarbor-node-linux-x64.tgz
python3 -m pip install ./pgarbor-*-linux_x86_64.whl
```

Both bindings bundle the native library. Leave PGARBOR_LIB unset to use it. See the [Go adapter](../bindings/go) for CLI-backed use and [embedding guide](https://pgarbor.vercel.app/docs/embedding/) for query examples. After the Go submodule tag lands, use `go get github.com/alliecatowo/pgarbor/bindings/go@v0.1.0-pre-alpha.3`.

## Container

The container runs the wire server as UID 10001. It initializes a named volume once and requires a postgres password on first boot. Restarting with a different environment variable does not rotate it. The default connection is plaintext. To [require TLS](https://pgarbor.vercel.app/docs/cli#require-tls), mount the PEM files read-only for UID 10001 and pass the server settings after `serve`. Bind to loopback on a trusted development host and keep other containers off the network. The image excludes Node and the dashboard.

```sh
docker load -i pgarbor-image-linux-x64.tar.gz
# Set POSTGRES_PASSWORD in the environment first, or mount a secret and set POSTGRES_PASSWORD_FILE.
docker run --rm -e POSTGRES_PASSWORD -p 127.0.0.1:5432:5432 \
  -v pgarbor-data:/data ghcr.io/alliecatowo/pgarbor:v0.1.0-pre-alpha.3
```

Connect as postgres to database postgres. Only the password options above and the persistent data volume are implemented. Full PostgreSQL image compatibility is tracked in [#189](https://github.com/alliecatowo/pgarbor/issues/189).

## Release procedure

Dispatch GitHub prerelease packages on main for the version named in the workflow. The build verifies isolated installs, Go calls and a PostgreSQL client across a container restart. Publication runs only after both architectures and the container pass. Reserve a fresh version across the workflow, native packaging script and docs for the next release. Check GitHub package visibility separately. The image archive remains available even if GHCR denies the push.
