# The reference is PostgreSQL 18.7

**Change.** The reference server moves from PostgreSQL 18.6 to 18.7 (issue 218). Wherever a file in
`contracts/` names 18.6 as the behavior to match, read 18.7. A sentence about something that was
measured on 18.6 stays as written.

- Pinned image: `docker.io/library/postgres@sha256:ee424c089b6914364967a22e5a14775073126c4ac9e6b4b2e377d48dfea46f4f`,
  `server_version` `18.7 (Debian 18.7-1.pgdg13+5)`, `server_version_num` `180007`.
- PGArbor reports 18.7 in `version()`, `server_version`, `server_version_num`, the startup
  `ParameterStatus`, `pg_settings` and the C interface.
- Recorded cases and the regression and isolation suites (`PGARBOR_PG_SOURCE`) come from 18.7.
- The builtin catalog has one more setting (`composite_type_mismatch`, 400 in all) and one more
  function (`binary_upgrade_set_next_attribute_versions`, oid 4551).

**Behaviors that differ.** PostgreSQL 18.7 closes 52 security holes and lists 200 changes. This is
what a client can see in the main groups; the list is not complete.

| Area | 18.7 |
|---|---|
| `REASSIGN OWNED` | needs `SET ROLE` on the new owner, not only its privileges |
| Column versions | columns of a new table or composite type carry `pg_attver=<WAL position>` in `pg_attribute.attoptions`, which `RESET` leaves in place. PGArbor does not write it |
| `ALTER TYPE` on a row type | refused while stored expressions depend on it; reading an incompatible composite value is an error (`composite_type_mismatch`) |
| Views and row security | `ON CONFLICT DO UPDATE` through a view refuses a hidden row |
| Privileges | `DROP OWNED` warns about policies it may not touch; foreign key casts run as the table owner; no temporary types in security-restricted operations; extensions are refused in temporary schemas |
| Functions and operators | SQL functions refuse pseudo-type `OUT` and `TABLE` arguments; commutator and negator result types must match; no extended statistics on `record` expressions; string builders stop at 1 GB |
| Planner results | fixes for range partition pruning with several key columns or `MINVALUE`/`MAXVALUE`, dropped outer join clauses, whole-row references to unmatched join aliases, `NOT VALID` constraints used as facts, `bpchar_ops` indexes on `text` |

**Recordings with a WAL position.** `cmd-alter-materialized-view.attribute-options-n-distinct` and
`cmd-alter-materialized-view.multi-action-atomic` show `pg_attver`, whose number is another one on
every server and in every run. Their queries replace the digits, and nothing else, so the recording
shows `pg_attver=N` in its place among the other options.

`cmd-create-statistics.planner-row-estimate-dependencies` is recorded from 18.7, but its estimate
comes from a random sample (99 or 100 rows, on 18.6 as well), so a re-record can differ.

Naming a difference here does not mean PGArbor already has the 18.7 behavior: issue 218 and
`docs/PARITY.md` say what is done.
