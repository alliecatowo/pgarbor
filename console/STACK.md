# Run a private team workspace

Use a dedicated non-root account on a trusted Mac or Linux host. One foreground command builds the Next.js console, initializes persistent PostgreSQL 18.7, applies migrations, checks the tenant binding and starts Graphile Worker. Each stack serves one identity issuer and can contain many organizations and teams. Give another issuer a separate host or OS account and separate storage.

## Try the whole flow without credentials

From the repository root with mise, Docker, Chrome and OpenSSL installed, run `mise run stack check`. This uses a disposable Keycloak realm and a temporary HTTPS proxy. It creates a real organization and project through Chrome, restarts the stack, and verifies the downloaded snapshot with the CLI. It discards the test database. It never uses the operator's identity file.

## Connect your organization

1. Set up an HTTPS reverse proxy on the same host. Forward only your chosen hostname to `127.0.0.1:3019`. Preserve the original Host including any nonstandard port, overwrite forwarded headers, set `X-Forwarded-Proto` to `https` and reject unknown hosts. Keep both backend ports private.
2. [Register a confidential OIDC client](README.md#workplace-sign-in-with-openid-connect). Restrict access to your pilot group at the identity provider. For the example below the only callback is `https://console.example.org/api/auth/callback/workforce`.
3. Create the settings file outside the checkout as the account that runs the stack.

```sh
umask 077
mkdir -m 700 "$HOME/.pgarbor-private"
touch "$HOME/.pgarbor-private/identity.json"
${EDITOR:-vi} "$HOME/.pgarbor-private/identity.json"
```

Replace all four example values. Use the canonical origin without a trailing slash and the exact issuer from provider discovery.

```json
{
  "BETTER_AUTH_URL": "https://console.example.org",
  "PGARBOR_OIDC_ISSUER": "https://login.example.org/realms/studio",
  "PGARBOR_OIDC_CLIENT_ID": "pgarbor-console",
  "PGARBOR_OIDC_CLIENT_SECRET": "replace-with-client-secret"
}
```

4. Run `mise run stack` from the repository root. Keep the terminal open. Visit your HTTPS origin, choose **Teams**, sign in, create an organization and copy its **Organization ID**.
5. From a second terminal in the checkout, run `mise run stack capacity ORG_ID 1` with that ID. Choose **Refresh capacity → Enable projects → New project**. Once the worker finishes, choose **Open in SQL**. Capacity is per organization and starts at zero. Only grant slots to organizations you recognize.

## Operate the pilot

- Ctrl+C stops the console, worker and database. Run the same command to restart. Updates apply migrations during startup. Take and verify a backup before updating.
- The account owns all three processes. Separate web, worker and migration database roles limit SQL permissions. The OS account and its filesystem are one trust boundary. Keep untrusted code and users off this host.
- Protect the whole state directory, including generated `keys.json`, the issuer configuration and `postgres/`. Keep encrypted offline copies while stopped. Never copy a live PostgreSQL data directory as a backup. Replacing the issuer or origin in place fails the tenant binding check.
- To override defaults, export `PGARBOR_STACK_HOME` (absolute private directory), `PGARBOR_STACK_PORT` (3019) or `PGARBOR_STACK_DB_PORT` (55439) consistently in both terminals. Use distinct ports per stack.
- This pilot runs a single worker and stores team snapshots. It has no high availability, automatic backups, live billing or hosted SQL endpoints. For dedicated infrastructure and optional GitHub integrations see the [operator guide](README.md#team-project-pilot).
