# pgarbor-types: geometric values

Supersedes the geometric deferral in `pgarbor-types-03-datum-variants.md`.

- New `Datum::Geo(Box<pgarbor_types::geometry::Geo>)` carries `point`, `line`, `lseg`, `box`, `path`,
  `polygon` and `circle`. The SQL type stays in `TypeId`, as for every other value.
- Row encoding adds tag `0x19` to tuple format version 2: one shape byte, then little-endian float8
  fields (paths and polygons carry a LEB128 point count). Rows without bit or geometric values are
  still written as version 1, so existing files read unchanged. Older builds reject the new tag.
- None of the types has a default btree or hash operator class in PostgreSQL, so they get no
  index-key encoding and no hash.
- Downstream exhaustive matches on `Datum` gain a `Geo` arm.
