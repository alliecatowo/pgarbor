# types: composite → record is a relabel

Scope: `pgarbor-types` `cast::lookup::find_cast`.

PG `is_binary_coercible` treats any composite (`typtype = 'c'`) as binary-coercible to `record`
(`targetTypeId == RECORDOID && ISCOMPLEX(sourceTypeId)`), so the cast needs no runtime work.
Before this amendment `find_cast` returned `RecordCoerce` for that direction, and applying it to an
anonymous record target failed with `TYP-53`. Now composite → record returns `CastPathway::Relabel`.
Record → composite is unchanged (`RecordCoerce`).

Effect: `ROW(1,2)::t *= ROW(1,2)::t` (record image operators) resolves and evaluates.
