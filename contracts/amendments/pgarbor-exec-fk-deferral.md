# Foreign-key check lifetime and deferral

- `BoundStatement::SetConstraints { constraints: Option<Vec<Oid>>, deferred }` replaces the `Noop`
  for `SET CONSTRAINTS`. The session executes it.
- `StmtState::deferred` (`fk::Deferral`) is lent by the session to each `ExecContext`; the session
  owns it (`fk::DeferredState`) across savepoints and runs it before COMMIT.
- `PlanStream::fetch` runs the end-of-statement checks, not `ModifyTableOp`.
- Still unsupported: deferrable unique, primary-key and exclusion constraints.
