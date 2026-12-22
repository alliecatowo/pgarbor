# pgarbor-plan: btree matching of partial, expression-key and array conditions

- `IndexBounds` may constrain expression keys (`IndexKeyRef::column == None`); the executor encodes
  the bound values with the key type and no longer rejects them.
- Partial btree indexes are used when the scan conditions imply the predicate.
- `index::match_index` and `index::find_param_index` take `&mut PlannerState`, needed to bind and
  simplify stored index expressions.
