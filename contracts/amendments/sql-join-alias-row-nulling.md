# pgarbor-sql: `NsItem.join_row`

`NsItem` (binder scope contract) gains `join_row: Option<JoinRow>`, set on a join that has an alias.

`JoinRow` holds the range entries of which one at least has a row in every row of the join, and whether an outer join
above the alias may fill the join with NULLs. A whole-row reference to such an alias is NULL, not a row of NULLs, when
none of those entries has a row, as PostgreSQL's nulling of the expanded join alias gives.
