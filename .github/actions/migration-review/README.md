# PGArbor Migration Review Action

Composite GitHub Action that runs `pgarbor migrate check --json`, `pgarbor diff-sql --json`, and optional `pgarbor plan-diff --json`, then renders a structured Markdown PR review comment via `render_review.py`.

The rendered review includes:
- Pass / fail badge and summary table
- Execution error details (SQLSTATE, statement index, message, hint) if SQL fails
- Hazard table (`severity`, `rule`, `line`, `message`)
- Table row-count deltas (`table`, `before`, `after`, `delta`)
- Schema change list (when present)
- Optional `plan-diff` regression table
- Collapsible `<details>` DDL preview

## Usage

```yaml
- uses: alliecatowo/pgarbor/.github/actions/setup-pgarbor@main
  with:
    version: v0.1.0-pre-alpha.5

- uses: alliecatowo/pgarbor/.github/actions/migration-review@main
  with:
    sql-file: migrations/0042_add_index.sql
    db-path: fixtures/app.pga
    branch: main
    plan-diff-sql: queries/critical.sql
    github-token: ${{ secrets.GITHUB_TOKEN }}
```

## Standalone renderer

`render_review.py` uses only the Python standard library:

```sh
python3 .github/actions/migration-review/render_review.py \
  --migrate-json migrate-check.json \
  --diff-sql diff-sql.json \
  --plan-diff-json plan-diff.json \
  --output review.md
```

Run built-in tests with:

```sh
python3 .github/actions/migration-review/render_review.py --self-test
```
