# pgarbor-catalog: rename_schema takes an ExprRewriter

Stored expression and view text prints schema qualifiers, so `ALTER SCHEMA ... RENAME TO` rewrites
the dependents of the schema's relations.
