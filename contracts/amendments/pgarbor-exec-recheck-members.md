# pgarbor-exec: changed rows of partitions and inheritance children

- `EpqPolicy::members`: for an UPDATE or DELETE whose target has inheritance members, the conditions on the rows
  of each member. A row that another transaction changed meanwhile is tested again in its latest version and then
  written, as rows of plain tables are, instead of failing with 40001. Input rows that also hold a joined
  table's columns still fail.
- `dml_inherit::update_member` / `delete_member` lock and test the row. MERGE locks it with
  `lock_merge_target`, which also runs the WHEN clauses again, and calls `update_locked_member` /
  `delete_locked_member`.
