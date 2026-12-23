# Bundled extensions (CAT-EXT-05)

- Bundled: `btree_gin`, `btree_gist`, `citext`, `cube`, `earthdistance`, `hstore`, `ltree`, `pg_trgm`,
  `plpgsql`, `xml2`. `ddl/contrib.rs` has their control data (`CONTROLS`), `ddl/contrib_scripts/` their
  objects per version, taken from PostgreSQL 18.6 catalogs, and `ddl/contrib_sql.rs` the functions and
  domains that need the SQL layer. `LANGUAGE c` functions are looked up by symbol in
  `pgarbor_types::contrib`; one that is missing there fails with 0A000 when called. Users still cannot
  create C functions.
- `CREATE EXTENSION` runs in the executor (`ddl_ext::create_extension`): `CatalogTxn::plan_extension`
  checks the clauses and names the missing dependency, `install_extension` makes the objects, and the
  SQL statements then run as the script role on the script's search path. `CatalogTxn::create_extension`
  is gone.
- `DROP EXTENSION plpgsql` works: `ExtObject::DroppedBuiltin(oid)` (new, last variant) marks a dropped
  compiled-in object, and `CREATE EXTENSION plpgsql` removes the marks.
- `TypeEnv::type_order(oid)` (default `None`) is the order of an extension's base type: the comparison
  function of its default btree operator class, as a `contrib::Order`.
- `index_am::{key_rule, search_strategy}` take the environment, because operator classes may be stored ones.
  GiST, SP-GiST and GIN classes of extensions read every row and check it with the operator.
- `ExtDdl` gains `DependsOnExtension`; `ExtObjRef` gains `Relation`, `Type`, `Schema`, `Routine` and
  `Trigger`. The SQL AST gains `ExtStmt::DependsOnExtension` and `ObjectRef::Trigger`.
- A user base type over a builtin type's I/O code is binary compatible with that type when an
  `internal` function is declared over it.

- `ALTER EXTENSION ... UPDATE [TO version]` goes through `CatalogTxn::plan_extension_update` and
  `update_extension` like `CREATE EXTENSION`. The object lists of the two versions say what the update scripts add;
  where a later version changes or drops an object of the earlier one the update returns 0A000.
  `CatalogTxn::alter_extension` is gone (`check_extension_schema` has the checks of SET SCHEMA).
- `Control::parallel_from`: the first version whose functions have the parallel marking of the lists.

Not provided: other `contrib` extensions, updates that change or drop objects, `hstore` subscripting and record conversion, `xpath_table`, `xslt_process`, calling index support
functions, btree indexes on `cube`, and index searches through a btree index on an extension type (the
index enforces uniqueness only).
