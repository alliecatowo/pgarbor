# 0060 · Bound parameters for WebAssembly

API-15 adds `ffi::exec_params_json(session, sql, params)`. It serializes the
single result of the same Parse, Bind, Execute and Sync cycle as
`exec_params` in the existing `exec_json` array format. Errors stay typed.
This adds no SQL semantics to the FFI layer.

The WASM export `exec_params(sql, params)` accepts JavaScript strings and
nulls in positional order. Invalid element types fail before execution.
Passing an empty array still selects the single-statement protocol.
Existing `exec` callers retain simple-query batch semantics.

Verification covers native JSON serialization, text, SQL NULL, repeated
placeholders, errors followed by reuse, and writes to isolated file images.
