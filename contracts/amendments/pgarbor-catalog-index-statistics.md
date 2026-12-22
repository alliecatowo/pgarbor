# pgarbor-catalog: index column statistics targets

`IndexKey` gains `stat_target: Option<i16>` (serde default), set by `ALTER INDEX ... SET STATISTICS`
and shown as `pg_attribute.attstattarget`.
