# PGArbor: agent handoff

Start with [`docs/HANDOFF.md`](docs/HANDOFF.md): goal, state, architecture, open work and how to work.
Read `README.md`, `contracts/ARCHITECTURE.md`, and `contracts/crates/<crate>.md` for the crate you touch.
Current numbers and lanes are in `docs/PARITY.md`. Open work lives in Taskwarrior:
`task project:pgarbor list` (modify tasks by UUID; never put secrets in tasks).

## Hard rules
- PostgreSQL 18.7 is the truth. `tests/expected/**` is recorded only from the pinned oracle:
  `cd harness && PGARBOR_ORACLE_REVIEW=1 uv run python -m pgarbor_harness record [--family F] [--rerecord] --jobs 8`.
  Never hand-edit expected outputs, and never change a case to make PGArbor pass.
- Unsupported behavior returns `PgError::unimplemented("FEATURE-ID", ...)` (0A000). No `todo!`,
  `unimplemented!`, `panic!`, fake results, or `unwrap()` on user/wire/file data.
- Engine crates are sync (no async runtime). Dependency direction per ARCHITECTURE §1.
- Contract changes go in `contracts/amendments/*.md`, never as silent edits.
- Commits end with `Co-Authored-By: ...` only. Never put claude.ai session links anywhere.
- Worktrees go in `<repo>/.claude/worktrees/`, never /tmp.

## Checking your work
mise provides the tools (`mise install`), so prefix cargo with `mise exec --`. Do not run `cargo fmt`:
the tree is not formatted.

| Command | What it proves |
|---|---|
| `./check [family ...]` | recorded PostgreSQL cases through the embedded API; no families runs all of them |
| `mise exec -- cargo test --locked --workspace` | Rust unit and integration tests |
| `cd harness && uv run pytest -q` | the harness itself |

The oracle container is `pgarbor-harness-pg18` on 127.0.0.1:54319
(`cd harness && uv run python -m pgarbor_harness oracle up`).
