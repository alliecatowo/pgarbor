# catalog: name lookup honors USAGE on schemas

`resolve_search_path(snapshot, path, current_user, database, temp_namespace)` takes the role and the
database by OID instead of the role's name, and no longer returns a `Result`. Schemas on which the
role has no USAGE are left out, like schemas that do not exist (PG `preprocessNamespacePath`). The
implicit `pg_catalog` and temporary schema are searched without a check.

`CatalogEnv` keeps the `search_path` setting it was built from. `with_snapshot`, `with_session`,
`with_current_user` and `with_temp_namespace` resolve it again, so the path follows schemas, grants
and memberships that change inside a statement. An environment built with `with_resolved` keeps the
path it was given.

`CatalogEnv::namespace_for_use` is the lookup for a schema named in front of an object (PG
`LookupExplicitNamespace`): 3F000 when missing, 42501 without USAGE. All lookups of existing objects
use it. It does not check while stored text is re-bound, because PG stores the OIDs of the objects.
`explicit_namespace` stays the check-free lookup for creation targets and existence tests.

`CatalogEnv::operator_in_namespace` replaces `lookup_operator_opt`.

`acl::SchemaRights` answers schema privileges, including the USAGE that `pg_read_all_data` and
`pg_write_all_data` have on every schema.
