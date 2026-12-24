# pgarbor-catalog: operator class parameters

BRIN parameters use `opclass_options`, the `(name, value)` pairs that `model::index::IndexKey` and
`ddl::spec::IndexKeySpec` already carry, shown as `pg_attribute.attoptions` of the index and in
`pg_get_indexdef`. `create_index` checks those of a BRIN key against the parameters of the class
(`index_am::validate_opclass_options`). `index_am::KeyRule` gains `MinMaxMulti` and `Bloom`.
Only the BRIN classes take parameters this way; GiST `siglen` is still validated by the parser.
