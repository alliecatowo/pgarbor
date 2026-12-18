# Transaction restrictions for maintenance commands

SQL-01 removes CONCURRENTLY from DROP INDEX because the upstream AST cannot
represent it. Add RawStatement::drops_index_concurrently to recover this fact
only for parsed index drops. Use the same token predicate as the parser so
comments, casing and quoted identifiers have consistent behavior. This keeps
the layout of RawStatement and its bound representation unchanged.

The session uses its existing transaction guard before resolving an index.
This preserves the failed-transaction error path and rejects the concurrent
form in explicit and implicit blocks. For CLUSTER an empty target list means
the database-wide form. Named table handling is unchanged.

The change concerns transaction eligibility only. It does not add a concurrent
index removal algorithm or implement partitioned-table CLUSTER semantics.
