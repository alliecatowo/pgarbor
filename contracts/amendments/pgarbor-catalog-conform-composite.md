# pgarbor-catalog: `FollowUp::ConformComposite`

`FollowUp` gains `ConformComposite { table, attnum, type_oid, old_dropped, new_dropped }`.
ALTER TYPE ... DROP ATTRIBUTE works on a composite type with stored rows (PostgreSQL 18.6 allows it),
so it queues this instead of `RequireEmptyTable`. Stored composite values are positional: once an
attribute is dropped, the executor rewrites them to carry every attribute position, with NULL in
dropped ones. ADD ATTRIBUTE queues it too when the type already has a dropped attribute.
