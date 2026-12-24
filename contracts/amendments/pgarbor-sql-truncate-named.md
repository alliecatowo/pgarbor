# Amendment: TRUNCATE names the tables it checks (SQL-38, EXE-37)

`BoundTruncate` (CONTRACT, `pgarbor-sql` ir/stmt.rs) gains `named: Vec<Oid>`: the tables the
statement names, in written order. `tables` keeps its meaning: named tables, each followed by its
inheritance and partition descendants (without ONLY).

The executor checks the TRUNCATE privilege only on `named` tables. Descendants get the lock and
the in-use check, but not the ACL check. PostgreSQL `ExecuteTruncate` does the same: inherited
TRUNCATE "performs access permission checks on the parent table only". Cascade tables added
through foreign keys are still checked (`truncate_check_perms`).
