# pgarbor-exec: entries written by an index build are marked

The top bit of the rowid in an index entry's value is set for entries that `CREATE INDEX` or `REINDEX` wrote into a
btree PostgreSQL would deduplicate (not unique, no INCLUDE, key types whose equal values are equal images).
`rowid_of_entry_value` masks it, so rowids (a counter) stay below 2^63. PostgreSQL keeps such equal keys in one posting list, which a backward scan returns
in ascending row order; entries written later come first, newest first. Posting lists that PostgreSQL forms when a
full page is deduplicated, and the split of very long lists, are not modelled. Databases written before have no
marks and read as before.
