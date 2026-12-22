# Plan: `TableRef::select_cols`

`pgarbor_plan::plan::TableRef` carries the attnums the statement reads (the binder's
`AccessNeeded::select_cols`), so that the scan of a built-in catalog can check column privileges
(`pg_subscription.subconninfo` is not readable by PUBLIC).
