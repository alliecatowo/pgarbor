# catalog: column and type references depend on the declared array type

Scope: `crates/pgarbor-catalog/src/depend.rs` (the dependency graph edge table in its module docs).

Change: a column, function argument or result, domain base, range subtype, cast endpoint, or
operator/aggregate argument whose declared type is an array now records its dependency on the
array type's own pg_type OID (PG `atttypid` and friends). Before, it recorded the element type.

Reason: PG reports `column arr of table t depends on type code_t[]` when `code_t` is dropped
without CASCADE. The array type is already an edge node (Internal, array depends on element), so
its dependents are found by the normal walk. Element types still own their arrays.

Oracle: `tests/cases/cmd-drop-domain/array-and-view-dependents.yaml`.
