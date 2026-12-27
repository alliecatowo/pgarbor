# Native libraries for `LANGUAGE C`

PGArbor has no loadable code. `pgarbor_catalog::native` is a registry of libraries linked into the
program: a name, and a table from symbol to a Rust function over the engine's values
(`pgarbor_exec::native::NativeFunction`: arguments with NULLs and types, or a trigger's event and
rows). `CREATE FUNCTION ... LANGUAGE C` and `LOAD` look the file and symbol up there, with
PostgreSQL's errors for an unknown one. `pg_proc.probin` of such a function is stored in the new
`Function::probin` field (absent in files written before, and for extension members).

The only library is `crates/pgarbor-regress`, PostgreSQL's `src/test/regress/regress.c` written in
Rust for its regression files. It is compiled in only with the cargo feature `regress-library`,
which is off by default: the normal program registers nothing and answers 0A000 SQL-37 as before.
The Rust version is a stand-in for tests, not support for C. Loading real C extensions would attach
to the same registry later (issue 136).

`pgarbor-regress` sits above `pgarbor-exec` and below `pgarbor` in the dependency order.

A library may also register a user base type's input and output functions
(`pgarbor_types::native_io`): the type's values are held as those of a builtin type of the same
length, and `CREATE TYPE` accepts that pair. `typmod_in`/`typmod_out` are accepted for numeric's two
functions, stored in `BaseTypeDef` (absent when 0), and read through `TypeEnv::typmod_like`.
