# pgarbor-sql: routine statements

- `CREATE FUNCTION | PROCEDURE` and `ALTER FUNCTION | PROCEDURE | ROUTINE` are parsed into
  `ExtraStatement::CreateRoutine` / `AlterRoutine` instead of the `sqlparser` AST.
- `BoundCreateFunction.config` and `AlterAction::FunctionAttrs.config` carry `SET` / `RESET` clauses in
  written order (`ConfigChange`); `AlterAction::FunctionExtension` is new.
- `BoundOnConflict.spec` (`ArbiterSpec`) keeps the arbiter as written so a stored body can print it.
- `parse_routine_body` reads a stored SQL-standard body; parameter `n` is stored as `$n` / `$0n`.
- `PlVarHook::param_count` and `storing_definition` are new, both with defaults.
