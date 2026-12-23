# pgarbor-core: `BranchHead` is a `KvRead`

`BranchHead` holds a database's own tree and, for a database other than OID 5, the tree of the
shared rows. Reading `head.tree` alone misses roles, memberships and databases, so a catalog read
from the branch head of another database (a statement that takes no transaction snapshot, such as
`SET ROLE` or `SET SESSION AUTHORIZATION`) did not find any of them.

`BranchHead` now implements `KvRead` over both trees, as a transaction snapshot does.
