# plan / exec: WITH queries that read outer columns

A WITH query that is not inlined was planned once for the statement, so its body could not read a column of
the queries around its WITH list (XX000 `variable not found in subplan target list`).

* The outer columns of such a body are its parameters: `OuterRef{levels_up: 0, index}` in `CteDef::body`.
* `PlanNode::starts` is new. The root node of the query that owns the WITH list has a `CteStart {cte_id, args,
  reads}` for each member that has parameters or reads a member that has. `LogicalNode::Starts` carries them there.
* The executor evaluates `args` when that node starts and runs the body again if one of its parameters has been
  set since, even to the same value, or if a WITH query in `reads` has started again (PG `chgParam`). Otherwise the
  rows are kept, as `ExecReScanCteScan` does.
* `SubPlanDef::reads` names the started WITH queries an uncorrelated sub-plan reads. Its cached result is dropped
  when one of them has started again.
* A WITH RECURSIVE list is bound in the order of PG's `TopologicalSort`: each member after those it reads.
