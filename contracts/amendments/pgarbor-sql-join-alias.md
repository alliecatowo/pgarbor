# pgarbor-sql: the IR keeps a parenthesized join's alias

`JoinItem` gains `alias: Option<JoinAlias>` (name, and the column alias list keyed by the input
column each name reads). References stay bound to the input columns; only the deparser reads it.
