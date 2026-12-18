# Inventory of dynamic unsupported-feature descriptions (proposed)

Status: proposed. Issue #57 extends the FAC-03 stub-marker inventory
(Architecture §0.1). It builds on [marker ownership](0052-marker-ownership.md),
which noted that the literal scanner could not count formatted messages.

## Change

A Rust call `PgError::unimplemented("<LEASE-ID>", <what>)` counts as a marker
when the lease ID is a string literal that matches the existing lease pattern.
Before this change, `<what>` also had to be a string literal. Now it can be any
expression, for example `format!(..)`, a variable, a field or a method call.

* A literal `<what>` is extracted the same way as before, including escape
  handling.
* A non-literal `<what>` is recorded as the fixed placeholder `"<dynamic>"`.
  The scanner never copies the expression, format string or arguments into
  the inventory. Only the lease ID, file and line are recorded. Raw and byte
  strings (`r"…"`, `r#"…"#`, `b"…"`) are also treated as dynamic.
* If the lease ID is not a literal, or does not match
  `[A-Z][A-Z0-9]{1,9}-\d{2,3}`, the call is not counted. A missing second
  argument is not counted either.
* The line number is still the line of `PgError::unimplemented`, even when
  the arguments span several lines or contain nested calls.
* These rules are unchanged: comments are not excluded, and `#[cfg(test)]`
  modules are excluded, including modules nested in production modules. Python
  markers, forbidden placeholders, scanned trees, skipped directories and the
  document format `pgarbor-inventory/1` also stay the same.

## Compatibility

`total`, `by_lease`, `by_crate` and `by_file` increase by the number of
dynamic call sites. Every marker that existed before keeps its file, line,
lease and text. `delta` identifies markers by (file, lease, what), so dynamic
markers with the same file and lease are counted per occurrence without being
told apart. Compare historical inventories by file and literal feature text.
Treat the jump in `total` at this change as a re-baseline, not as new stubs.

Lease validation (`marker_lease_mismatch`, `unleased_stub_file`) now also
checks dynamic call sites against file ownership.

Examples in doc comments that use a literal lease ID count as markers under the
existing comment policy. This includes `..` written as an elided argument.

No SQL behavior, SQLSTATE, message, DETAIL, oracle expectation, lease, task or
policy changes.

## Verification

Run `harness/tests/test_fac_03.py`. It covers format and variable arguments,
nested and multiline calls, nested `cfg(test)` scopes, invalid lease IDs,
comments, no leaking of dynamic values and per-occurrence delta. Then run the
lease catalog working-tree check and compare the literal markers before and
after by file, line and feature text. They should be identical.
