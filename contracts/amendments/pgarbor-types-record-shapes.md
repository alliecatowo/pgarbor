# pgarbor-types: anonymous record shapes belong to the session

- `TypeEnv` gains `record_shapes(&self) -> &anon_record::RecordShapes`, with a default that returns
  a process-wide registry for environments that belong to no session.
- A `record` typmod names a descriptor in that registry. Typmods are unique across registries.
- Only grouping and deduplication keys (`keycodec`: GROUP BY, DISTINCT, set operations) read a
  descriptor. Comparison operators, joins and sublinks do not. The planner therefore hashes a shaped
  record group key, and never builds hash or merge keys for a record join or `IN`.
- A value whose width differs from its descriptor has no shape, and is refused as a key (0A000).
- `CatalogEnv::with_record_shapes` / `shared_record_shapes` carry one registry per session, as PG's
  per-backend record typcache does.
