# pgarbor-catalog: statistics import

`RelationStats` gains `all_frozen` (`pg_class.relallfrozen`), defaulted when absent from stored rows.
Only `pg_restore_relation_stats` sets it; VACUUM does not count frozen pages.
