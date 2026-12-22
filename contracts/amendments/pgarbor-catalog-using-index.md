# pgarbor-catalog: `ConstraintSpecKind::UsingIndex`

New variant `UsingIndex { index, primary }` for `ALTER TABLE ... ADD {PRIMARY KEY | UNIQUE} USING
INDEX`: the existing index becomes the constraint's backing index instead of a new one being built.
