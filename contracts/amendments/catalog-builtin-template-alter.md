# catalog-builtin-template-alter: metadata materialization for built-in templates

- catalog: Built-in template databases (`template1` OID `1`, `template0` OID `4`) live in compiled-in
  defaults until first modified. `CatalogTxn::update_database` now falls back to
  `self.snapshot()?.database(oid).cloned()` when `self.data.databases` does not yet hold the row,
  mutates the copy, and persists it with `CatalogObject::Database(r)` (shared space-1 key `b'd'`).
- On reload, `persist::codec::load_data` decodes all `ObjKind::Database` rows regardless of OID and
  `CatalogSnapshot::build` overlays `data.databases` on top of `defaults.databases`.
- `ALTER DATABASE` metadata mutations (`OWNER TO`, `SET`/`RESET`, `REFRESH COLLATION VERSION`,
  options `ALLOW_CONNECTIONS`/`CONNECTION LIMIT`/`IS_TEMPLATE`, and `set_database_acl` for
  `UPDATE pg_database SET datacl`), `GRANT`/`REVOKE ... ON DATABASE`, direct
  `UPDATE pg_database SET datconnlimit|datallowconn|datistemplate`, and
  `ALTER ROLE ALL IN DATABASE ... SET ...` now work uniformly on `template0` and `template1`
  without `0A000` or state-dependent flips based on prior materialization.
- Operations tied to compiled-in template identity check `matches!(oid, 1 | 4)` instead of
  `!self.data.databases.contains_key(&oid)`:
  - `rename_database` still rejects renaming `template0`/`template1` (`42501`).
  - `create_database` still treats `template0`/`template1` as pristine (`template_oid = None`).
  - `check_move_database` still rejects `SET TABLESPACE` on `template0`/`template1` (`0A000`).
  - `drop_database` rejects dropping `template0`/`template1` (`0A000`, `CAT-09`) so deleting a
    materialized row cannot silently resurrect the compiled-in default on rebuild.
