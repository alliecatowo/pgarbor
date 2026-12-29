# Amendment: `exec-guc-session-auth`

- **Status:** Accepted (Wave 60)
- **Crates:** `pgarbor-exec`, `pgarbor`
- **Closes:** `EXE-06` (`SET [LOCAL] SESSION AUTHORIZATION`, `RESET SESSION AUTHORIZATION`, and `set_config('session_authorization', ...)` inside SPI / PL/pgSQL)

## Change

Add a default method to `pgarbor_exec::context::GucAccess` (mirroring `set_role`):

```rust
fn set_session_authorization(
    &self,
    _name: &str,
    _session_oid: Oid,
    _role: &str,
    _role_oid: Oid,
    _is_superuser: bool,
    _is_local: bool,
) -> Result<()> {
    Err(PgError::internal("session_authorization can only be set in a session"))
}
```

In `pgarbor_exec::spi_session`:
- `set_session_authorization` checks `reject_restricted_identity_change`, verifies the authenticated login user (`connection_value("session_authorization_oid")`) is either superuser or switching to itself (`42501` otherwise, `22023` for unknown role), and resets `role` to `none` (`role_oid = 0`).
- `reset_session_authorization` checks `reject_restricted_identity_change` and restores the authenticated login `session_authorization` and connection `role`/`role_oid`.
- `switch_session_authorization` updates the transactional GUC stack via `GucAccess::set_session_authorization`, updates `cx.se.env` (`with_session` + `with_current_user`), syncs masking role, and clears cached tables.

In `pgarbor`:
- `GucTable` implements `set_session_authorization` by pushing `session_authorization`, `session_authorization_oid`, `role`, `role_oid`, and `is_superuser` onto the transactional GUC stack under the requested scope.
- `Session::adopt_role_change` tracks both `session_user_oid` and `user_oid` so `SESSION AUTHORIZATION` changes made inside SPI persist onto the session state after the statement finishes.

In `pgarbor_exec::spi`:
- `BoundStatement::SetSessionAuthorization { .. }` is excluded from marking `cx.stmt.snapshot_unused = false` alongside `Set`, `SetRole`, `Show`, `Reset`, and `Transaction`.

## Compatibility

Additive default trait method; existing `GucAccess` implementors require no changes.
