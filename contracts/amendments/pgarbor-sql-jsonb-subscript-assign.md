# pgarbor-sql: `SubscriptAssignExpr` over jsonb

For a jsonb container, each `SubscriptItem.lower` is an int4 or text expression (an array index or
object key), `upper` is None, `is_slice` is false and `value` is jsonb. A NULL container and missing
intermediate elements are created (PG `jsonb_set_element`).
