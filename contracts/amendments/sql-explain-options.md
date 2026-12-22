# pgarbor-sql: ExplainOptions

`ExplainOptions` gains `unbound_param` (first `$n` of an explained statement without GENERIC_PLAN,
checked by the session) and `modified_settings` (filled by the executor for SETTINGS).
`MaintenanceKind` gains `ReindexEmptySchema`. `GucAccess` gains `explain_settings`.
