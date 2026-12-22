# Atomic sequence reconciliation during branch apply

This amends the apply procedure in `pgarbor-branches-apply.md` and the commit/sequence protocol in
ARCHITECTURE §7. `Txn::commit_with_sequence_merges` reconciles branch sequence state changes and
publishes them in the same storage commit as the transaction's row overlay. SQL `setval` and
`nextval` retain their ordinary nontransactional semantics.

Before attempting durability, the transaction locks the affected sequence keys. It then holds the
sequence store mutex while resolving the current visible sequence states against the branch's fork
and head values. A cycling sequence advanced on both sides causes a serialization failure. For a
noncycling sequence advanced on both sides, the value further along the increment is retained.
Staged changes use the ordinary sequence state encoding in the row transaction's overlay. The cache
mutex is acquired before the container writer and held through successful durability and removal of
affected cache entries. Failed checks or failed durability publish neither row nor sequence changes.

The branch apply API checks deferred constraints before either a dry run succeeds or a commit is
attempted. Sequence changes are reconciled again at commit using the latest visible states.

`Txn::detach_sequences` makes later `nextval` and `setval` calls of that transaction work on private
sequence states that are never written. Branch apply calls it before replaying rows, so defaults
evaluated by the replay cannot move the parent's sequences.
