# TypeEnv::knows_roles

`TypeEnv` gains `knows_roles() -> bool` (default `false`, `true` for `CatalogEnv`). `aclitemin`
raises 42704 `role "x" does not exist` only under an env that can resolve every role.
