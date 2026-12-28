#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
# Install only the packages built from this checkout.
set -euo pipefail
assets=$1
check=$2
cp check/{app.mjs,app.py,main.go,main.rs} "$check/"
cd "$check"
npm install --no-audit --no-fund --ignore-scripts "$assets"/*.tgz
node --input-type=module -e 'import {Client} from "@pgarbor/cloud"; if (!Client) process.exit(1)'
uv venv --python "$(command -v python)" .venv
uv pip install --no-index "$assets"/*.whl
.venv/bin/python -c "from pgarbor_cloud import Client"
mkdir go
tar xzf "$assets/pgarbor-cloud-go.tar.gz" -C go
go mod init example.invalid/check
go mod edit -require=github.com/alliecatowo/pgarbor/cloud/sdk/go@v0.1.0-alpha.2 -replace=github.com/alliecatowo/pgarbor/cloud/sdk/go=./go
go build -o app-go main.go
tar xzf "$assets"/*.crate
cat >Cargo.toml <<'TOML'
[package]
name = "cloud-example"
version = "0.1.0"
edition = "2024"
[workspace]
[[bin]]
name = "cloud-example"
path = "main.rs"
[dependencies]
pgarbor-cloud = {path = "pgarbor-cloud-0.1.0-alpha.2"}
TOML
cp pgarbor-cloud-*/Cargo.lock .
cargo build --offline
cp "$CARGO_TARGET_DIR/debug/cloud-example" app-rust
