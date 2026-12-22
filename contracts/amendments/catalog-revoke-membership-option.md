# catalog: REVOKE ADMIN | INHERIT | SET OPTION FOR a role membership

`CatalogTxn::revoke_role(spec, option, cascade)` takes `Option<MembershipOption>` instead of the flag
`admin_option_only`. `None` revokes the membership. `Some(Admin | Inherit | Set)` clears that one option
and keeps the row (PG `plan_single_revoke`). Clearing INHERIT or SET never touches grants the member
made; clearing ADMIN does, as before.

`BoundStatement::RevokeRole` carries the same `option`.
