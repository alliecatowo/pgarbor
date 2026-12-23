# pgarbor-sql: SQL/JSON constructors keep their identity in the IR

- `JsonCtorKind`: `UniqueKeys`, `Decode`, `ArrayQuery` are gone; `Parse`, `Scalar`, `Serialize`,
  `Format`, `Output` are new (`Encode` is now only the `RETURNING bytea` conversion).
- `Aggref` and `WindowFunc` gain `json: Option<JsonAgg>`, set for `JSON_ARRAYAGG` and
  `JSON_OBJECTAGG`, so that they deparse as written.
- `SubLinkKind::JsonArray` is gone: `JSON_ARRAY(query)` is a `JSON_ARRAYAGG` sub-query, as in
  PostgreSQL's `transformJsonArrayQueryConstructor`.
