# pgarbor-catalog: collation of a partition key column

`PartitionKey::collations` (parallel to `columns`, 0 = the column's own) and `PartitionKeyItemSpec::collation`
keep the `COLLATE` written on a column key, so `a COLLATE "C"` is a column key, not an expression.
Routing is unchanged: every collation compares in codepoint order.
