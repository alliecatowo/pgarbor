# WebAssembly build

`crates/pgarbor-wasm` builds the full engine for `wasm32-unknown-unknown` with an in-memory database
(`MemVfs`, `SyncMode::Off`) behind `exec(sql) -> JSON`. Verified: Node loads it and runs SELECT, CREATE,
INSERT, a duplicate-key error (23505) (`node demo/test-node.mjs`), and headless Chrome renders the demo page
(`demo/web/index.html?run`).

## Build requirements

Run `mise install` and `mise run wasm` from a checkout to install the target, build the engine and run the Node checks. Serve
the demo from localhost or HTTPS so Web Crypto is available. The Node smoke test
requires a Node release with global Web Crypto and exercises role creation.

## Changes that made it compile and run

- For the browser target, `pgarbor-wasm` enables `getrandom` 0.3's `wasm_js` feature
  for the executor's `rand` 0.9 dependency. Native targets keep their platform backend.

- `pgarbor-storage`: `fs2` is a non-wasm dependency; the `os` module (`OsFile`/`OsVfs`) and `Container::create/open`
  (real-FS convenience wrappers) are `cfg(not(wasm32))`. `Container::create_with/open_with` take any `Vfs`.
- `pgarbor-core` `Engine::vfs_of`: default VFS is `MemVfs` on wasm32 (`OsVfs` elsewhere).
- `pgarbor-branches`: `uuid` gets the `js` feature on wasm32 (randomness for v4 ids).
- `pgarbor-types` `scalar/float_ops.rs`: `erf/erfc/tgamma/lgamma` use the pure-Rust `libm` crate on wasm32
  (native builds still link the platform libm). Results may differ from glibc in the last ulp on wasm.
- `pgarbor-common::time`: `Instant`, `SystemTime`, `UNIX_EPOCH` and `process_id()` are re-exports of `std` natively
  and shims over `Date.now()` / `performance.now()` on wasm32 (std's clocks and `process::id` panic there). All
  non-test engine code uses this module.

## File exchange

After initializing a fresh module, call `open_image(bytes: Uint8Array)` before any SQL or status call. It opens an existing file in a private memory filesystem, runs branch verification, connects to main as postgres and returns live branch names. The console stages this work in a new worker with a 30-second deadline. Use trusted disposable files only. With an idle session, `save_image()` returns a Uint8Array of the complete container. Both calls throw on failure. The copy preserves the database UUID, historical pages and roles. Protect it like the source file.

## Limits of the wasm build

- Changes stay in memory until you explicitly save a copy. There is no IndexedDB or OPFS autosave.
- Single thread, no blocking: any code path that would wait on a `Condvar` (lock contention between sessions)
  would panic; one session cannot contend with itself, so the demo does not hit it. `statement_timeout`/lock
  timeouts rely on the shimmed clock only.
- `reflink`/branch file operations (`pgarbor-branches` `reflink.rs`, `libc`) are native-only paths and are not
  used by the in-memory database; branch file export from wasm is untested.
- The release build currently produces about 34 MiB of uncompressed WebAssembly. The build script does not run `wasm-opt`.
- The oracle test corpus is native-only; wasm numerics have not been run against it.
