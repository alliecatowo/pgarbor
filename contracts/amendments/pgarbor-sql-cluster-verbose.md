# pgarbor-sql: CLUSTER VERBOSE

`MaintenanceKind::Cluster` carries `verbose: bool`, and `ExtraStatement::Cluster` does too, so that
`CLUSTER VERBOSE` reports PostgreSQL's INFO lines instead of being unsupported. The doc comment of
`MaintenanceKind` ("without doing physical work") no longer covers `Cluster`: it reorders the rows.
