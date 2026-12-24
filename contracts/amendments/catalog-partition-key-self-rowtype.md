# catalog-partition-key-self-rowtype: a whole-row partition key

`PARTITION BY LIST ((t))` keys a table by its own row. PostgreSQL types that key by the table's rowtype, which
exists before the key is bound. Here the rowtype OID is allocated with the relation, after binding.

`ddl::spec::SELF_ROWTYPE` (`TypeId::RECORD`) is the `expr_type` of a `PartitionKeyItemSpec` whose expression is
the whole row of the table being created. `set_partition_key` stores it as the table's own rowtype in
`PartitionKey::expr_types`. Every other `expr_type` is stored as given, so a record-typed expression that is
not a bare whole-row reference is still refused as a pseudo-type. Partition bounds, the routing of rows and the
partition constraint then read the key type as the composite type of the table.

Partitions created from such a parent take their bounds (`FOR VALUES IN ('(1,2)')`) as that composite type.
Tables created before this amendment keep the `expr_type` they were stored with (RECORD for a whole-row key).
