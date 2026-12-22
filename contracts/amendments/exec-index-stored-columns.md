# exec / types: columns stored in index entries

* The value of a btree entry is `rowid u64 BE` followed by `tuple::encode_row(stored columns)` when the index
  has stored columns. It was the rowid alone. This extends `pgarbor-exec-01` and ARCHITECTURE section 4; the
  entry key does not change.
* Stored columns are the key columns from the first one on whose key bytes do not lead back to the value
  (`keycodec::reproduces`: numeric, float, `char(n)`, text under an ICU collation, arrays and so on), then the
  INCLUDE columns. An expression key is stored as NULL.
* An index of integer, text, date, timestamp, uuid, bool or bytea keys without INCLUDE columns has none: its
  entries are byte for byte what they were.
* Entries written before this amendment stay valid. An index-only scan fetches the row of such an entry, and
  REINDEX gives it its stored columns. A PGArbor from before this amendment reports XX001 for an entry with
  stored columns.
* An UPDATE that changes a stored column but no key byte (`1.0` to `1.00`, or an INCLUDE column) rewrites the
  entry's value.
* `pgarbor_types::keycodec` gains `reproduces` and `decode_value`. The key encoding itself is unchanged.
