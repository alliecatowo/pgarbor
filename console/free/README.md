# Personal cloud preview

The Next.js console at /console opens personal projects only on the configured production host. The playground and /console?local=1 use local data. Public PR previews have no gateway credentials. The private workforce directory, organization roles and team SQL runners remain independent.

## Runtime

Deploy the Worker separately from Next.js with the pinned Better Auth dependencies in the console lockfile. Use a dedicated D1 database. Apply schema.sql once to an empty database. For both new and existing databases, review pending migrations with `mise exec -- wrangler d1 migrations list pgarbor-free --remote` from console/free. Apply reviewed changes with `mise exec -- wrangler d1 migrations apply pgarbor-free --remote` before deploying the Worker and then Next.js. The auth tables come from Better Auth 1.7.32 with passkeys and database rate limiting. Review schema changes before upgrading. The pilot cap is enforced by a database trigger. Each account holds at most 1 MiB of current data and two prior images, up to 300 MiB across the pilot before metadata and storage overhead. Migration 0001 starts history on the next changed save. The trigger runs within the update. A failed archive aborts the write. Leave the migration in place if rolling back the Worker. The authenticated user ID scopes every operation and a conditional revision check prevents stale replacement.

Set independent random Worker secrets AUTH_SECRET and GATEWAY. Set PGARBOR_FREE_GATEWAY to the same gateway credential in Vercel production and PGARBOR_FREE_WORKER to the Worker HTTPS origin without a trailing slash. Never put either variable in a client bundle or preview. The gateway restricts host, path, body size, origin and forwarded cookies. The Worker checks the gateway credential, limits traffic and checks the Better Auth session. Direct calls without the gateway receive 404.

Usernames are mapped to internal addresses under users.pgarbor.invalid. Never deliver email to those addresses or auto-link another identity by username. Real email sign-in needs a verified sender, email ownership checks and explicit linking from an authenticated session. GitHub login needs a separate production OAuth registration. Existing workplace OIDC is configured in the [tenant guide](../README.md). Issuing Login with PGArbor tokens to third-party apps still requires client registration, consent, revocation and a separate issuer.

## Local verification

From console/free create an ignored .dev.vars file with ORIGIN=http://localhost:8149, a random AUTH_SECRET and a different random GATEWAY. Use local-only credentials. Run these commands in separate terminals after installing console dependencies.

```sh
mise exec -- wrangler d1 execute pgarbor-free --local --file schema.sql
mise exec -- wrangler d1 migrations apply pgarbor-free --local
mise exec -- wrangler dev --local --port 8792
```

From the repository root set PGARBOR_FREE_WORKER=http://127.0.0.1:8792 and PGARBOR_FREE_GATEWAY to the local GATEWAY, then run `mise run site dev`. Open localhost, not the numeric address. In a third terminal run `mise exec -- node console/scripts/free-check.mjs`. The browser test creates two disposable accounts and tests password and passkey login, private branch persistence, isolation, conflicting saves and deletion. Never use real customer accounts for this test.
