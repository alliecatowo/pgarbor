# plan: `PlanOptions::enable_self_join_elimination`

`PlanOptions` gains `enable_self_join_elimination` (default on), filled from the GUC of the same name by the session
and SPI paths, so that the planner can leave out self-joins on a unique key as PostgreSQL 18 does.
