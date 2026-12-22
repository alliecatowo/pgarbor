# rename_schema takes the expression rewriter

`CatalogTxn::rename_schema(old, new, rewriter)`: stored expressions are text, so those depending on an
object of the schema are re-deparsed with `NameChange::Schema`, as table renames already do.
