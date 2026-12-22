# pgarbor-catalog: dropped-object flags

`pg_event_trigger_dropped_objects()` reports `original` and `normal` for each object.
`DropItem` gains `normal`, and `DdlOutcome` gains `dropped_original` and `dropped_normal`
(subsets of `dropped`). `record_dropped` keeps its meaning and marks the object as original.
