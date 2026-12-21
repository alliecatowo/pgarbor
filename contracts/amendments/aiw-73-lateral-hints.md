# AIW-73 SQL contract amendment for LATERAL hints

The coordinated patch consists of this amendment and `crates/pgarbor-sql/src/binder/{context,from,scope}.rs`.

## Binder state

`Binder::lateral_hint_items` is private to the binder module. It starts empty for each
statement and holds pairs of query-scope and namespace indices while a derived table
is bound. `from.rs` records preceding entries that were available before the
non-LATERAL derived table hid them. After binding, it truncates the list to its
previous length and restores the saved visibility flags on both success and error.
Nested bindings preserve the enclosing binding's entries.

## Visibility and compatibility

When a qualified column or qualified star lookup fails, `scope.rs` uses the
nearest namespace level with a matching relation-visible alias and, where supplied,
schema. The matched entry must be unique at that level, currently hidden, and present
in the recorded list for the binder to emit this hint:

> To reference that table, you must mark this subquery with LATERAL.

The diagnostic stays at SQLSTATE `42P01` with its existing message, detail, and
position. Existing alias hints retain precedence. An unknown relation, mismatched
schema, or entry already hidden by a JOIN restriction does not qualify for the new
hint. The list is used only to explain a failed lookup. Name resolution, the existing
JOIN visibility rules, bound IR, and execution behavior are unchanged by this
diagnostic extension. The state is transient and has no catalog, storage, or wire
format implications beyond the additional diagnostic hint.

## Verification

`lateral_hint_requires_an_eligible_from_reference` covers qualified column and star
references, RIGHT and FULL JOIN restrictions, a missing relation, a wrong schema,
an aliased relation, and an out-of-scope JOIN ON reference. The existing join scope
tests cover direct and nested LATERAL references and an eligible earlier comma item.

Run `bash target/worker-tools/run cargo test --locked --offline -p pgarbor-sql`.
The pinned PostgreSQL 18.6 comparison should check the hint in
`doc-queries-table-expressions.lateral-keyword-required`,
`subselect.derived-table-lateral`, and `cmd-select.lateral-set-returning`, then
compare the unchanged full corpus for gains, losses, and severe outcomes.
