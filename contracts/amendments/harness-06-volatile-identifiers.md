# harness-06: mask per-run identifiers in message text, and allow a private oracle

Status: PROPOSED. Affects: harness section 6 (normalizers) and oracle configuration.

## Problem

PostgreSQL itself puts identifiers in error and notice text that differ on every run, so cases
whose subject is that error could never be recorded: the per-case database name, temporary
schema numbers, the pids and transaction ids in a deadlock DETAIL, and the container OID in a
system catalog's duplicate-key DETAIL.

## Change

A second default normalizer, `volatile_identifiers`, replaces only those identifiers, in the
message, detail, hint and context of errors and notices:

- a database name after `database`/`DATABASE`/`table "`, when it is the harness case database
  or `postgres` (the name of PGArbor's embedded database);
- the number in `pg_temp_N` and `pg_toast_temp_N`;
- pids and xids in `Process P waits for L on transaction X; blocked by process Q.`;
- values of the key columns `amopfamily`, `enumtypid`, `mapcfg` and `oprnamespace` of 16384 or
  more in `Key (...)=(...) already exists.`.

Row data, SQLSTATE and the remaining text are compared as before. The selftest mutant
`change_error_message` proves altered text is still reported.

`PGARBOR_ORACLE_CONTAINER` and `PGARBOR_ORACLE_PORT` select a private oracle. Image, settings
and fingerprint are unchanged. Use it to record when others create cluster-wide roles or
databases in the default container.
