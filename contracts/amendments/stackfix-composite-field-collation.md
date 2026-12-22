# Amendment: composite fields carry their declared collation

## Change

- `pgarbor-types::context::CompositeField` gains `collation: Oid`, the attribute's `attcollation`
  (0 for none). The catalog fills it; other constructors set 0.
- `record_cmp` / `record_eq`, record hashing and the key encoding of a composite value use each field's
  collation, as PostgreSQL's `record_cmp` does. The collation of the enclosing column or expression
  does not apply to fields.
- Index keys of composite columns with a non-C field collation are now sort keys of that collation.
