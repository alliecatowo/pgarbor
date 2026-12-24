# Amendment: names of TOAST relations, and row locks on pg_class

- `ToastTable` has optional `name` and `index_name`, set by `ALTER TABLE | INDEX ... RENAME` under
  `allow_system_table_mods`. Records without them read as before. It is no longer `Copy`.
- The catalog record of a relation, index or sequence is the key of its `pg_class` row. DDL writes it under
  FOR NO KEY UPDATE (deletes under FOR UPDATE), and `SELECT ... FOR ... FROM pg_class` locks the same key.
- A statement that writes or deletes a value PostgreSQL would store out of line locks the TOAST relation
  ROW EXCLUSIVE; DROP TABLE locks it ACCESS EXCLUSIVE.
