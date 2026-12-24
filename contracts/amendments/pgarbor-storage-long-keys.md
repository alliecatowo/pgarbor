# Keys longer than a tree node takes

PostgreSQL compresses an index value before it checks the length of the entry (2704 bytes for a B-tree), so
the key of an entry can be much longer than `max_key_len` (a quarter page less 64 bytes).

- `btree::long_key` stores a key longer than `max_key_len` under a stand-in of exactly `max_key_len + 1`
  bytes: the first bytes of the key and the SHA-256 of the whole key. The value then starts with the length
  of the key (u32 LE) and the key. No ordinary key has that length, so the two cannot be mistaken.
- `TreeSnapshot`, `WriteTxn`, `TreeWriter` and `ExportBuilder` take and return whole keys, in their order.
  `gc`, `doctor` and the page-level branch compare see the stored form, which starts with the same relation
  OID.
- The commit that writes the first such key sets the required feature `FEATURE_LONG_KEYS` (bit 34). An
  older build refuses the file.
- The executor applies PostgreSQL's limits (`index_key::check_entry_size`) when it stores an entry.
