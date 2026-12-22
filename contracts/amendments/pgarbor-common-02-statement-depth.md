# common, sql: depth of statements

Scope: `pgarbor-common` (`stack`), `pgarbor-sql` (`nesting`, `Binder::enter`, `SubLink`, `CteBody`),
`pgarbor-exec` (`plfunc::DepthGuard`), every public entry point of `pgarbor`.

PostgreSQL limits nesting by the stack it uses (`max_stack_depth`, 2MB): about 4000 levels of most
expressions, 7000 calls of a recursive SQL function, any number of `AND`/`OR` operands. PGArbor counted
levels with limits that were both lower than PG's (256) and higher than what fits on a thread's stack,
so statements PG accepts ended the process. Stored expressions were read back with a limit of 50.

1. `stack::deep(f)` runs `f` with `STACK_SIZE` bytes of stack: 256MB, or 1GB in builds with debug
   assertions. Public entry points of `Session` and `Database` go through it. New ones that can bind,
   run or drop a statement, or load a catalog, must too. A thread keeps its stack for the next call.
   It gives the stack back after a statement that used more than 1MB, which `check` sees and
   `stack::heavy_use` reports for passes that do not call it (the parser).
2. `stack::check()` returns 54001 when three quarters of that are used. A pass that recurses over a
   statement, plan or routine body and can return an error calls it. The rest is for `Clone` and `Drop`.
3. Everything that parses SQL gets its parser from `nesting::parser` and passes the result to
   `nesting::limit`. Long AND/OR chains come out regrouped, as right operands without parentheses.
   The limits are for a stack from `deep`, and in proportion lower on a smaller one. `parse`,
   `parse_routine_body` and `parse_expr_text` borrow a stack when there is not enough for 50 levels.
4. `Binder::enter(bytes)` and `DepthGuard::enter(bytes)` add up the stack PG would use, with frame
   sizes measured on 18.6, and return 54001 above `stack::PG_STACK_BYTES`.
5. A definition whose text nests too deeply to be parsed again is refused with 54001 when it is created.
   PG stores trees and accepts it (`CREATE VIEW` of more than about 5000 nested `NOT`).
6. `SubLink::subquery` and `CteBody::Query` hold an `Arc`: planning keeps copies at every level.

New dependencies of `pgarbor-common`, none on WebAssembly: `stacker` (size of the current stack) and
`psm` (switching stacks). WebAssembly has one small stack, and keeps lower limits on nesting.
