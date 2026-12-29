+++
title = "Embedding and bindings"
weight = 30
+++

Run SQL inside your application with a local database file or an in-memory WebAssembly instance. For a hosted project, use the [Cloud SQL clients](/docs/cloud-sdks/) instead. These APIs are pre-alpha. Use disposable data and review the [license](https://github.com/alliecatowo/pgarbor/blob/main/LICENSING.md).

## Install from GitHub Packages

The native Node.js package targets Linux x64. The WebAssembly package runs in Node.js or a browser. Use [release downloads](/install/) for the macOS ARM64 native library or if your account lacks GitHub Packages access.

1. Follow [GitHub’s npm authentication guide](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-npm-registry) with an account that can read the packages. For local installs, use a classic personal access token with `read:packages` as the password when prompted. Keep credentials out of your project files.
2. In a project directory, configure the scope and sign in.

```sh
mise exec -- npm config set @alliecatowo:registry https://npm.pkg.github.com --location=project
mise exec -- npm login --scope=@alliecatowo --registry=https://npm.pkg.github.com --auth-type=legacy
```

3. Install the package for your runtime below. Keep `PGARBOR_LIB` unset to use the bundled native library. Mixing an older shared library with newer JavaScript bindings can cause missing function errors.

## Rust

```toml
[dependencies]
pgarbor = { git = "https://github.com/alliecatowo/pgarbor" }
```

```rust
use pgarbor::{Database, OpenOptions, SessionOptions};

fn main() -> pgarbor::Result<()> {
    let db = Database::open_or_create("dev.pga", OpenOptions::default())?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE TABLE t(id int PRIMARY KEY, name text); INSERT INTO t VALUES (1, 'ada')")?;
    db.create_branch("feature", "main")?;
    let mut f = db.session("feature", SessionOptions::default())?;
    f.simple_query("INSERT INTO t VALUES (2, 'grace')")?;
    for row in s.simple_query("SELECT * FROM t")?[0].result.rows() {
        println!("{row:?}"); // [Int4(1), Text("ada")]
    }
    Ok(())
}
```

`Database::in_memory()` gives a throw-away database.

## C ABI

The header is [`include/pgarbor.h`](https://github.com/alliecatowo/pgarbor/blob/main/include/pgarbor.h).
Handles are bound to the thread that created them.

```sh
cargo build -p pgarbor-ffi    # target/debug/libpgarbor_ffi.{so,dylib,a}
cargo test -p pgarbor-ffi     # compiles and runs a C smoke test
```

```c
uint64_t db, s; PgaResult *r;
pga_open("dev.pga", PGA_OPEN_CREATE, &db);
pga_session_open(db, NULL, NULL, NULL, &s);
if (pga_exec(s, "SELECT 1", &r) == 0) { puts(pga_result_value(r, 0, 0, 0)); pga_result_free(r); }
else fprintf(stderr, "%s %s\n", pga_errcode(), pga_errmsg());
```

## Python

A `ctypes` wrapper over the C ABI in `bindings/python`. Build `pgarbor-ffi` first; set `PGARBOR_LIB`
if the library is not under `target/`.

```python
import pgarbor

conn = pgarbor.connect("dev.pga")
conn.execute("CREATE TABLE t(id int PRIMARY KEY)")
conn.create_branch("feature", "main")
try:
    conn.execute("INSERT INTO t VALUES (1),(1)")
except pgarbor.Error as e:
    print(e.sqlstate)  # 23505
```

## Node

On Linux x64 with Node.js 24, install the pinned package and run a query.

```sh
mise exec -- npm install --save-exact @alliecatowo/pgarbor@0.1.0-pre-alpha.5
```

```js
const pg = require('@alliecatowo/pgarbor');
const db = pg.connect('orchard.pga');
try {
  console.log(db.exec('SELECT 6 * 7 AS answer').rows); // [['42']]
} finally {
  db.close();
}
```

### Build from source

A [koffi](https://koffi.dev) wrapper in `bindings/node`. Build `pgarbor-ffi`, then run `npm install`
in that directory.

```js
const pgarbor = require('./bindings/node');
const c = pgarbor.connect('dev.pga');
console.log(c.exec('SELECT 1 AS one').rows); // [ [ '1' ] ]
c.createBranch('feature');
c.close();
```

## WebAssembly

Install the package and run this example in a Node.js 24 ES module (`.mjs`).

```sh
mise exec -- npm install --save-exact @alliecatowo/pgarbor-wasm@0.1.0-pre-alpha.5
```

```js
import { readFileSync } from 'node:fs';
import init, { exec_params } from '@alliecatowo/pgarbor-wasm';

const wasm = import.meta.resolve('@alliecatowo/pgarbor-wasm/pgarbor_wasm_bg.wasm');
await init({ module_or_path: readFileSync(new URL(wasm)) });
const result = JSON.parse(exec_params('SELECT $1::int * 7', ['6']));
console.log(result.results[0].rows); // [['42']]
```

### Build WebAssembly from source

The engine builds for `wasm32-unknown-unknown` with an in-memory database: no file persistence, one
thread, and a `.wasm` of about 34 MiB. [Try the demo](/demo/), or
build it yourself:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.129 --locked
demo/build.sh
python3 -m http.server -d demo/web 8000
```

Limits are listed in [`docs/WASM.md`](https://github.com/alliecatowo/pgarbor/blob/main/docs/WASM.md).
