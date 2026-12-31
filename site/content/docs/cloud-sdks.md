+++
title = "Cloud SQL SDKs"
weight = 19
+++

Query a hosted branch from Node.js, Python, Go or Rust. These clients use [Cloud SQL over HTTPS](/docs/platform/#connect-an-app). They work without a local PGArbor engine. To embed a database file in your app, see [Embedding](/docs/embedding/).

Try the [interactive API reference](/reference/) to run a parameterized query on an empty local database and generate a request for your backend. No token is needed for a local run.

Using Vercel? Skip token setup and [use workload identity](#vercel-identity) after installing your SDK.

## Verify a connection

In [Projects](/console), open **Connect an app** or **Connect preview app**. Expand **Verify connection** under the intended grant. Download `check.mjs` to a trusted server with Node 22 or later. It contains the expected grant ID and scope. Keep your [SQL token](#get-a-token) in the server environment as `PGARBOR_SQL_TOKEN`. For [Vercel identity](#vercel-identity), provide a fresh token issued for the exact grant audience in the checking process as `PGARBOR_CHECK_OIDC`. A default team audience will fail.

```bash
node check.mjs
node check.mjs --query
```

The first command checks the ID, project or preview target, branch restriction and save permission. It prints the current revision and grant expiry. It makes one rate-limited [connection request](/reference/#connection) without executing SQL or updating the last SQL request time. For all-branch access, the API returns `branch: null`. A writable grant still respects project branch protection.

The second command checks the grant again, then spends one SQL request on `SELECT $1::int + 1 AS answer` with 41 as input. It pins the revision, expects 42 and discards changes. It checks the restricted branch or `main` for all-branch grants. It never tests a write. A mismatch stops the check before SQL runs.

- **Wrong grant or scope** — check which secret the server loaded. After rotating access, download the new grant’s check.
- **401** — check expiry, paused integrations, preview lifetime and identity audience.
- **409** — review the current revision before running the check again.
- **429** — wait before retrying and review your usage.

### Check the grant in your app

With SDK alpha.3 or later, inspect the credential at startup. Compare the full grant ID against **Grant ID** under **Verify connection**. Keep that expected ID in deployment configuration separate from the credential. Two different projects can both have a branch called `main` at revision 1.

| Client | Inspect access | Read only if the revision matches |
| --- | --- | --- |
| Node.js | `await db.connection()` | `await db.queryAt(sql, grant.revision, options)` |
| Python | `db.connection()` | `db.query_at(sql, grant["revision"], branch="main")` |
| Go | `db.Connection(ctx)` | `db.QueryAt(ctx, query, grant.Revision)` |
| Rust | `db.connection()?` | `db.query_at(query, grant.revision)?` |

For example, give a reporting service a discard-only grant for the project’s `main` branch. Reject broader access and credentials intended for a preview before running SQL.

```js
import { Client } from "@pgarbor/cloud"

const db = new Client()
const grant = await db.connection()
if (!process.env.PGARBOR_GRANT_ID || grant.id !== process.env.PGARBOR_GRANT_ID ||
    grant.target !== "project" || grant.branch !== "main" || grant.writable !== false) {
  throw new Error("Unexpected reporting grant")
}
const reply = await db.queryAt("SELECT 1", grant.revision, { branch: "main" })
```

A pinned read discards changes and rejects a stale revision with HTTP 409. It checks the entire project or preview, so a save on another branch can also cause a conflict. Review the new revision before proceeding. To read the latest state regardless of intervening saves, use the ordinary query method.

## Generate code from Cloud SQL

Open a project or database preview you own in [Cloud SQL](/console). Select the branch your app will use and paste this query into a tab.

```sql
SELECT $1::text AS guest, $2::int IS NULL AS empty_value
```

1. Choose **Use in app** and enter `["O'Brien · 🌳", null]` in the parameters field. PGArbor binds each value separately. Keep the placeholders unquoted.
2. Choose **Test query**. Expect the guest name and a true value. Each test runs the whole draft on a disposable copy, uses one request and shows the last result (up to 100 rows). It discards changes. The test uses your console session, so it cannot verify an app's permissions.
3. Choose Node.js, Python, Go or Rust. Copy or download the code, [install the SDK](#install-from-github) and configure a [server token](#get-a-token) for the same project or preview. For **Node.js · Vercel identity**, [configure the audience](#vercel-identity) and call `queryBranch()` from a server function.

For an existing app, choose **Choose app connection**. The list shows connections to this project or preview that allow the selected branch. Prefer a read-only connection limited to that branch. Vercel connections select the Vercel example and include its audience automatically.

The generated code checks the connection ID, project or preview type, branch scope and save permission before sending SQL. It reads at the revision returned by that check. A newer save can cause a conflict. Review the latest data before retrying. If you rotate credentials, refresh the list and regenerate the code for the new connection. **Use generic example** removes these checks.

The example includes the selected branch, SQL and parameter values. Use sample data and check the file for secrets before sharing. PGArbor adds no credentials. Closing the dialog clears the parameters. Generating code never runs the query.

Leave parameters blank for a SQL batch. An array, even `[]`, selects a single statement with up to 128 strings or SQL nulls. Send numbers as strings and cast them in SQL. The dialog accepts up to 8,192 SQL characters and reserves 32,000 bytes for the encoded query, branch and parameters.

## Get a token

For a staging backend, [issue a preview token](/docs/platform/#connect-a-preview-app) instead. All four clients use the same configuration. A preview token targets one copy and expires with it.

1. Create a disposable project in the [console](/console). An empty database works for every example below.
2. In **Projects → Connect an app**, leave **Allow saves** unchecked and confirm your password. Copy the token once.
3. Set `PGARBOR_SQL_TOKEN` in your server's secret store. For a local Bash session, use the hidden prompt below. Keep this token out of client bundles and logs. It lasts 24 hours. Keep [Branch access](/docs/platform/#limit-an-app-to-one-branch) on `main` for these examples. If you select another branch, pass that exact name with each request.

```bash
read -rs -p 'SQL token: ' PGARBOR_SQL_TOKEN && echo
export PGARBOR_SQL_TOKEN
```

## Install from GitHub

Download the [Cloud SDK prerelease](https://github.com/alliecatowo/pgarbor/releases/tag/cloud-v0.1.0-alpha.3) into your app directory and verify the assets before using them. The Node tarball, Python wheel, Go source and Rust crate are distributed on GitHub. Review the [PolyForm Small Business terms](https://github.com/alliecatowo/pgarbor/blob/main/LICENSING.md).

```bash
gh release download cloud-v0.1.0-alpha.3 -R alliecatowo/pgarbor -D cloud-packages
(cd cloud-packages && shasum -a 256 -c SHA256SUMS)
```

Each example asks the server to add one to 41 and returns the result as text. Replace `main` with a saved development branch to query that copy.

## JavaScript and TypeScript

Install with Node 20 or newer. The ESM package includes TypeScript declarations.

```bash
npm install ./cloud-packages/pgarbor-cloud-0.1.0-alpha.3.tgz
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
python -m pip install ./cloud-packages/pgarbor_cloud-0.1.0a3-py3-none-any.whl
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
go get github.com/alliecatowo/pgarbor/cloud/sdk/go@v0.1.0-alpha.3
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
tar xzf cloud-packages/pgarbor-cloud-0.1.0-alpha.3.crate -C cloud-packages
cargo add --path cloud-packages/pgarbor-cloud-0.1.0-alpha.3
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

## Vercel identity

On Vercel you can skip the SQL token. **For previews, reserve the audience before deploying**, then authorize the exact deployment ID. [Authorize a Vercel project or preview](/docs/platform/#connect-vercel-without-a-stored-token) and set `PGARBOR_AUDIENCE` in your server configuration. Production connections last 30 days and trust every production deployment and build of the project. A preview connection trusts one deployment ID and expires with its database preview.

For Node.js, install `@vercel/oidc@6.0.8` alongside the SDK. Call this from a server function.

```js
import { Client } from "@pgarbor/cloud"
import { getVercelOidcToken } from "@vercel/oidc"

const audience = process.env.PGARBOR_AUDIENCE
if (!audience) throw new Error("Set PGARBOR_AUDIENCE")
const db = Client.vercel(audience, getVercelOidcToken)
const reply = await db.query("SELECT $1::int + 1 AS answer", { params: ["41"] })
```

For other runtimes, supply a trusted server function that obtains a Vercel JWT for the exact audience it receives. The default team token has a different audience. Keep credentials out of logs and client bundles.

| SDK | Constructor | Provider |
|---|---|---|
| Python | `Client.vercel(audience, provider)` | `(str) -> str` |
| Go | `cloud.NewVercel(audience, provider)` | `func(context.Context, string) (string, error)` |
| Rust | `Client::vercel(audience, provider)` | `Fn(&str) -> Option<String> + Send + Sync + 'static` |

Each query or save calls the provider. The SDK checks the audience before sending the token. PGArbor verifies the signature, issuer, expiry, deployment permissions and connection status. A failed exchange or a 401 stops the request without falling back to a stored token or replaying a save.

## Save changes

Queries discard changes, even when the SQL contains a commit. To persist a change, authorize saves on your connection, read the project revision and pass it to the save method. For example, run this once with the JavaScript client on an empty test project.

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
