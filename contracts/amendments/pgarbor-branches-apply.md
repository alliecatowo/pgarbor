# pgarbor-branches: apply a branch to its parent

`Database::apply_branch(name, dry_run)` and `pgarbor branch apply <NAME> [--dry-run]` carry the row
and sequence changes a branch made since its fork point to the branch it was forked from, in the
`postgres` database. New: `CreateSource::ForkPoint`, `ApplyReport`, `BranchCommand::Apply`.

## Rules
Everything is applied or nothing is. Any of these is listed as a conflict, all of them together,
and nothing is written:

- The branch changed a schema object (schema changes are not applied), or anything stored that is not
  table rows, indexes, sequences or branch metadata (large objects, materialized view contents).
  Triggers, policies, rules, role memberships and extensibility objects count too, although the
  schema diff does not list them. Statistics collected by ANALYZE do not count and are not applied.
  Rows of a table the branch redefined are not compared; those of all other tables still are.
- The parent changed a table, a column or a constraint of a table whose rows the branch changed. An
  index the parent added or dropped is not a conflict: the writes maintain and enforce it.
- A row changed on both sides since the fork, by primary key. Two identical changes also count.
- The branch changed rows of a table without a primary key.
- A table with row changes has, on the parent, an enabled user trigger or a rule. The rows of the
  branch already hold their effects; nothing is run twice.
- After the writes, a parent table holds something other than its previous rows plus the branch's
  changes (a cascading referential action would do that).

## How
- The fork point and the branch head are read through temporary `pgarbor_apply_*` branches, deleted
  afterwards. A crash can leave them behind; they can be deleted by hand.
- One REPEATABLE READ transaction on the parent locks its tables in EXCLUSIVE mode before it reads.
  Inserts run first, then updates, then deletes, so that a cascading delete does not reach rows the
  branch moved away; a statement failing a constraint is retried after the rest. Any other
  constraint violation, or one left over, is the command's error. Deferred constraints are checked
  before any sequence is set, in a dry run too.
- Column values are written as stored: defaults are not evaluated again, identity values are kept,
  generated columns are computed by the parent.
- A sequence the branch advanced is set on the parent. If both sides advanced it, the value further
  along its direction is kept (a cycling sequence is a conflict). `setval` runs just before COMMIT,
  and is skipped if `nextval` calls on the parent went past the value in the meantime.
- The fork point does not move, so applying the same branch again reports the applied rows as
  changed on both sides.
- Table contents are read whole and held in memory.
- Deferred constraints are checked before the sequences are set, in a dry run too.
- `ApplyReport::changes` holds the statements (row changes, then `setval`). `--dry-run` prints them;
  `--json` reports them in `changes`.
- While `pgarbor serve` holds the file, the command runs inside the serving process.
- A dry run does everything except `setval` and COMMIT. A dry run still creates the temporary
  branches, so it needs a writable file.

Updates that block each other on a unique value (a swap) are applied as a delete of the old rows
followed by inserts of the new ones.
