# pgarbor-plan: partitionwise aggregate Append

- `AppendNode` has `partitionwise` (planner scratch): its children aggregate one partition each. The parallel pass
  gathers nothing below such an aggregate when it cannot be split into partial and final steps.
