# Stored copies of built-in operator families

`ALTER OPERATOR FAMILY ... ADD` on a built-in family stores a copy of the family with all of its members.
A build that does not know this lists the compiled-in members and the stored ones together, so `pg_opfamily`,
`pg_amop` and `pg_amproc` show duplicate rows.

- `pgarbor-storage`: new required feature bit `FEATURE_BUILTIN_FAMILY_MEMBERS` (`1 << 38`), part of
  `KNOWN_FEATURES`. An older build refuses a file that carries it.
- `pgarbor-exec`: `ExecTxn::note_builtin_family_members`, a provided method that does nothing for a view that
  is not backed by a database file. The DDL driver calls it for a statement that writes such a copy.
