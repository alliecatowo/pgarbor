# Pretty-printed view definitions

- `pgarbor_sql::deparse::DeparseOptions` gains `wrap_column: usize` (0: one list item per line), and
  `pretty_paren` is now honored by the expression and query printers.
- `pgarbor_sql::rewrite::pretty_viewdef(env, rel, wrap_column)` binds the stored text of a view and prints it
  with `pretty_paren`.
- `pgarbor_catalog::SessionInfo` gains `pretty_viewdef(env, rel, wrap_column)`. The catalog stores only the
  fully parenthesized text and cannot bind it, so the engine supplies this. The default is 0A000.
- `pg_get_viewdef(rel, true)` of a system view still returns the recorded, fully parenthesized text.
