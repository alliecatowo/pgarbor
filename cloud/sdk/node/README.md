# PGArbor Cloud SQL for Node.js and TypeScript

Use Node 20+ on a trusted server. Set `PGARBOR_SQL_TOKEN` from **Projects → Connect an app**. Keep the token private. It covers the entire project for 24 hours.

```js
import { Client } from "@pgarbor/cloud";
const db = new Client();
const reply = await db.query("SELECT $1::int + 1 AS answer", {
  branch: "main", params: ["41"]
});
console.log(reply.results[0].rows, reply.revision);
```

`db.query` discards changes. To persist a statement with a writable token, call `await db.save(sql, reply.revision, { branch, params })`. Pass strings or null in positional order. Omit params for static batches. Check `CloudError.status` for HTTP failures. On 409 or a timeout, inspect the current save before retrying.

For [Vercel workload identity](https://pgarbor.vercel.app/docs/cloud-sdks/#vercel-identity), configure the connection audience on your server. Pass getVercelOidcToken from `@vercel/oidc@6.0.8` to `Client.vercel(audience, getVercelOidcToken)`. Each query or save calls the provider and rejects a mismatched audience before sending SQL.

[API guide](https://pgarbor.vercel.app/docs/platform/#connect-an-app) · Pre-alpha, disposable projects only · PolyForm Small Business 1.0.0
