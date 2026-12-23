# pgarbor-exec: `EngineServices::backend_role`

The rights to signal a backend are those of the executing role, which only the executor knows (`SECURITY DEFINER`, `SET ROLE`).
The defaulted `backend_role(pid)` names the role that a visible backend logged in as. The executor checks the current
user against it, and `cancel_backend` then only signals.
