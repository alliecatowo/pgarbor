# Amendment: LIKE under nondeterministic ICU collations

- `pgarbor-types` depends on `icu_collator` and `icu_locale_core` (ICU4X, pure Rust, CLDR data compiled in).
  `text::collate::IcuCollator` opens the collation of a language tag; settings it cannot honor (`kr`, `kb`,
  `vt`, ...) are 0A000 (SQL-14).
- `pgarbor-sql`: a `COLLATE` clause on an operand of LIKE may name an ICU collation, and one on an operand of
  ILIKE, SIMILAR TO or a regular expression operator a nondeterministic one.
  `OpExpr::explicit_collation` gives that collation to the executor.
- `pgarbor-exec` runs LIKE under it and raises PostgreSQL's 0A000 for ILIKE and regular expressions.
- Unchanged: every other use of these collations in an expression is 0A000 (SQL-14), see
  `pgarbor-catalog-09-extensibility-and-inheritance`.
