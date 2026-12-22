# harness-05: remove the development factory, leases and task DAG

Status: ACCEPTED (2026-12-21). Affects: harness, `contracts/ARCHITECTURE.md` §0 and §7, every
`contracts/crates/*.md` header.

## Change

These are deleted. Git history keeps them.

- `harness/pgarbor_factory/`, `harness/factory/` and their tests
- `contracts/leases/` and `contracts/dag/`, which only the factory read
- `runs/`, the committed output of earlier campaigns (`/runs/` is now ignored)
- `STATUS.md` and the RightShift documents under `docs/rfcs/`

Nothing outside the factory imported the code or read the files. CI reached it only through its own tests.

## What stays the same

- Feature ids in `PgError::unimplemented("<ID>", ...)`. They are still reported in DETAIL. No catalog
  validates them now, so the ownership rules in amendments 0052 and 0057 no longer apply.
- The recorded corpus, the pinned oracle, the comparator and every verdict rule.
- ARCHITECTURE §7 now says that SSI is wired but experimental, which matches the code.

Amendment harness-01, which described factory paths, is superseded.
