# pgarbor-catalog amendment: index constraints of partitioned tables

- `add_constraint`, `drop_constraint` and `alter_constraint` accept EXCLUDE constraints on a partitioned table; `ALTER TABLE ONLY` adds PRIMARY KEY / UNIQUE / EXCLUDE to the parent alone, with `Index::valid = false` while it has partitions.
- An index is adopted by a parent index when PostgreSQL's `CompareIndexInfo` rules match: sort options, storage parameters and deferrability are not compared. An invalid adopted index makes the parent invalid.
- `CREATE TABLE ... PARTITION OF` clones the parent's indexes before it adds the constraints the statement declares.
- `Constraint::no_inherit` is true for PRIMARY KEY / UNIQUE, and false for the copy a partition gets.
- New: `index_am::{opclass_family, equality_operator}`.
