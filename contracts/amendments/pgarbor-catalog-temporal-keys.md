# Keys WITHOUT OVERLAPS and foreign keys with PERIOD

- `ConstraintSpec::period`: the last column of a `PrimaryKey` or `Unique` spec is `WITHOUT OVERLAPS`, or the last
  column of a `ForeignKey` spec and of its referenced key is a `PERIOD`. `Constraint::period` is `conperiod`.
- The key's index is a GiST index with `unique` and `exclusion` both set. `Constraint::exclusion_ops` holds the
  `=` operators and, for the last column, `&&`, taken from the operator classes (`index_am::compare_operator`).
- In the executor `IndexDesc::unique` stays false for such an index, because its keys are compared by the
  operators and not by their bytes. `IndexDesc::without_overlaps` adds the check for empty ranges.
- The parser hands the clauses to the binder in identifiers no statement can contain (`temporal_keys`).
