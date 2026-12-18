# Ownership of unsupported-feature diagnostics

Issue #52 applies the one-owner rule in Architecture §0 to modules introduced
after the original lease catalog. Each unsupported-feature marker identifies
the owner of the file that emits the error. A later implementation may involve
other components.

| Existing lease | Additional files | Reason |
| --- | --- | --- |
| EXE-06 | plfunc.rs, spi.rs, txn.rs | The [procedural execution amendment](pgarbor-exec-10-plpgsql-and-sql-functions.md) connects these modules to execution of functions and subtransactions. The frozen transaction trait stays unchanged. |
| PLN-17 | build_merge.rs | MERGE shares the [DML planning contract](pgarbor-plan-merge-wco.md). |
| SQL-10 | binder/expr_json.rs | SQL/JSON constructors are expressions. |
| SQL-25 | binder/view_dml.rs | [View rewriting](pgarbor-sql-rewrite-rls-merge.md) determines the DML target. It rejects an unsupported conflict clause before normal ON CONFLICT binding. SQL-27 retains on_conflict.rs. |
| SQL-30 | binder/ddl_partition.rs | The [hierarchy amendment](pgarbor-sql-06-table-hierarchies.md) extends CREATE TABLE. SQL-06 owns parameter typing. |

## Compatibility

This changes the lease suffix in the diagnostic DETAIL field at 28 call sites.
SQLSTATE 0A000, the unsupported feature message, statement position and
execution behavior stay the same. Grouping by lease in new inventory reports
will shift. Keep historical reports intact and compare by file and feature
across this change. No task or lease ID is retired and no dependency edge changes.

The parser emits SQL-01 even for syntax associated with another feature.
Other corrections use the existing constraint, index, function, insert,
update/delete and utility file owners. The same rule applies to formatted
messages that the literal inventory scanner cannot count.

## Verification

Run the harness catalog tests including the working-tree check. Compare the
literal marker inventory before and after by file, line and feature text.
Replay embedded cases against the existing recorded expectations. No oracle
or expected result changes are part of this amendment.
