# ConstraintSpec carries the CHECK as bound in each descendant

`pgarbor_catalog::ddl::spec::ConstraintSpec` gains `child_checks: Vec<ChildCheck>`, where
`ChildCheck = (Oid, Result<(StoredExpr, Vec<String>), PgError>)`.

PostgreSQL parses a CHECK added with ALTER TABLE again in every inheritor, so a name that is the parent's whole
row may be a column in a child, or nothing at all. The catalog cannot bind text, and the stored text no longer
says how the reference was written, so the binder binds the written expression in each descendant when the
parent's binding reads the whole row. The catalog raises a child's error when its recursion reaches that child.
