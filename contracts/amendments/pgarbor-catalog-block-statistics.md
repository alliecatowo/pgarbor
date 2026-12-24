# pgarbor-catalog: page statistics of tables and indexes

Narrows `pgarbor-catalog-07-statistics-fail-closed`: `pg_statio_*_tables`, `pg_statio_*_indexes` and
`pg_stat_get_[xact_]blocks_fetched/hit` now report the pages of the database file that the scans of a
relation asked for, and those of them found in the page cache. They are PGArbor's pages, not PostgreSQL's,
so the numbers differ. TOAST values are stored with their rows and counted with the table. Pages that
writes touch are not attributed to a relation. The `pg_statio_*_sequences` views still fail closed.
