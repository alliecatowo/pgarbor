# PGArbor Cloud SQL for Go

Use Go 1.22+ on a trusted server. Set `PGARBOR_SQL_TOKEN` from **Projects → Connect an app**. Keep the token private. Choose a grant restricted to `main` for this example. Static tokens last up to 24 hours. Preview access ends when the preview expires or is deleted.

Use `db.Connection(ctx)` to inspect the grant ID, project or preview target, branch restriction, save permission, revision and expiry. Compare the ID with the grant you expect. Use `db.QueryAt(ctx, query, grant.Revision)` to discard changes and reject a stale revision with HTTP 409. A revision check never retrieves historical data.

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
        SQL: "SELECT $1::int + 1 AS answer", Params: []*string{cloud.Text("41")},
    })
    if err != nil { log.Fatal(err) }
    fmt.Println(*reply.Results[0].Rows[0][0], reply.Revision)
}
```

`Query` discards changes. To persist a statement with a writable token, call `db.Save(ctx, q, reply.Revision)`. Use the Branch field to select a branch and pass text pointers or nil in positional order. Leave Params nil for static batches. Check `*cloud.CloudError` for HTTP status. On 409 or a timeout, inspect the current save before retrying.

For [Vercel workload identity](https://pgarbor.vercel.app/docs/cloud-sdks/#vercel-identity), configure the connection audience on your server. Use `cloud.NewVercel(audience, provider)` with a `func(context.Context, string) (string, error)` that returns a JWT for the supplied audience. Each request calls the provider and rejects a mismatched audience before sending SQL.

[API guide](https://pgarbor.vercel.app/docs/platform/#connect-an-app) · Pre-alpha, disposable projects only · PolyForm Small Business 1.0.0
