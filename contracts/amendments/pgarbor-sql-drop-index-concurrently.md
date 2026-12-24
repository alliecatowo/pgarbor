# pgarbor-sql: `BoundDrop::concurrently`

`DROP INDEX CONCURRENTLY` was bound as a plain drop. `BoundDrop` now carries `concurrently`, set by
the session (the keyword is removed from the tokens before parsing), and the executor drops the index
over several transactions, waiting for the table's lockers between them as PostgreSQL does.
