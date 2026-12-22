# pgarbor-catalog: `CatalogSnapshot::typed_tables_of`

`typed_tables_of(composite: Oid) -> Vec<Oid>` lists the tables made with `CREATE TABLE ... OF` from a
composite type relation. The binder uses it to refuse ALTER TYPE without CASCADE (2BP01), and the
executor uses it to carry an attribute change on to those tables.
