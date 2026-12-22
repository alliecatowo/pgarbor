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
  Deletes run first, then updates, then inserts; a statement failing a constraint is retried after
  the rest. Changes that still block each other, such as swapped unique values or rows referring to
  each other, run as one statement that deletes the old rows and inserts the new ones. Any other
  constraint violation, or one left over, is the command's error.
- If that replay fails or changes other rows, it is undone and repeated with the deletes last, so that
  a cascading delete does not reach rows the branch moved away.
- If that fails too, rows are paired by an unchanged, non-null unique key where this is
  unambiguous, and a changed primary key is replayed as an UPDATE, so that no delete action fires.
  The final check is the same.
- Column values are written as stored: defaults are not evaluated again, identity values are kept,
  generated columns are computed by the parent.
- `reg*` values (also inside arrays and composites) are read, replayed and compared as OIDs, so a
  rename on the parent cannot redirect them. For this `TypeEnv` has `reg_as_oid` (default false) and
  `CatalogEnv` has `with_reg_as_oid`.
- A sequence the branch advanced is set on the parent. If both sides advanced it, the value further
  along its direction is kept (a cycling sequence is a conflict). The sequences are set together with
  the commit of the rows, from the values the parent has reached by then.
- The fork point does not move, so applying the same branch again reports the applied rows as
  changed on both sides.
- Table contents are read whole and held in memory.
- Deferred constraints are checked before the sequences are set, in a dry run too.
- `ApplyReport::changes` holds the statements in the order they are first tried (row changes, then
  `setval` for the sequences to set). `--dry-run` prints them;
  `--json` reports them in `changes`.
- While `pgarbor serve` holds the file, the command runs inside the serving process.
- A dry run does everything except setting the sequences and COMMIT. A dry run still creates the temporary
  branches, so it needs a writable file.

A role renamed on the parent since the fork is compared under its old name, so the objects that
name it as owner or grantee do not count as changed.
