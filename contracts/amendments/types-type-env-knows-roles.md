# types: TypeEnv::knows_roles

`TypeEnv` gains `knows_roles` (default false; the catalog answers true) so that `aclitem` input can
raise 42704 for a role that does not exist, as PostgreSQL does.
