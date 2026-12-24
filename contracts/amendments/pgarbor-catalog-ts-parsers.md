# pgarbor-catalog: user text search parsers and templates

- `ExtObject::TsParser` / `ExtObject::TsTemplate` (appended variants) and `ObjClass::TsParser` / `TsTemplate`.
- `ExtDdl::CreateTsSupport` / `AlterTsSupport`; `DropTsParsers` gains `cascade`.
- Only the built-in support functions can back one; other functions are `CAT-EXT-TS` unimplemented.
- `ConfigDef::headline` (pgarbor-types): whether the parser can make headlines.
- `catalog_data::estimators` (generated): built-in `oprrest`, `oprjoin`, `aggsortop`.
