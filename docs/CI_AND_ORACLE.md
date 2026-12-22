# CI workflows

All workflows use a read-only token, need no secrets and publish nothing.

| Workflow | When | What it checks |
|---|---|---|
| `ci.yml` | pull requests, pushes to `main`, manual | `cargo test --locked --workspace` on Ubuntu (and on macOS except on pushes); WASM demo build and Node smoke; Python binding tests; harness tests and the embedded corpus gate. Each runs only when its inputs change; the `Tests` job reports the overall result on every pull request |
| `oracle-verify.yml` | weekly, manual, and pull requests touching the oracle or smoke scripts | the pinned PostgreSQL 18.6 oracle still matches `tests/expected/**`; `psql` and psycopg smoke tests against `pgarbor serve` |

## Embedded corpus gate

The embedded runner exits 1 while any case fails to pass, which is expected before alpha. The job
fails on any other runner error, on invalid files, crashes, corruption, hangs, unexpected
acceptances, internal (`XX`) errors in non-passing cases, or fewer than 3400 passing cases. CI never
records or edits `tests/expected/**`.

## Running the smoke test locally

```sh
cargo build -p pgarbor-cli
bash harness/smoke/psql_smoke.sh          # needs psql; PSQL_BIN and PGARBOR_BIN override
(cd harness && uv run python smoke/wire_smoke.py)
```
