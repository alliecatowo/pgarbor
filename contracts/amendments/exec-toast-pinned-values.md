# exec / storage format: an unchanged value that stays out of line

* PostgreSQL keeps the external pointer of an unchanged value on UPDATE, even when the new row would fit
  without it (`heap_toast_insert_or_update`). In PostgreSQL 18.6, a 1500-byte EXTERNAL value stays external when
  the other column is updated from 1300 bytes to 5: the id from `pg_column_toast_chunk_id` is the same,
  `pg_column_size` is 1500, and its one chunk stays in the TOAST table. VACUUM FULL then stores the row inline
  (size 1504, no chunk id).
* An entry of the long values of a row whose `storage` is `p` (storage code 3, `STORAGES` of `rowver`) is a
  value that stays out of line whatever the size of the row. Its storage is not kept, and it is written as
  `storage 3`; the column's storage counts for the value once VACUUM FULL or CLUSTER rewrites the row.
  The code is new: no earlier row has it, so earlier rows read as before.
* On UPDATE, the values of the old version that were out of line stay out of line (`p`), and the other kept
  values keep their identity as before (`exec-toast-values`). A rewrite (CLUSTER, VACUUM FULL) decides every
  value afresh.
* Sizing: a pinned value is measured as its pointer (`pgarbor_types::physical::StoredColumn::pinned`) before any
  other value is moved, and `pg_column_size` reports its bytes in the TOAST table.
