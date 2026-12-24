# pgarbor-core: session numbers

`SessionShared::number` is PostgreSQL's `ProcNumber`: 0 up to `max_sessions - 1`, handed out first in,
first out, -1 for a prepared transaction's stand-in. `SessionRegistry::by_number` looks a session up
by it. `ActivityRow::number` (core and catalog) carries it. Temporary schemas, `virtualtransaction` and
`pg_stat_get_backend_*` use it instead of the process id.
