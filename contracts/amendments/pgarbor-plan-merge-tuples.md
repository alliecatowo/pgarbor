# pgarbor-plan: MERGE tuple counts

`ScanCounters` gains `merge_tuples: Option<MergeTuples>` (inserted, updated, deleted, skipped), which the
`ModifyTable` operator of a MERGE fills for `EXPLAIN ANALYZE` (`Tuples:` line, PG `show_modifytable_info`).
