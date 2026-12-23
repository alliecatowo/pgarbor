# pgarbor-catalog: rights that DDL functions check

- `create_index`, `rename_index`, `rename_function`, `alter_function_owner`, `alter_add_constraint` (index
  constraints) and `alter_add_column` / `alter_add_identity` (owned sequences) also need CREATE on the schema.
- DROP accepts the owner of the object's schema (`require_drop_owner`).
- `require_owner` on a role needs CREATEROLE and its ADMIN option, and superuser for a superuser.
- `refresh_matview` needs MAINTAIN on the materialized view, not its ownership.
- `CatalogEnv::has_relation_privilege` tells whether the current user holds a privilege on a relation.
