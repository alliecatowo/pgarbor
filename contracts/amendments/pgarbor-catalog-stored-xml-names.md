# pgarbor-catalog: StoredExpr records XML name lists

`StoredExpr` gains `xml_names: Vec<Vec<String>>` (serde default): the mapped names of `XMLFOREST`/`XMLATTRIBUTES`
lists that `AS` labels would not give back (names inferred from a column escape `:` and a leading `xml`). The text
prints the unmapped names, as PG does. `CatalogEnv::enter_stored_casts` now takes the `StoredExpr`. One stored
expression holding both forms of the same names is refused with 0A000.
