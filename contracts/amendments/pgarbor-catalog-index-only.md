# pgarbor-catalog: `IndexSpec::only`

`IndexSpec` gains `only` (`CREATE INDEX ... ON ONLY t`). On a partitioned table with partitions the
index is not propagated and is created with `indisvalid = false`.
