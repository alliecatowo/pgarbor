# catalog: `Index::checked_with`

REINDEX CONCURRENTLY has to know which deferred constraint a copy of an index belongs to, or
`SET CONSTRAINTS a IMMEDIATE` also checks the copies of other constraints and reports duplicates they
still permit.

`Index` gets `checked_with: Oid`: in a `_ccnew` copy, the index it was copied from; after the swap, in the
`_ccold` index (and in copies left by earlier commands), the index that has the constraint now. It is 0
everywhere else and is not written then, so catalog rows stay as they were. Rows of older builds read as
0: a copy such a build left behind is never settled by a deferred recheck, which is what PostgreSQL does
with an index no constraint names.
