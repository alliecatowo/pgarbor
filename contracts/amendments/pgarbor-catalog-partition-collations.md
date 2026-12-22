# Effective partition key collations

This amends the `PartitionKeyItemSpec` and `PartitionKey` contracts. The binder records an
optional effective collation on each item, and catalog DDL persists the resolved OID in a new
`collations` vector parallel to the key columns. The vector defaults to empty when opening an
older catalog row; virtual catalog reads fall back to the column/type defaults for old data.
Explicit column COLLATE clauses remain column keys; explicitly collated expressions retain their
expression text and effective collation. The partition catalog and unique-index checks use the
persisted value.
