# PGArbor Cloud SQL for Python

Use Python 3.10+ on a trusted server. Set `PGARBOR_SQL_TOKEN` from **Projects → Connect an app**. Keep the token private. Choose a grant restricted to `main` for this example. Static tokens last up to 24 hours. Preview access ends when the preview expires or is deleted.

Use `db.connection()` to inspect the grant ID, project or preview target, branch restriction, save permission, revision and expiry. Compare the ID with the grant you expect. Use `db.query_at(sql, grant["revision"], branch="main")` to discard changes and reject a stale revision with HTTP 409. A revision check never retrieves historical data.

```python
from pgarbor_cloud import Client

db = Client()
reply = db.query("SELECT $1::int + 1 AS answer", branch="main", params=["41"])
print(reply["results"][0]["rows"], reply["revision"])
```

`query` discards changes. To persist a statement with a writable token, use `db.save(sql, reply["revision"], branch=branch, params=params)`. Use strings or None in positional order. Omit params for static batches. Check `CloudError.status` for HTTP failures. On 409 or a timeout, inspect the current save before retrying.

For [Vercel workload identity](https://pgarbor.vercel.app/docs/cloud-sdks/#vercel-identity), configure the connection audience on your server. Use `Client.vercel(audience, provider)` with a callable that takes an audience string and returns a JWT string. Each request calls the provider and rejects a mismatched audience before sending SQL.

[API guide](https://pgarbor.vercel.app/docs/platform/#connect-an-app) · Pre-alpha, disposable projects only · PolyForm Small Business 1.0.0
