# `function_candidates`: a call pinned to one function

`CatalogEnv::function_candidates(schema, name)` takes a schema name made of `resolve::PINNED_FUNCTION` and an OID
to mean the user function of that OID alone, after the usual USAGE check on its schema. The prefix starts with a
zero byte, which no client can send. The wire's fast path uses it to run the function it was given by OID.
