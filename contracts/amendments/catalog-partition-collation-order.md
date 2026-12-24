# catalog-partition-collation-order: partitioned tables of older builds

A range or list partition key places rows in the order of its collation, as PostgreSQL does. Earlier builds,
releases included, compared all text in byte order, so a table they partitioned under an ICU collation has
rows where the collation's order does not look.

`PartitionKey` gains `placed_by_collation` (serde default false), set by every CREATE TABLE ... PARTITION BY.
A range or list key without it keeps byte order for each item whose collation is an ICU one: routing by INSERT, UPDATE and
COPY, the checks of new and attached bounds and of the default partition, the order of the partitions, and
the partition constraint, which then says `COLLATE "C"`. No row moves. Keys in `C`, `POSIX` and other
byte-ordered collations are the same either way. A hash key under a nondeterministic collation is likewise hashed by its bytes. The planner does not prune such a table by comparisons of the
collation and does not join or aggregate it partition by partition.

A composite key type whose attribute has an ICU collation of its own is not covered.

To move a table to PostgreSQL's order, create a new partitioned table with the same key and bounds, copy the
rows with `INSERT INTO new SELECT * FROM old`, drop the old table and rename the new one. Bounds that are
valid in byte order can be empty or overlap in the collation's order and then have to be chosen anew.
