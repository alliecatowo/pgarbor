# pgarbor-catalog: renames rewrite rule and routine body texts

* `ExprRewriter` gains `rewrite_routine_body`, `rewrite_policy_condition` and `rewrite_rule`. All receive the catalog before the
  change (to bind the stored text) and after it (to print it again).
* `CatalogTxn::rename_schema` takes a `&dyn ExprRewriter`, like the other renames.
* The deparser takes relation and column names from its catalog by OID, not from the bound statement.
