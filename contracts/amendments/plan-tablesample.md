# TABLESAMPLE scans

- New `ScanSource::Sample { table, sample }`: a base table that may only be read sequentially, so
  index paths never apply. `SeqScan` gains `sample`; EXPLAIN shows it as `Sample Scan`.
- PGArbor has no heap pages. The executor derives each row's `(page, line pointer)` from PostgreSQL's
  insert-only heap layout (tuple size, alignment, `fillfactor`). Seeded samples match PostgreSQL for
  freshly loaded fixed-width rows. They can differ after updates or deletes, for compressed values,
  and when PostgreSQL fills earlier pages' free space with later, narrower rows.
