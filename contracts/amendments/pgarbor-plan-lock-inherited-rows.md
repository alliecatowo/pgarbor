# plan / exec: row locks on partitioned and inherited tables

* `LockTarget` has two new fields. `inherited`: the rows can come from any member of the table's inheritance tree;
  its rowid slot then holds `ROW(member oid, rowid)` for a row of another member, as for UPDATE and DELETE.
  `start`: the slot of the table's first column. Columns no longer have to come right before the rowid slot, so a
  locking query can also read `tableoid`, whole rows and system columns.
* `LockRows` takes the table lock on every member and locks each row in the member that stores it. A cursor's
  position names that member.
* A row that was locked in a later version than the query read is tested again by running the plan below for it
  (`crate::recheck`, PG `EvalPlanQual`), in joins too. A locking join does not fail with 40001 any more.
