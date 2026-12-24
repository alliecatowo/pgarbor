# pgarbor-catalog: page statistics of tables and indexes

Narrows `pgarbor-catalog-07-statistics-fail-closed`: `pg_statio_*_tables`, `pg_statio_*_indexes` and
`pg_stat_get_[xact_]blocks_fetched/hit` now report the pages of the database file that the scans of a
relation asked for, and those of them found in the page cache. They are PGArbor's pages, not PostgreSQL's,
so the numbers differ. TOAST values are stored with their rows and counted with the table. Pages that
writes touch are not attributed to a relation. The `pg_statio_*_sequences` views still fail closed.

`Shared Dirtied Blocks` and `Local Dirtied Blocks` of EXPLAIN stay 0. A statement changes no page: INSERT,
UPDATE and DELETE write rows into the transaction's overlay in memory (ARCHITECTURE §7), and the pages are
built copy-on-write by the commit, after every node has finished. A count taken per row would be a guess at
which pages the commit will make, and a commit makes new pages rather than dirtying the ones a scan read.
