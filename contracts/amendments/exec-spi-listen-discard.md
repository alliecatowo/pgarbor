# Amendment: `exec-spi-listen-discard`

- **Status:** Accepted (Wave 59)
- **Crates:** `pgarbor-exec`, `pgarbor`
- **Closes:** `EXE-06` (`LISTEN`, `UNLISTEN`, and `DISCARD` inside SPI / PL/pgSQL)

## Change

Add four default methods to `pgarbor_exec::context::EngineServices` (all defaulting to `Ok(())`, matching `notify`):

```rust
fn listen(&self, _channel: &str) -> Result<()> { Ok(()) }
fn unlisten(&self, _channel: Option<&str>) -> Result<()> { Ok(()) }
fn discard_plans(&self) -> Result<()> { Ok(()) }
fn discard_sequences(&self) -> Result<()> { Ok(()) }
```

In `pgarbor_exec::spi_session::session_statement`:
- `BoundStatement::Discard(kind)` calls `restricted_operation(cx, "DISCARD")?` and matches `kind`:
  - `DiscardKind::All` returns `25001` (`ACTIVE_SQL_TRANSACTION`, `"DISCARD ALL cannot be executed from a function"`), matching PostgreSQL 18.7 `discard.c::DiscardAll` / `PreventInTransactionBlock(false, ...)`.
  - `DiscardKind::Plans` delegates to `cx.se.services.discard_plans()?`.
  - `DiscardKind::Sequences` delegates to `cx.se.services.discard_sequences()?`.
  - `DiscardKind::Temp` calls `crate::temp::discard_temp_objects(cx)?`.
- `BoundStatement::Listen(channel)` calls `restricted_operation(cx, "LISTEN")?` and `cx.se.services.listen(channel)?`.
- `BoundStatement::Unlisten(channel)` calls `restricted_operation(cx, "UNLISTEN")?` and `cx.se.services.unlisten(channel.as_deref())?`.

In `pgarbor`:
- `SessionServices` implements `listen`/`unlisten` via `self.listen.try_borrow_mut()` queuing `ListenOp` (so subtransaction savepoints/rollbacks apply identically to top-level statements).
- `SessionServices::discard_plans` clears `plpgsql`/`plsql_plans`, sets `PreparedStore::plans_discarded`, and calls `pgarbor_exec::plpgsql::hook::forget_statements(pid)`. `Session::with_exec` drains `plans_discarded` into `PreparedStore::drop_plans()`, and `run_exec` clears it when an attempt is abandoned.
- `SessionServices::discard_sequences` resets `self.shared.sequences`.

## Compatibility

Additive default trait methods; existing `EngineServices` implementors require no changes.
