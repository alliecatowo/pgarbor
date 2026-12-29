# PGArbor Agent Instructions

Start with [`docs/STATUS.md`](docs/STATUS.md) (current baseline, open issues, active wave) and [`contracts/ARCHITECTURE.md`](contracts/ARCHITECTURE.md).
Full roadmap: [`docs/COMPLETE_ROADMAP.md`](docs/COMPLETE_ROADMAP.md). License: **`PolyForm-Small-Business-1.0.0`** (see [`LICENSE`](LICENSE) and [`LICENSING.md`](LICENSING.md)).

## Hard Invariants
- **PostgreSQL 18.7 is truth.** `tests/expected/**` is recorded only from the pinned oracle (`cd harness && PGARBOR_ORACLE_REVIEW=1 uv run python -m pgarbor_harness record [--family F] [--rerecord] --jobs 8`). Never hand-edit `tests/expected/**`, `tests/cases/**`, or `harness/**`.
- **Fail closed with `0A000`.** Return `PgError::unimplemented("FEATURE-ID", ...)` for unsupported behavior. No `todo!`, `unimplemented!`, `panic!`, fake results, or `unwrap()`/`expect()` on non-test code (`Cargo.toml` denies them).
- **Sync engine + `wasm32` must compile.** No async runtime in engine crates. Respect dependency direction in `contracts/ARCHITECTURE.md`. Keep `pgarbor-wasm` building (`mise run wasm-check`).
- **No `cargo fmt`.** The tree is intentionally unformatted; match surrounding style and keep diffs minimal.
- **Git & commits.** Sign commits (`git commit -S`). End messages with `Co-Authored-By:` only — never put `claude.ai` session links anywhere. Never touch `Cargo.lock` or `bindings/go/go.mod` unless explicitly requested.
- **Contracts.** Put binary-format (`format_version`, superblock `feature_flags`) and public API contract changes in `contracts/amendments/*.md`.

## Verification Commands
`mise.toml` configures `CARGO_INCREMENTAL=1`, `CARGO_PROFILE_DEV_DEBUG=0`, `auto_install = false`, and paths automatically.

| Command | What it proves |
|---|---|
| `mise run preflight` | whitespace, `wasm32` check, clippy, affected Rust tests, harness |
| `mise run check [family ...]` | recorded PG 18.7 differential corpus (`./check`) |
| `mise run test-rust` | workspace Rust tests (`nextest` + doctests) |
| `mise run lint` | `cargo clippy --locked --workspace --lib --bins` (+ optional linters) |
| `mise run wasm-check` | fast `pgarbor-wasm` `wasm32-unknown-unknown` compile check |
| `mise run regress -- --only X` | PG 18.7 regression suite (builds `--features regress-library`) |
| `mise run isolation -- --only X` | PG 18.7 isolation suite |
| `mise run test-harness` | harness selftest, case validation, and `pytest` |

## Survival Gotchas
- **macOS shell:** use `/bin/ls` (interactive `ls` aliased to `eza` can hang) and `/usr/bin/grep`. No GNU `timeout`.
- **Whitespace gate:** run `git diff --check origin/main...HEAD` (or `mise run whitespace`) before committing.
- **Worktrees:** place worktrees under `<repo>/.claude/worktrees/`, never `/tmp`.
- **Oracle ports:** `54319` = harness (`pgarbor-harness-pg18`), `54320` = experiments, `54321` = recording. Start via `mise run oracle-up`.
- **Python / `uv`:** harness venv is CPython 3.13 (`uv run --frozen --offline` in `harness/`). Root dev deps live in `pyproject.toml`.
- **Local `sccache`:** copy `mise.local.toml.example` to `mise.local.toml` (gitignored) to share compiled deps across worktrees.
