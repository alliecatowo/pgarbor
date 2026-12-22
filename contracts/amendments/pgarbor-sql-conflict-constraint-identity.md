# Named ON CONFLICT constraint identity

`ArbiterSpec::Constraint` retains both the source name and the resolved constraint OID. Stored SQL collects a dependency on this constraint as named by the statement, independent of the implementation index chosen by the executor. The deparser preserves the `excluded` pseudo-relation's fixed qualifier.
