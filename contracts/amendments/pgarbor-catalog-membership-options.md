# pgarbor-catalog: MembershipSpec options are optional (w1a-031)

`ddl::spec::MembershipSpec` (CONTRACT) changes `admin_option` and `set_option` from `bool` to
`Option<bool>`, matching `inherit_option`. `None` means the option was not written in the statement.

Why: with plain booleans, `GRANT r TO m WITH ADMIN FALSE` on an existing membership was
indistinguishable from an omitted ADMIN, so the grant emitted the "already been granted membership"
NOTICE and kept ADMIN true. PG `AddRoleMems` keeps an omitted option's current value on an existing
row and only applies the ones written.

Behavior:
- New row: ADMIN defaults to false, SET to true, INHERIT to the member's `rolinherit` (unchanged).
- Existing row: each `Some` option is applied; an option that does not change the row is the
  already-granted NOTICE.
- REVOKE specs carry `None` for all three options (they are not read by `revoke_role`).
