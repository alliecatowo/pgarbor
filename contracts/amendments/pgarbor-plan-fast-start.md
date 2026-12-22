# pgarbor-plan: `PlanOptions::fast_start`

`PlanOptions` gains `fast_start: bool` (default false), set while planning the query of `DECLARE`.
PostgreSQL plans cursors with `cursor_tuple_fraction`, so an index that gives the `ORDER BY` wins
over a sort. PGArbor does not cost the fraction: with `fast_start`, a sort directly over one table
scan (through its projection) takes such an index, and the value of `cursor_tuple_fraction` is not read.
