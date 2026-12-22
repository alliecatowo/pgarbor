# pgarbor-types: anonymous record shapes belong to the session

- `TypeEnv` gains `record_shapes(&self) -> &anon_record::RecordShapes`, with a default that returns
  a process-wide registry for environments that belong to no session.
- A `record` typmod names a descriptor in that registry. Typmods are unique across registries.
- `CatalogEnv::with_record_shapes` / `shared_record_shapes` carry one registry per session, as PG's
  per-backend record typcache does.
