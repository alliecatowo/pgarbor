# pgarbor-types: xid and cid are not orderable

`pgarbor_types::compare::is_orderable` (CONTRACT) answered `true` for `xid` and `cid`, which are
compared as unsigned integers. PostgreSQL 18 gives them equality and hashing only: no default btree
operator class exists for them. The function now answers `false` for these two types, as it does for
json. Callers that choose a merge or sort strategy, or that reject a statistics key, follow PG:
`CREATE STATISTICS ... ON xid_column` fails with `column "w" cannot be used in statistics because its
type xid has no default btree operator class`.
