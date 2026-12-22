# sql: `COLLATE` and operator class on ON CONFLICT inference elements

`ArbiterSpec::Inferred` gains `quals: Vec<InferenceQual>` (element index, operator class OID,
collation OID; 0 = not written). Arbiter index matching (PG `infer_collation_opclass_match`), view
rewriting and deparse read it.
