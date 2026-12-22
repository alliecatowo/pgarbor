# pgarbor-sql: privileges of writes, and what an error may show

`TargetTable` gains `requires: Vec<RulePrivilege>`: everything a statement needs besides writing its target.

- `SELECT` on the target columns it reads: WHERE, SET values, RETURNING, `excluded`, and the columns of an
  `ON CONFLICT` arbiter. When it names no column, `SELECT` on any one column is enough.
- For a write through a view: the same privileges for the caller on the view, and for each view's owner on the
  relation below it (PG `rewriteTargetView`). A `security_invoker` view passes the caller on.

The executor checks `requires` before the target itself, and before the views the statement reads. Row-level
security on the target applies to the role the target is checked as.

`StmtState` gains `written`: the running DML targets with the columns they write. The DETAIL of a constraint
violation shows only values that the current user may read or wrote, and nothing under row-level security.
