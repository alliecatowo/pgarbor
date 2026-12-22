# pgarbor-catalog: table access method

`CreateTableExtra::access_method` names the method from `USING` or `default_table_access_method`;
`Relation::access_method` stores its OID (0 = `heap`), reported as `relam` and tracked as a
dependency. Storage is unchanged.
