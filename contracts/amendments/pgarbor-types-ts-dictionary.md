# pgarbor-types: one text search dictionary implementation

`TypeEnv::ts_dictionary` returns an initialized `tslex::Dictionary` (and can fail, as a template's
init function does) instead of a `tsearch::DictDef` of template OID and option strings, which is
removed. `to_tsvector`, the `tsquery` builders and `ts_headline` thereby run every dictionary
template, including multi-word thesaurus phrases, through the same code as `ts_lexize`.
