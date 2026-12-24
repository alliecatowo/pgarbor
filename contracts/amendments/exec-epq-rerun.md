# pgarbor-exec: EpqPolicy runs a join again

`EpqPolicy` (CONTRACT) has a new crate-private field `again`: the `Recheck` of a ModifyTable input plan with joins.
With it UPDATE and DELETE recheck a concurrently changed row instead of raising 40001. No public signature changes.
