# Row sub-links with a test (`SubLink` / `SubPlanRef` of kind `Row`)

* A row compared with a sub-select is one `SubLink{Row}` whose `test` is the whole comparison; the
  comparison's right sides are `FieldSelect`s of a `SubLink{Row}` over the same sub-query.
* The planner gives the field reads and the comparison one sub-plan. An uncorrelated one leaves the
  comparison as an ordinary expression; a correlated one is a `SubPlanRef{Row}` with that `test`.
* The executor runs a `Row` sub-plan once per evaluation of the test, and once per new row of
  `UPDATE` for `SET (a, b) = (SELECT ..)`.
* Uncorrelated `EXISTS`, scalar, array and row sub-plans run once per execution even when volatile,
  as PostgreSQL's InitPlans do.
