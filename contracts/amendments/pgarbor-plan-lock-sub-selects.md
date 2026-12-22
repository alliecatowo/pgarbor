# plan / exec: row locks of sub-selects and views

* `FOR UPDATE` and `FOR SHARE` also lock the rows that sub-selects and views in FROM read. The planner spreads the
  clauses (`crate::row_marks`): a sub-select that only joins and filters becomes part of the query around it, any other
  one gets a locking clause of its own. The bound query keeps the clauses as written.
* `LogicalLockRows.tables` is a list of `LockedTable`, and `LockTarget` has `strength`, `wait` and `check_as`: one
  `LockRows` locks each table in its own way. `LogicalLockRows` and `LockRowsNode` have no `strength` and `wait`.
* `ViewAccess.locked`: the statement locks the view's rows, which takes `UPDATE` on the view.
* Locks on the side of an outer join that may have no row are refused with 0A000, after the planner has reduced the
  outer joins that its conditions allow.
* `LogicalLockRows.barrier`: the query is a `security_barrier` view. A condition on its rows goes below the locks only if
  it is leakproof.
