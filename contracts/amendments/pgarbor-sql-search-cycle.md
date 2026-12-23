# pgarbor-sql: `BoundCte::search_cycle`

`BoundCte` gains `search_cycle: Option<Box<SearchCycle>>` (with `SearchClause` and `CycleClause`).
The `SEARCH` / `CYCLE` rewrite stays in the binder; the field records the clauses so that the deparser
can undo the rewrite and print a stored definition as written. Planner and executor ignore it.
