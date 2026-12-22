# pgarbor-catalog: `ExtObject::BuiltinNamed`

`ALTER OPERATOR CLASS|FAMILY ... RENAME / OWNER / SET SCHEMA` on a built-in stores its current name,
schema and owner under the built-in OID. Appended last so persisted encodings keep their numbers. The
rest of the object remains the compiled-in row, so index behaviour does not change.
