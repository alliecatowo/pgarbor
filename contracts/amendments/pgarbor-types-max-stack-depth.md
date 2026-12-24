# Amendment: session `max_stack_depth` in the I/O settings

Status: landed with p20-small-c (json and jsonb regress files).

## Change

- `pgarbor-types::IoConfig` gains `max_stack_depth_kb: u32` (default 2048, the pinned oracle value).
  `pgarbor::guc_derive::io_config` fills it from the session's `max_stack_depth`.
- `pgarbor-types::json::parse`: `parse_jsonb_in` and `parse_json_value_in` take a `stack_kb: u32`
  argument, and the new `validate_json_in(stack_kb, s)` is used by the json input and cast paths.
  The 54001 hint names `stack_kb` instead of a fixed `2048kB`. `validate_json` and `parse_jsonb`
  keep their signatures and use the default, for callers with no session.
- `pgarbor::guc_derive::plan_options` now carries the session's `io_config` in `PlanOptions`
  (it used to take `IoConfig::default()`). Constant folding in `pgarbor-plan::simplify::with_ctx`
  reads `ctx.options.io_config`, so a folded cast sees the session's settings, as PG's
  `eval_const_expressions` does (for example `max_stack_depth` and `DateStyle`).
