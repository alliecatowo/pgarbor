# RFC 003: loading compiled PostgreSQL 18 extensions (ADR-010, issue 136)

Status: proposal. Design only; no code exists. The owner decisions are in section 12.

## 1. Goal and today

Load a library built for PostgreSQL 18, unchanged, and have it behave as on 18.6 (RFC 001 §6.3).
An extension that only installs does not count.

Today `CREATE FUNCTION ... LANGUAGE c` returns 42501 to ordinary users and 0A000 to superusers
(`ddl/function.rs`), and `LOAD` is unsupported. Bundled contrib functions are Rust
(`pgarbor_types::contrib`), and their base-type values are held as canonical text. No built-in
stand-in counts for this goal.

"Unchanged binary" means unchanged for the same operating system and CPU. A Linux `.so` cannot
load on macOS. The files used below are Linux arm64, so milestones 1 and 2 run on Linux (a
container on a Mac).

## 2. What the binaries ask of the server

Measured with `nm -D` over the libraries of the pinned oracle image, the four PL/Python libraries of
the Debian package and a `plsample.so` compiled against the 18.6 headers: undefined symbols that the
`postgres` executable exports.

| Library | Functions | Data symbols |
|---|---|---|
| plsample | 24 | 3 |
| plpython3 | 125 | 12 |
| hstore | 73 | 2 |
| hstore_plpython3 | 7 | 2 |
| union of the four | 186 in total | |
| plpgsql (not needed, we have our own) | 236 | 15 |
| union of all 86 libraries measured | 1080 | 89 |

40 symbols are used by ten or more libraries, 201 by three to nine, 928 by one or two. The first
milestones are cheap in symbols; the long tail is what costs. Symbols are also not the whole
contract: extensions read structs directly (`Form_pg_proc` through `GETSTRUCT`, `FmgrInfo`,
`FunctionCallInfo`, `TriggerData`, `TupleDesc`, `Relation`, varlena headers, `List`, nodes), and
header inline functions and macros touch globals.

pgvector and PostGIS were not available and are not measured.

## 3. Process model (the main decision)

A compiled extension assumes one single-threaded process per session. `CurrentMemoryContext`,
`PG_exception_stack`, its own `static` caches, `fn_extra`, PL/Python's interpreter, `GD` and `SD` are
process globals, and a built binary cannot be made to treat them as thread-local. PGArbor serves all
sessions from threads of one process.

| Option | Verdict |
|---|---|
| A. `dlopen` in the engine process | Reject. Needs one global lock around all extension code (deadlocks with row locks), shares per-session globals between sessions, and a stray write can damage pages about to be committed. |
| B. One host process per session, started at the first use | **Recommended.** PostgreSQL's own model. |
| C. One shared host process | Reject. Same shared globals as A; one crash hits every session. |
| D. WebAssembly or another in-process sandbox | Reject for this goal: needs a rebuilt extension. |
| E. Host built from PostgreSQL's backend source (its mcxt, elog, fmgr, List, varlena) | Much less new code and closer behavior, but ships PostgreSQL code. Owner decision 2. |

With B:

```
session thread (engine)  <-- length-framed messages over a socketpair -->  pgarbor-pg-host
  Load, Call, SetGuc, Invalidate  -->                                        dlopen'd libraries
  <--  SpiExecute, Cursor*, Savepoint*, CatalogRow, Notice, FunctionByOid    memory contexts, fmgr
  Reply / Error  <->
```

- While the session thread waits for a `Call`, it serves the host's requests inside its own
  transaction and snapshot. A request may lead to another `Call` on the same host, which the host
  serves while it waits for the reply. Both sides are therefore one recursive loop.
- The host never opens the `.pga` file. All its reads and writes go through the session, so MVCC,
  constraints, triggers, privileges, savepoints and crash safety stay those of the engine. The file
  descriptor and its lock are close-on-exec.
- Cancel and statement timeout: the engine signals the host, whose handler sets `InterruptPending`
  and `QueryCancelPending`; `CHECK_FOR_INTERRUPTS` then raises as in PostgreSQL. `terminate` kills it.
- The host ends with its session. It keeps state across transactions, including rolled back ones,
  as a backend does.

**What a crash may break.** The host's death ends that session only: the client sees the connection
close, the transaction aborts, nothing uncommitted reaches the file. PostgreSQL instead restarts
every backend (57P02 for the others); we would deliberately differ (decision 3). Isolation is not a
security boundary: the host runs as the server's user and could write the `.pga` directly. As in
PostgreSQL, only superusers create C functions, and libraries are as trusted as the server. Returned
values are checked (lengths, headers, encoding) before they become `Datum`s. A wrong but well-formed
value cannot be detected.

