# exec / storage keys: space of dead rows

* Space 3 has a second owner: `pgarbor-exec` (`heap_space.rs`) writes keys that start with
  `00 00 00 03 "spc:" [relation u32 BE]`. Values are sequences of LEB128 numbers.

  | rest of the key | value |
  |---|---|
  | nothing, table | where the last VACUUM left the rows: pages, first unseen row id, TOAST pages, `(row id, page)` runs |
  | nothing, index | pages the index has beyond its entries, dead entries it never had |
  | `[row id u64 BE]` | dead versions of the row since the last VACUUM: transaction, count, bytes, pruned bytes, line pointers, index entries, TOAST chunks, bytes of the chunks |

  They are written in the transaction of the DELETE, UPDATE or VACUUM, so they branch and roll back with the
  rows. Files without them read as tables without dead rows. New storage for a relation deletes them.
* Dead-row records are written with `put_fresh` while the row is locked: they take no lock of their own, and
  a VACUUM never waits for a writer.
* `pg_relation_size` and its relatives, `pg_class.relpages` and the dead rows of `ANALYZE VERBOSE` count
  this space. This replaces the second point of amendment `exec-relation-size` ("space of deleted rows is
  never counted").
* `BoundVacuum` carries `process_main`, `process_toast`, `truncate` and `index_cleanup`.
