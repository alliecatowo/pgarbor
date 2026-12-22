# pgarbor-catalog: NOT NULL ... NOT VALID

`ConstraintSpecKind::NotNull` gains `no_inherit: bool` (table constraint `NOT NULL col NO INHERIT`), and
`ConstraintSpec::not_valid` now applies to NOT NULL as well as CHECK and FOREIGN KEY (PostgreSQL 18).
`validate_constraint` accepts NOT NULL constraints and queues `ValidateNotNull`.
