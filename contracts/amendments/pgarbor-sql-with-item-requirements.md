# pgarbor-sql: what a WITH item carries

- `BoundCte::requires`: when a rule's action takes the place of a data-modifying WITH query, what the statement as
  written needs on its target. The planner adds it to `Plan::unscanned`.
- `CteFrame::scope`: the query that owns the WITH clause, to refuse an outer-level aggregate over an item of a
  level below it. `Binder::cte_uses` records the references.
