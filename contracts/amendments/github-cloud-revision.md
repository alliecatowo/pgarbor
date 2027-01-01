# Optional saved revision for GitHub Cloud SQL

The Free Cloud gateway accepts an optional positive safe JSON integer `revision` on `POST /api/free/github/query`. A pinned request requires the exact GitHub Actions OIDC audience `{origin}/api/free/github/query#{connection}/main/{revision}` with a canonical decimal revision. Omitting the field retains the original audience and selects the project revision observed during request processing. The updated manual workflow requires a pin.

Both forms run one discard-only batch against the connected project's database branch `main`. The repository, environment, workflow, ref, single-use token and grant checks continue to apply. The pin identifies a database image at admission, independent of the Git commit. A newer save after admission does not invalidate results for the admitted copy.

Invalid revision fields return 400. A mismatched audience returns 403. A stale revision returns 409 before SQL execution and daily quota reservation. The identity token is spent even on a stale revision. The successful response carries the admitted numeric revision. No schema or file format changes.
