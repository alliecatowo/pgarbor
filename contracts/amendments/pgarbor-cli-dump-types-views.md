# pgarbor-cli: dumping user types and views

`dump` (CLI-26) now creates enum, domain, composite and range types, views and materialized views
(`cmd/dump_objects.rs`), where it refused them before. It still refuses the other object kinds, and
types or views it cannot order (for example a composite type made of a table's row type).
