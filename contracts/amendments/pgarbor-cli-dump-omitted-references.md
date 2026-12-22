# Dump refuses stored references to omitted relations

`Session::encode_text_naming` writes a value as text and returns the OIDs of the relations and types
that its `reg*` output names, at any depth. It is backed by `CatalogEnv::with_reg_seen`.

`dump` uses it to refuse (0A000), before anything is written, rows that name a user relation (or its
row type) that the dump does not create.
