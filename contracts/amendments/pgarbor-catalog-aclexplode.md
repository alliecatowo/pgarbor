# pgarbor-catalog: aclexplode

`aclexplode(aclitem[])` moves from `ImplModule::Unsupported` to `ImplModule::External` and is
added to `sysfuncs::introspect::NAMES` and `SET_NAMES`. It returns one record
(grantor oid, grantee oid, privilege_type text, is_grantable bool) per privilege bit of each
aclitem, in array order and ascending acl bit, as PostgreSQL does.

Two helpers become `pub(crate)` for it: `ddl::grant::PRIV_NAMES` and
`snapshot::build::parse_acl_item`. The generator rule in `pgarbor-types/gen/gen_tables.py`
is updated to match the regenerated proc table entry.