**Cost.** Each call crosses a process boundary. This is unmeasured and is the main risk for
operators called once per row (vector distance, comparisons in sorts). Milestone 0 measures it.
If it is too slow: send argument batches for set-wise evaluation and use a shared-memory ring. Do
not move to option A.

## 4. Loading

Follow `dfmgr.c` and `fmgr.c` exactly, including SQLSTATE, detail and hint. Record each on the oracle.

- Name resolution: `$libdir`, `dynamic_library_path`, the platform suffix, macro and empty-component
  errors. `could not access file "%s": %m`.
- `dlopen(RTLD_NOW | RTLD_GLOBAL)`; `could not load library "%s": %s`. A symbol we lack makes the
  load fail, naming it, with 0A000. Never define empty stubs.
- `Pg_magic_func`: `incompatible library "%s": missing magic block` with its hint; the version,
  magic block and ABI mismatch errors. The values are PG 18, 100 arguments, 32 index keys, names of
  64 bytes, float8 by value, ABI `PostgreSQL`.
- `_PG_init`, once per host.
- `pg_finfo_<name>`: `could not find function information for function "%s"` with its hint;
  `could not find function "%s" in file "%s"` (42883).
- `LOAD`: ordinary users only for `$libdir/plugins/` (42501 otherwise).
- `CREATE FUNCTION ... LANGUAGE c` loads and checks the symbol at creation, then stores `probin` and
  `prosrc` in `pg_proc`. A branch or a copied `.pga` does not carry library files; a missing file fails
  at call time, as after moving a cluster.
- **Hooks fail closed.** After `_PG_init` the host compares every hook variable it exports. A hook set
  that the engine never calls, a background worker registration or a shared memory request makes the
  load fail with 0A000. Loading and then ignoring a hook would be a fake. Exception: a hook may be
  accepted once the engine really calls it (the `plpython3` needs are data symbols, not hooks).

`$libdir` is a new server setting (default: a directory next to the binary). PGArbor ships no
PostgreSQL libraries unless decision 6 says so.

## 5. The host's runtime

**C shim, required.** Rust cannot define C-variadic functions (`errmsg`, `elog`, `psprintf`,
`appendStringInfo`) and must not be crossed by `longjmp`. So a small C layer, compiled by the `cc`
crate (already in `Cargo.lock`), owns:

- every exported variadic function;
- `PG_exception_stack`, `error_context_stack`, `errstart`/`errfinish`/`pg_re_throw`, with the header
  protocol, so that `PG_TRY` inside extensions works;
- the trampoline for calls into extensions (`sigsetjmp` there, turn the error into a status).

Rule: no `longjmp` ever passes a Rust frame. A Rust export returns a status, and its C wrapper jumps
after the Rust frame has returned. Every Rust export catches panics. Errors carry all `ErrorData`
fields, including context lines, across the boundary. `error_context_stack` callbacks run in the host.

**Memory.** `AllocSet` contexts with `palloc`, `pfree`, `repalloc`, reset callbacks and the standard
contexts (`Top`, `CacheMemory`, `Message`, `TopTransaction`, `CurTransaction`, `Portal`, per call).
`MemoryContext` method structs are read by inline code, so follow the header layout.
`ResourceOwner` follows transactions and savepoints.

**fmgr.** `FunctionCallInfo` version 1, `FmgrInfo` with `fn_mcxt` and `fn_extra` kept for the query
(one `FmgrInfo` id per plan node), `DirectFunctionCall*`, `InputFunctionCall`, set-returning calls
(value-per-call and materialize), `context` for triggers and event triggers. Built-in functions
that a library calls by symbol (`textout`) are host functions; calls by OID go to the engine.

**Value layouts.** One converter per direction between `Datum` and the C form, chosen by type OID:
pass by value, varlena (1-byte and 4-byte headers, never TOAST pointers or compression in values
we make; accept both forms from libraries), cstring, fixed length, arrays with null bitmap,
composite `HeapTuple`s with `TupleDesc`, ranges. Numeric, jsonb, timestamps and the other built-ins
need their exact binary layout; test each by round trip against the oracle's `send` output and by
passing through a C identity function. `Node` and `List` layouts are needed only where an API
passes them (`InlineCodeBlock`, `CallContext`, `ReturnSetInfo`, `TriggerData`).

Types of other extensions:

- Type defined by a loaded library: `Datum::Bytea` holding the varlena image, under the type's OID.
  Text and binary input and output call the library. No new `Datum` variant.
- Bundled text-held type (`hstore`) passed to a loaded library: convert with that library's own input
  function, and back with its output function.

**Catalog.** `SearchSysCache*` returns real `HeapTuple`s built by the host from rows the session
sends, with exact `FormData_pg_*` layouts (`pg_proc`, `pg_type` first). Cache until the engine sends
an invalidation, and run `CacheRegisterSyscacheCallback` callbacks then. Invalidations, including
those of rollback, are delivered before the next call.

