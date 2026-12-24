# pgarbor-exec: `EpqPolicy::join`

`EpqPolicy` has one more field, `join: Option<Rc<recheck::Recheck>>`. An UPDATE or DELETE whose
target is joined (FROM, USING, a CTE) has no `quals` that describe it. For such a plan the input
node runs again over one row per table, with the latest version of the target row, as `LockRows`
does. The 40001 of an unsupported shape (semi and anti joins, aggregates over the target) stays.
