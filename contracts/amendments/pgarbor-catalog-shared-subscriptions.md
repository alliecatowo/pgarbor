# pgarbor-catalog: subscriptions are shared rows

`pg_subscription` is a shared catalog in PostgreSQL. A subscription stays an `ExtObject`, but is kept under its own
object kind, `ObjKind::Subscription` (key byte `b'u'`), which is one of the shared kinds of
`pgarbor_common::shared_keys`. Every database reads all subscriptions; each names its own by `subdbid`.
`DROP DATABASE` refuses a database that has one, and `DROP OWNED` leaves them.
