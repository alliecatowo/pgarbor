# pgarbor-exec: cursors run as their rows are fetched

A cursor whose query writes nothing keeps the suspended plan (`Rest::Query`) and the snapshot of its DECLARE; each
FETCH runs it under the role and settings of that moment. COMMIT and the transaction control of procedures read held
and pinned cursors to their end first. The relations of an open cursor or running query are in use (`in_use`): ALTER,
DROP, TRUNCATE, CLUSTER, REINDEX and REFRESH refuse them with 55006.

`MaintenanceKind::ReindexNotOwner` (pgarbor-sql) names the schema or, without one, the database, and the command.
