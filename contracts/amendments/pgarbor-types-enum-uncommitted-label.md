# pgarbor-types / pgarbor-catalog: uncommitted enum labels

`TypeEnv` gains `enum_label_is_uncommitted(enum_oid, label_oid) -> bool` (default `false`), and
`CatalogEnv` gains `with_committed` / `committed`, holding the last committed catalog of the branch.

PostgreSQL rejects (55P04) a label that the current transaction added to an already existing enum.
`enum_in`, `enum_recv`, `enum_first`, `enum_last` and `enum_range` ask the environment before
handing such a label out. Labels of types created in the same transaction stay usable.
