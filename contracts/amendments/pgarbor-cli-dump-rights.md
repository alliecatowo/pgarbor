# CLI-26 dump: rights, comments and foreign objects

`dump` (CLI-26) now writes what it used to refuse, so that a reload restores the same rights and comments:

- Comments (`COMMENT ON`) on functions, procedures, aggregates, types and domains, table and domain
  constraints, triggers, rules, policies, collations, operators, casts, conversions, foreign-data
  wrappers, servers and event triggers. Each target is named by `pg_identify_object`.
- Owners (`ALTER ... OWNER TO`) and privileges (`GRANT`/`REVOKE`) of types, domains, collations,
  operators, conversions, foreign-data wrappers and servers, and of aggregates.
- Column privileges of tables and views (`GRANT SELECT(col) ON TABLE ...`), and `pg_default_acl` rows
  (`ALTER DEFAULT PRIVILEGES`), written after the objects they could affect.
- Foreign-data wrappers, servers and user mappings, created before the tables.
- Ordered-set, moving-aggregate, combine, serial and sort-operator aggregates.
- Rules on views, and `NOT ENFORCED` constraints.
- Options `-s`/`--schema-only`, `-a`/`--data-only` (short forms) and `--no-comments`.

Still refused with CLI-26: hypothetical-set aggregates, foreign-data wrappers whose handler or
validator is a function, user-defined languages, operator classes and families, text search objects
owned by another role, and security labels.
