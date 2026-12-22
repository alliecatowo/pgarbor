# exec / catalog: relation sizes and configuration reload

* `pg_relation_size`, `pg_table_size`, `pg_indexes_size`, `pg_total_relation_size` and `pg_database_size`
  are implemented by the executor (`pgarbor-exec/src/relsize.rs`), which can read rows. `SizeKind`,
  `SessionInfo::relation_size` and `EngineServices::relation_size` are removed.
* A size is the number of 8 kB pages PostgreSQL would need for the visible rows, not bytes of the PGArbor
  file. Space of deleted rows is never counted, so a size shrinks at the DELETE and not at the next VACUUM.
* `EngineServices::reload_config` is new (`pg_reload_conf()`); it moves `pg_conf_load_time()`.
