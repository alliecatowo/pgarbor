# Stored regtype constant dependencies

`query_dependencies` and the stored-expression dependency walker consult the binding catalog for existing objects referenced by reg* constants. Numeric OID literals that do not name a real object do not create a dependency.
