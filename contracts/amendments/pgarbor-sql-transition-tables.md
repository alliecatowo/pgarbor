# pgarbor-sql-transition-tables: transition tables of AFTER triggers

- sql: `RangeKind::Transition { name, table: TransitionTable }` is a FROM item that names a transition
  table (PG `RTE_NAMEDTUPLESTORE`); `TransitionTable` carries the rows. `PlVarHook::transition_table`
  (default: none) supplies them, so only the trigger function's own statements see the names.
- plan: `ScanSource::Transition` and `NodeKind::TransitionScan` ("Named Tuplestore Scan").
- exec: `StmtState::changes` records what the running query changed per target table and event, in the
  layout of the table the statement names. `AfterEvent::Trigger::tables` points at that entry. The first
  trigger that reads an entry closes it (PG `AfterTriggersTableData`).
- A referential action that writes fires the statement triggers of the table that declares the key.
