# pgarbor-catalog: `ObjClass::DefaultAcl`

`ObjClass` gains `DefaultAcl` (class `pg_default_acl`, 826), appended last so persisted encodings keep
their values. `pg_describe_object`, `pg_identify_object` and `pg_identify_object_as_address` accept it.
