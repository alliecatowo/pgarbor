+++
title = "Embedding and bindings"
weight = 30
+++

Nothing is on a package registry yet; use the bindings from a clone of the repository. APIs can change
without notice.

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

The engine builds for `wasm32-unknown-unknown` with an in-memory database: no file persistence, one
thread, and a `.wasm` of about 34 MiB. [Try the demo](https://pgarbor-console.vercel.app/?playground=festival), or
build it yourself:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.129 --locked
demo/build.sh
python3 -m http.server -d demo/web 8000
```

Limits are listed in [`docs/WASM.md`](https://github.com/alliecatowo/pgarbor/blob/main/docs/WASM.md).
