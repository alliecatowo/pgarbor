# pgarbor-catalog: foreign key rows for referenced partitions

`model::Constraint` gains `referenced_side: bool` (serde default `false`). It marks the row a foreign
key has for one partition of the table it references: `table` is the referencing table, as in
`parent`, and `fk.ref_table` is the partition. Enforcement keeps using the declaring row; code that
walks `constraints_of` or `foreign_keys_referencing` for enforcement skips these rows.

`Constraint::trigger_count` now depends on the row (4 for a declaring row, 2 for a partition's on
either side). `Constraint::trigger_oid` maps a logical trigger position to its OID.

`CatalogSnapshot::load` adds the missing rows, and missing foreign key trigger OIDs, for older files.
Their OIDs start at `0xF000_0000`, which `CatalogData::max_oid` leaves out.
