# CALL outputs in the bound IR

- `BoundCall` gains `outputs: Vec<BoundExpr>`: the supplied argument for each OUT / INOUT
  parameter, in declared order, before coercion. `args` is unchanged (OUT positions stay typed
  NULL placeholders).
- PL/pgSQL uses `outputs` to find the variable behind each OUT / INOUT argument, instead of
  splitting the CALL text. A non-variable argument raises 42601
  "procedure parameter \"x\" is an output parameter but corresponding argument is not writable".
  Plain SQL CALL does not check this.
