# plan / exec: triggers in EXPLAIN ANALYZE

* `ActualStats::triggers` (`TriggerReport`) is new: every trigger the statement called with its calls and time, in the
  order PostgreSQL lists them. The text format prints a line for each after `Planning Time`; the other formats fill the
  `Triggers` group, which a data-modifying statement now always has.
* The executor counts per query (`StmtState::trigger_stats`, owned by the `PlanStream`): what a function or the action
  of a foreign key runs is a query of its own, except the row events the action queues.
* `AfterEvent::FkCheck` has `update`. An INSERT queues the check for a NULL key as well, as PostgreSQL does.