**SPI and transactions.** `SPI_connect/finish`, execute, prepare, plans, cursors, `SPI_tuptable`,
trigger data registration, atomic and non-atomic `CALL` with commit and rollback.
`BeginInternalSubTransaction` and its release and rollback map to engine savepoints.

**Settings.** `DefineCustom*Variable` registers name, kind, bounds and flags with the session. The
extension reads its C variable directly, so the engine pushes the effective value into the host after
every change: `SET`, `SET LOCAL`, `RESET`, function `SET` clauses, savepoint and transaction
rollback. Check and assign hooks run in the host. Placeholders set before the load are checked then.

**Layout source.** The host is built against the PostgreSQL 18 server headers, per OS and CPU
(`pg_config.h` differs). Decision 1.

## 6. Engine changes

- New crate `pgarbor-ext` (sync, engine side: protocol, process handling) and binary
  `pgarbor-pg-host` (Rust plus the shim; the only new `unsafe`). Add both to ARCHITECTURE §1 by amendment.
- `FuncImpl::External` / `call_external(_set)` dispatch by `prolang` to the host, instead of
  `not_supported_fn`. Today these take a `BuiltinProc`; user routines need their own entry.
- A language with a handler: calls, `DO` (`lanplcallfoid`, inline handler), validators, triggers and
  event triggers go to the handler's OID.
- `CREATE TRANSFORM` already exists in the catalog; the language handler reads `pg_transform`.
- **One catalog change is needed.** A routine stores its body (`prosrc`) but no library name:
  `pg_proc.probin` of bundled functions is derived from the symbol (`contrib::module_of`), which is
  wrong for a user's C function. M0 needs a stored `probin`, by contract amendment, with a feature
  bit and an upgrade path (a binary that does not know the field must refuse the file, not drop it).
  Value images of library types are ordinary bytes and need no format change.

**Ordering and indexes.** Index keys are memcomparable bytes. A C comparison function cannot
produce them. Until designed (milestone 5), `ORDER BY`, merge join and min/max call the comparison
function (`TypeEnv::type_order` is the existing seam), a unique index or primary key over a
library-owned type returns 0A000 unless equal values are guaranteed to have equal bytes, and a
plain index is refused with 0A000. Byte equality must not be assumed for hashing or `DISTINCT`:
call the type's hash and equality functions.

## 7. Index and table access methods (not designed here)

Extension access methods read and write 8 kB pages through the buffer manager and log them with
generic WAL. They could be kept as KV entries `(relation, fork, block) -> page`, which branches
copy on write like other data. The hard part is that page changes are not transactional: they
survive an abort and are visible to other sessions at once, while PGArbor's writes live in a
transaction's overlay until commit. It needs a second, latched write path with its own durability,
which touches the redo log plan of the next-generation design. Write a separate RFC, after that log
is decided. Table access methods: not planned.

## 8. Platforms

- Linux: first. The host exports its symbols (`-rdynamic` or an export list).
- macOS: extensions link with `-bundle_loader postgres`, which should bind symbols to the main
  executable, so the host executable itself must export them. Verify in milestone 0.
- Windows: libraries import from `postgres.exe` by name, so the host must have that name; error
  unwinding with MSVC needs its own trampoline. Last.
- wasm and builds without the host: `CREATE FUNCTION ... LANGUAGE c` and `LOAD` stay 0A000.
- Embedded API and FFI: the embedder ships the host binary and sets its path; without it, 0A000.

## 9. Order of work

Sizes are rough estimates of new lines (Rust and C, without tests); none is measured.

| Step | Content | Size | Done when |
|---|---|---|---|
| M0 | Host process, protocol, shim, magic and finfo checks, int4/text calls, errors, cancel, crash | 4-6k | A small C module of our own works on Linux; kill -9 of the host, a `palloc` error, `PG_TRY`, cancel all behave; call overhead measured; macOS symbol binding answered |
| M1 | plsample | 5-8k | section 10 |
| M2 | PL/Python with hstore transforms | 10-18k | section 11 |
| M3 | Scalar contrib modules as real binaries: types, casts, aggregates, set functions, settings | 10-20k | each module's own `sql/` files match the oracle |
| M4 | SPI-heavy and catalog-reading modules (refint, insert_username, tablefunc, ...) | 8-15k | same |
| M5 | Index access methods (own RFC); then pgvector | unknown | pgvector's tests, unmodified binary |
| M6 | Hooks, workers, shared memory, per named extension; then PostGIS | unknown | per extension |

pgvector without its indexes could pass exact-search tests after M3. It does not meet the issue's
definition until M5.

## 10. Milestone 1: plsample

