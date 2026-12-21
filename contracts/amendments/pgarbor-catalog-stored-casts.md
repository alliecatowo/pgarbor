# pgarbor-catalog: stored expressions remember their casts

`StoredExpr` gains `casts: Vec<StoredCast>` (`#[serde(default)]`, so existing files read as "none").

PostgreSQL stores an expression tree, in which a cast is already the call of its function. `DROP CAST`
therefore leaves defaults, checks and views working; they depend on the function, not on the `pg_cast`
row. PGArbor stores canonical text and binds it again, which would look the dropped cast up and fail.

Each stored expression now records the user casts it was bound with. `CatalogEnv::enter_stored_casts`
puts them in scope while the text is bound, and `user_cast` consults that scope first. `depends_on` lists
the cast functions.
