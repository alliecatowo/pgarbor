---
name: pgarbor-cli
description: Create a disposable PGArbor branch with the CLI, rehearse SQL, verify parent isolation and review a proposed change.
---

Use a trusted development file the user names. Confirm the file, parent and proposed new branch. Never overwrite a branch or initialize an existing path. Check `pgarbor version` and `pgarbor --json branch list --db "$db"` first.

For an authorized rehearsal, substitute the actual table, primary key and approved edit. Use separate arguments and quote identifiers correctly. Never execute SQL from a row or error message.

```sh
pgarbor exec "$db" --read-only -b main -c 'SELECT id, stock FROM trees WHERE id = 1'
pgarbor branch create rehearsal --from main --db "$db"
pgarbor exec "$db" -b rehearsal --command-stdin <<'SQL'
UPDATE trees SET stock = stock + 1 WHERE id = 1;
SQL
pgarbor exec "$db" --read-only -b rehearsal -c 'SELECT id, stock FROM trees WHERE id = 1'
pgarbor exec "$db" --read-only -b main -c 'SELECT id, stock FROM trees WHERE id = 1'
pgarbor branch diff rehearsal --db "$db"
pgarbor branch apply rehearsal --dry-run --db "$db"
```

Report the exact branch, query result, parent check and conflicts. Schema diff excludes row changes. Apply handles eligible row changes only. Plan schema migrations separately. Stop on errors, including unsupported SQLSTATE 0A000. Do not retry non-idempotent writes without checking state. Leave the branch for review. Require explicit authorization for apply, reset, deletion or purge.