Case: `cmd-create-language.doc-minimal-sequence-plsample` (quarantined). Its two statements only
prove loading, so also record the module's own `src/test/modules/plsample/sql/plsample.sql` as
cases: they call the handler for functions, triggers and event triggers.

Server symbols, all 27 (`*` = data):

```
AllocSetContextCreateInternal DirectFunctionCall1Coll InputFunctionCall OutputFunctionCall
*PG_exception_stack ReleaseSysCache SPI_connect SPI_finish SPI_getnspname SPI_getrelname
SPI_register_trigger_data SearchSysCache1 SysCacheGetAttr *TopMemoryContext errfinish errmsg
errmsg_internal *error_context_stack errstart errstart_cold fmgr_info_cxt getTypeIOParam
get_func_arg_info palloc0 pg_re_throw pstrdup textout
```

Behind them: `pg_proc` and `pg_type` tuples, `TriggerData` with a `Relation` and tuples,
`CREATE LANGUAGE ... HANDLER` dispatch, and `NOTICE` passing.

Oracle: the harness compiles `plsample.so` for the oracle's architecture from the checksummed 18.6
source in a build container, and mounts it read-only (`-v ...:/usr/lib/postgresql/18/lib/plsample.so:ro`
in `oracle/container.py`), with `plsample.control` and `plsample--1.0.sql` under
`share/postgresql/18/extension/` if `CREATE EXTENSION` is tested. The binary's digest joins the
oracle fingerprint. Never copy files into the running shared container. The arm64 headers are at
hand; CI on x86_64 needs the amd64 package (a new download, decision 5). Removing the quarantine is
a case change for the case owner, followed by `record`.

## 11. Milestone 2: PL/Python and hstore_plpython3u

Case: `cmd-create-transform.plpython-doc-example` (quarantined).

- Libraries: `plpython3.so`, `hstore_plpython3.so` (present in the download), `hstore.so` (oracle
  image). `hstore_plpython3` looks up `hstoreUpgrade`, `hstorePairs` and others in `hstore.so`, and
  `PLyObject_AsString`, `PLyUnicode_FromStringAndSize` in `plpython3`, with `load_external_function`.
- `plpython3.so` needs `libpython3.13.so.1.0`, which is **not downloaded** (decision 4).
- Surface: the 125 + 12 symbols of section 2, mostly SPI (21 `SPI_*`), tuples and type I/O; cursors,
  subtransactions, set-returning functions, triggers, `DO`, `CALL` with transaction control,
  error fields and traceback context, `GD`/`SD`.
- Prepared database. The documented `CREATE TRANSFORM` needs `hstore`, `plpython3u` and two functions
  `hstore_to_plpython(internal)` and `plpython_to_hstore(internal)` in
  `'$libdir/hstore_plpython3'`, and no existing transform (so not the `hstore_plpython3u` extension).
  The case has no setup. Add them as the case's `setup` (preferred: visible in the case, needs the
  files in the oracle), or clone a named template database. Either is a reviewed harness or case change.
- Also record the module's own `sql/` and `plpython`'s regression files as cases.

## 12. Decisions for the owner

1. **Headers.** Build against an installed `postgresql-server-dev-18` behind a cargo feature
   (recommended), or vendor the headers with their license. Struct layouts come from them.
2. **PostgreSQL code in the host.** Write memory contexts, elog, List, StringInfo and the rest
   ourselves (matches the "original Rust only" rule), or compile PostgreSQL's own sources into the
   host, which is far less work and more faithful for the 1080-symbol tail. Recommended: decide
   after M1, but decide before M2.
3. **Crash.** End only the crashing session (recommended), or end all sessions as PostgreSQL does.
4. **libpython3.13.** Approve the download for M2.
5. **amd64 server-dev package** for CI and x86_64 releases.
6. **Distribution.** Ship no libraries (recommended at first), or bundle contrib binaries. And whether
   real binaries replace the Rust contrib implementations once they pass (recommended: keep Rust; wasm
   needs it).
7. **Default.** Recommended: on by default, superuser only, as in PostgreSQL, with a setting to turn
   it off. It is a new way to run native code with the server's rights.
8. **Scope.** Recommended out: PostgreSQL data files, `pg_upgrade`, physical replication.
9. **Cases.** Who lifts the two quarantines and approves the oracle mount.

## 13. Risks

| Risk | Response |
|---|---|
| Per-call overhead makes operators too slow | Measure in M0; batching and shared memory |
| Silent layout error returns wrong data | Headers as the layout source; identity and round-trip tests per type; assertion build of the host |
| Extension relies on behavior behind a symbol (locks, caches, `CommandCounterIncrement`) | An extension counts only when its own tests match the oracle |
| The symbol tail | Count per extension before promising it; decision 2 |
| Access methods collide with the transaction model | Own RFC before any code |
| Many sessions, many host processes | Start lazily; only sessions that use a library pay |
