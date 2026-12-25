# PGArbor Console

[Open the console](https://pgarbor-console.vercel.app/) · [Platform plan](../docs/PLATFORM.md) · [Private worker tools](../cloud/)

The Next.js app uses shadcn/ui, CodeMirror and PGArbor compiled to WebAssembly. The sandbox runs SQL locally in a dedicated worker. Each tab starts with a fresh festival database. Refreshing or resetting the page discards it. Results show up to 100 rows per statement. Comparisons cover tables of up to 500 rows each.

## Develop

From the repository root, run `mise install`, then `mise run platform`. Open [localhost](http://127.0.0.1:3000). Run `mise run test platform` to check the engine, browser bundle, Go binding, MCP, identity fixtures and operator tests. Use `mise run platform build` for a production build. To exercise a running console in Chrome, run `mise exec -- node console/scripts/browser.mjs http://127.0.0.1:3000`.

## Identity setup for a private deployment

Better Auth handles GitHub sign-in, sessions, organizations and teams. Its directory is separate from the local Python operator. Creating an organization grants no access to worker files. Until an audited server-side mapping from authenticated team memberships to scoped database operations is in place, the SQL surface is a disposable sandbox even when signed in.

Configure a dedicated managed PostgreSQL database with verified TLS for the directory. Set the following variables on the server before building and running. Keep production, preview and local credentials separate.

| Name | Purpose |
| --- | --- |
| BETTER_AUTH_URL | Canonical HTTPS origin of this deployment |
| BETTER_AUTH_SECRET | Dedicated random secret of at least 32 characters |
| DATABASE_URL | Private connection string for the identity database |
| GITHUB_CLIENT_ID and GITHUB_CLIENT_SECRET | GitHub OAuth application with callback at `/api/auth/callback/github` on that origin |

From `console/`, with the above environment supplied by your secret manager, run `mise exec -- node scripts/schema.mjs` to print the [Better Auth schema plan](https://better-auth.com/docs/concepts/database). Review it and use your database migration process before enabling sign-in. The app does not apply migrations. The isolated directory test uses temporary in-memory SQLite and test-only email credentials. The deployed app has no password sign-in or shared test user.

## Publish

Build from the repo root first to refresh the WASM assets. Deploy the prepared `console/` directory to the **pgarbor-console** Next.js project using the Vercel CLI through mise. Verify the production URL with the browser script. Git-triggered builds are ignored because this standalone project needs the engine generated from the monorepo. Never place server credentials in public assets.

The generated UI primitives retain [shadcn's MIT notice](components/ui/LICENSE.md). New PGArbor code is covered by the [repository license](../LICENSING.md).
