# pgarbor-plan: `KeyEq::IsNull`

`KeyEq` gains `IsNull`, the index condition `key IS NULL`. It carries no expression; the executor
looks up the NULL entry of that key column.

`IndexScan::index_cond` may also hold conditions derived from a pattern prefix (`>=` / `<` or their
`~>=~` / `~<~` forms) while the `LIKE` or regex qual stays in `filter`. Their `OpRef::proc` is 0:
they are shown by EXPLAIN and never evaluated, since `recheck_index_cond` is false.
