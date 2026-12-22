# Amendment: RequireEmptyTable records its origin

`FollowUp::RequireEmptyTable` gains `origin_table: bool`.

- `false`: the change was ALTER TYPE on a composite type (unchanged behavior). The executor raises
  0A000 `cannot alter type "c" because column "u.c" uses it`.
- `true`: the change was ALTER TABLE on a table whose row type a non-empty table column uses
  (ADD COLUMN that rewrites). The executor raises 0A000
  `cannot alter table "t" because column "u.c" uses its row type`
  (`errors::cannot_alter_table_column_uses_row_type`).

The check itself (only non-empty tables trigger it) is unchanged.
