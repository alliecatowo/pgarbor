# catalog-opclass-key-encoding: bpchar and text keys of older builds

An index compares by its operator class, so `bpchar_ops` over a text column (or a domain over one) keys the
values as bpchar does, trailing spaces ignored. Earlier builds encoded by the type of the column.

`Index` gains `keys_by_opclass` (serde default false), set by CREATE INDEX and by every rebuild (REINDEX).
An index without it whose key encoding differs between the two rules is stale: the planner does not scan it,
and writing or probing it is SQLSTATE 55000. In a file opened for writing, the first client of a database
runs REINDEX on each stale index before its first statement. One that cannot be rebuilt (a unique index over
values the old keys let in twice) stays stale until the user drops it or removes the duplicates.
