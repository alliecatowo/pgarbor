# INSERT source projection identity and conflict target positions

`BoundInsert::source_coercion` identifies the binder-generated projection of an INSERT query source. Stored-statement deparsing and dependency collection unwrap only an explicitly marked projection, never a user query with the same alias.

The parser also carries the opening-parenthesis location of an ON CONFLICT inference list as a dedicated marker for the binder, preserving PostgreSQL's unknown-column diagnostic position.
