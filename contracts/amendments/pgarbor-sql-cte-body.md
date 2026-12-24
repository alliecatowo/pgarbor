# pgarbor-sql: CteEntry carries the bound body

`binder::cte::CteEntry` gains `body: Option<Arc<BoundQuery>>`, set when a non-recursive query item
is finished (the same `Arc` as `CteBody::Query`). It lets field selection on a record column of a
CTE reach the `ROW(..)` the item returns (PG `expandRecordVariable`). `None` for recursive,
data-modifying and not yet analyzed items. No other behavior changes.
