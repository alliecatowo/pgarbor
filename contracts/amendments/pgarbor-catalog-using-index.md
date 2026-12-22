# pgarbor-catalog: USING INDEX constraints

`ConstraintSpecKind` gains `UsingIndex { primary, index }` for
`ALTER TABLE ... ADD {PRIMARY KEY | UNIQUE} USING INDEX`: the existing unique index is adopted
(and renamed to the constraint name) instead of building a new one.
