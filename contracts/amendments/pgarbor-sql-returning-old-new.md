# RETURNING OLD / NEW (pgarbor-sql, pgarbor-plan)

- `ir::PseudoRelation` gains `Old` and `New`.
- `BoundInsert`, `BoundUpdate` and `BoundDelete` gain `old_rt` / `new_rt` (0 when RETURNING reads neither),
  matching the fields `BoundMerge` already has.
- `ModifyTableNode` gains `returning_versions`: the RETURNING input row then ends with
  `tableoid ++ old (ncols) ++ old tableoid ++ new (ncols) ++ new tableoid`; a missing row is all NULL.
- DML result columns report `TargetEntry::origin`, as query outputs do.
