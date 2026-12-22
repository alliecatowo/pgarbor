# Branch operations on an open database: exact sequence state, branch-scoped sessions

## Sequences
Every operation that copies or retires a branch head (fork, named snapshot, reset target, reset
recovery snapshot, export, detach, delete) first stores the value a reader sees, not the
logged-ahead image. Snapshot, reset, delete and fork do so in the same storage write as the
operation, so a refused operation skips nothing. Export and detach commit it just before copying;
a concurrent `nextval` can then make the copy skip values, never repeat one. A read-only engine
does not flush.

`Engine` gains `create_snapshot`, `export_branch` and `detach_branch`; embedders must use these
rather than the `BranchManager` methods. `SequenceStore::flush_branch(entries, w, ctx, id)` publishes
the new roots itself and `forget_entries` replaces `forget_branch`. A transaction that outlives a
forced reset of its branch gets 55000 from `nextval`/`setval` instead of writing to the new head.

## LISTEN/NOTIFY and connection limits
A notification reaches only sessions of the sender's branch and logical database.
`NotifyHub::register(pid, (BranchId, database Oid), waker)` records that scope. Role and database
`CONNECTION LIMIT` count only the sessions of the branch being connected to.
