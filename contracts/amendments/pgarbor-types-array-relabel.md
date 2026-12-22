# pgarbor-types: `CastStep::Relabel` on arrays

A `Relabel` step whose target is an array type sets the element type of the array value to the target's
element type (PostgreSQL `ExecEvalArrayCoerce`). Array comparison and concatenation check the element
type that values carry, so `text[]::varchar[]` must change it.
