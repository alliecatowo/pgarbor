# triggers-01: catalog, IR and executor surface of triggers

- catalog: `Trigger` carries timing, level, `UPDATE OF` columns, arguments, `WHEN`, transition table
  names, constraint fields, enabled state and parent; `EventTrigger` is new. `CatalogTxn` gains
  create / rename / drop / enable for triggers.
- sql: `BoundStatement::Trigger(TriggerCommand)` replaces `CreateTrigger` / `DropTrigger`;
  `AlterTableCmd::EnableTrigger` is new.
- exec: `AfterEvent::Trigger` carries the row images of an AFTER trigger in the deferred event queue;
  `after::queue_row_events` takes the columns an UPDATE assigns; `dml_update::apply_update` returns
  `None` when a BEFORE trigger skips the row.
- Still 0A000: INSTEAD OF, transition tables, event triggers, statement triggers with MERGE,
  non-volatile AFTER and statement trigger functions.
