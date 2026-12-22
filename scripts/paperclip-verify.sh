#!/usr/bin/env bash
# Run from a factory worktree. No recording, publication or schedule changes.
set -euo pipefail
cd "$(dirname "$0")/.."
for _ in 1 2; do
  env -i HOME="$HOME" PATH="/usr/bin:/bin" TMPDIR=/nonexistent XDG_CACHE_HOME=/nonexistent scripts/worker.sh mise exec -- cargo --version
done
scripts/worker.sh mise exec -- cargo build --locked --offline --workspace
scripts/worker.sh mise exec -- cargo test --locked --offline --workspace
(cd harness && uv run --offline pytest tests/test_worker_start.py tests/test_cloud*py tests/test_har_01.py tests/test_har_16.py tests/test_docker_oracle_compat.py)
if PGARBOR_CONTAINER_RUNTIME=pgarbor-runtime-intentionally-missing scripts/worker.sh python3 scripts/container-runtime.py; then
  echo "accepted unavailable provider" >&2
  exit 1
fi
echo "unavailable provider rejected, checking recovery"
scripts/worker.sh python3 scripts/oracle-smoke.py
