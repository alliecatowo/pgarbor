# catalog-citext-key-fold: citext index entries of older builds

citext folds by the database's LC_CTYPE, as PostgreSQL does. Earlier builds folded every letter as `C.UTF-8`
does, so in a database with another LC_CTYPE (`C`, `PG_UNICODE_FAST`, ICU) their entries may be under other
keys than a search now asks for.

`Index` gains `citext_by_ctype` (serde default false), set by CREATE INDEX and by every rebuild (REINDEX).
An index without it, with a citext key column (or array of citext), in a database whose ctype is not that of
`C.UTF-8`, is stale: the planner does not scan it, and writing or probing it is SQLSTATE 55000
`index "x" holds citext keys of an older PGArbor and has to be rebuilt`, HINT `Run REINDEX INDEX x.`
`C.UTF-8` databases, which include every database a release has made, fold as before and are not affected.
