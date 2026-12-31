# PGArbor Cloud SQL for Rust

Use the blocking client on a trusted server outside an async runtime. Set `PGARBOR_SQL_TOKEN` from **Projects → Connect an app**. Keep the token private. Choose a grant restricted to `main` for this example. Static tokens last up to 24 hours. Preview access ends when the preview expires or is deleted.

Use `db.connection()?` to inspect the grant ID, project or preview target, branch restriction, save permission, revision and expiry. Compare the ID with the grant you expect. Use `db.query_at(query, grant.revision)?` to discard changes and reject a stale revision with HTTP 409. A revision check never retrieves historical data.

```rust,no_run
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

`query` discards changes. To persist a statement with a writable token, call `db.save(query, reply.revision)`. Use Some(text) or None in positional order. Set params to None for static batches. Match `Error::Http(status)` for HTTP failures. On 409 or a timeout, inspect the current save before retrying.

For [Vercel workload identity](https://pgarbor.vercel.app/docs/cloud-sdks/#vercel-identity), configure the connection audience on your server. Use `Client::vercel(audience, provider)` with an owned audience string and a `Fn(&str) -> Option<String> + Send + Sync + 'static` that returns a JWT for the supplied audience. Each request calls the provider and rejects a mismatched audience before sending SQL.

[API guide](https://pgarbor.vercel.app/docs/platform/#connect-an-app) · Pre-alpha, disposable projects only · PolyForm Small Business 1.0.0
