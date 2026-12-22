# Cross-branch table identity

The shaped `pgarbor_table_at` call carries the qualified target relation and its OID/namespace as well as its column shape. A changed target identity or shape is refused during execution. Both planning catalog lookup and the internal attachment inherit the caller's database identity; the supported database scope is otherwise unchanged.
