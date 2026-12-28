+++
title = "Cloud SQL SDKs"
weight = 19
+++

Query a hosted branch from Node.js, Python, Go or Rust. These clients use [Cloud SQL over HTTPS](/docs/platform/#connect-an-app). They work without a local PGArbor engine. To embed a database file in your app, see [Embedding](/docs/embedding/).

## Get a token

For a staging backend, [issue a preview token](/docs/platform/#connect-a-preview-app) instead. All four clients use the same configuration. A preview token targets one copy and expires with it.

1. Create a disposable project in the [console](/console). An empty database works for every example below.
2. In **Projects → Connect an app**, leave **Allow saves** unchecked and confirm your password. Copy the token once.
3. Set `PGARBOR_SQL_TOKEN` in your server's secret store. For a local Bash session, use the hidden prompt below. Keep this token out of client bundles and logs. It covers **every branch and future save** for 24 hours.

```bash
read -rs -p 'SQL token: ' PGARBOR_SQL_TOKEN && echo
export PGARBOR_SQL_TOKEN
```

## Install from GitHub

Download the [Cloud SDK prerelease](https://github.com/alliecatowo/pgarbor/releases/tag/cloud-v0.1.0-alpha.1) into your app directory and verify the assets before using them. The Node tarball, Python wheel, Go source and Rust crate are distributed on GitHub. Review the [PolyForm Small Business terms](https://github.com/alliecatowo/pgarbor/blob/main/LICENSING.md).

```bash
gh release download cloud-v0.1.0-alpha.1 -R alliecatowo/pgarbor -D cloud-packages
(cd cloud-packages && shasum -a 256 -c SHA256SUMS)
```

Each example asks the server to add one to 41 and returns the result as text. Replace `main` with a saved development branch to query that copy.

## JavaScript and TypeScript

Install with Node 20 or newer. The ESM package includes TypeScript declarations.

```bash
npm install ./cloud-packages/pgarbor-cloud-0.1.0-alpha.1.tgz
```

```js
import { Client } from "@pgarbor/cloud"

const db = new Client()
const reply = await db.query("SELECT $1::int + 1 AS answer", {
  branch: "main", params: ["41"]
})
console.log(reply.results[0].rows[0][0], reply.revision)
```

## Python

Install in a Python 3.10+ virtual environment.

```bash
python -m pip install ./cloud-packages/pgarbor_cloud-0.1.0a1-py3-none-any.whl
```

```python
from pgarbor_cloud import Client

db = Client()
reply = db.query("SELECT $1::int + 1 AS answer", branch="main", params=["41"])
print(reply["results"][0]["rows"][0][0], reply["revision"])
```

## Go

In a Go 1.22+ module, use the tagged module.

```bash
go get github.com/alliecatowo/pgarbor/cloud/sdk/go@v0.1.0-alpha.1
```

```go
package main

import (
    "context"
    "fmt"
    "log"
    cloud "github.com/alliecatowo/pgarbor/cloud/sdk/go"
)

func main() {
    db, err := cloud.FromEnv()
    if err != nil { log.Fatal(err) }
    reply, err := db.Query(context.Background(), cloud.Query{
        Branch: "main", SQL: "SELECT $1::int + 1 AS answer",
        Params: []*string{cloud.Text("41")},
    })
    if err != nil { log.Fatal(err) }
    fmt.Println(*reply.Results[0].Rows[0][0], reply.Revision)
}
```

## Rust

Extract the crate and add it as a local dependency. The client uses blocking HTTP. Run it outside async runtimes.

```bash
tar xzf cloud-packages/pgarbor-cloud-0.1.0-alpha.1.crate -C cloud-packages
cargo add --path cloud-packages/pgarbor-cloud-0.1.0-alpha.1
```

```rust
use pgarbor_cloud::{Client, Query};

fn main() -> Result<(), pgarbor_cloud::Error> {
    let db = Client::from_env()?;
    let reply = db.query(Query {
        branch: "main", sql: "SELECT $1::int + 1 AS answer",
        params: Some(&[Some("41")]),
    })?;
    println!("{:?} {}", reply.results[0].rows, reply.revision);
    Ok(())
}
```

## Save changes

Queries discard changes, even when the SQL contains a commit. To persist a change, create a save-enabled token, read the project revision and pass it to the save method. For example, run this once with the JavaScript client on an empty test project.

```js
const { revision } = await db.query("SELECT 1")
const created = await db.save("CREATE TABLE tickets (price int)", revision)
const saved = await db.save(
  "INSERT INTO tickets VALUES ($1::int) RETURNING price",
  created.revision, { params: ["25"] }
)
console.log(saved.results[0].rows, saved.remaining)
```

| Language | Save one change | Detect a conflict |
|---|---|---|
| Node | `db.save(sql, revision, options)` | `CloudError.status === 409` |
| Python | `db.save(sql, revision, branch="main", params=values)` | `CloudError.status == 409` |
| Go | `db.Save(ctx, query, revision)` | `*cloud.CloudError` with status 409 |
| Rust | `db.save(query, revision)` | `Error::Http(409)` |

**A revision covers the entire project or preview file.** If another writer saves first, read the affected rows and reconcile the change. After a timeout, check Activity and the stored data before retrying. Never automatically replay a write.

Pass values as positional text or SQL NULL. Use `null`, `None`, `nil` or Rust `None` respectively. Keep SQL identifiers fixed. Supplying a parameter list selects single-statement execution. Omit it for a static batch. Check each result's `total` before assuming the returned rows are complete. Only the first 100 are included.

These clients target the pre-alpha free service with 120 requests per UTC day and a 1 MiB database. See [limits and errors](/docs/platform/#connect-an-app) and the [OpenAPI description](/openapi.json). Revoke tokens in Projects when finished.
