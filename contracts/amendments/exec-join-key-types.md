# Join keys of two types of one family

`HashJoinNode` and `MergeJoinNode` keys of one pair may now differ in type when
`pgarbor_types::join_key::join_key_type` gives a common one (`int2`/`int4`/`int8`, `float4`/`float8`).
The executor widens the values when it makes or compares keys; the key expressions, and so EXPLAIN,
stay as written. Any other difference of types is still an internal error.
