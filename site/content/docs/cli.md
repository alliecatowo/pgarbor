+++
title = "CLI"
weight = 20
+++

`pgarbor [--json] [-q] [-v] <command>`. Run `pgarbor <command> --help` for every flag.

| Command | What it does |
|---|---|
| `init FILE` (alias `create`) | Create a database file |
| `exec FILE -c SQL` | Run SQL from `-c`, `-f FILE` or stdin. Use `--command-stdin` to send stdin as a single command like `-c`; `--format table\|csv\|json` |
| `dashboard start` | [Start the local console](/docs/dashboard/) with `--dir DIR` and optional `--port PORT` |
| `shell FILE` | Interactive SQL shell |
| `serve FILE` | Serve a branch over the PostgreSQL wire protocol |
| `status`, `inspect`, `doctor` | Summarise, report structure and space, diagnose problems |
| `verify` | Check checksums and structure |
| `compact` | Rewrite the file keeping only reachable pages |
| `dump`, `import` | Write and replay plain SQL |
| `branch ...` | [Branch management](/docs/branching/) |
| `mcp FILE` | Run the built-in stdio JSON-RPC 2.0 MCP server (9 tools) |
| `version` | Version and build information |

## Which database and branch

The database is the positional `FILE`, else `--db`, else `$PGARBOR_DB`, else the file named by
`--handle` or the nearest `.pgabranch` handle. `-b NAME` picks a branch.

## Serving

`serve` defaults to `127.0.0.1:5432`; `--port 0` picks a free port. `--auth` accepts `auto`, `trust`,
`password`, `md5`, `scram-sha-256` and `cert`. A non-loopback `--host` needs `--allow-nonloopback` and password
or certificate authentication. Keep the listener on loopback. The default is plaintext.

## Require TLS

To test a PostgreSQL client with disposable data, start with a PEM certificate chain and matching unencrypted PEM key. The certificate needs an IP subject alternative name for `127.0.0.1` when using the URL printed by the CLI. Keep the key outside the checkout. On Unix, give only the server account access.

```sh
chmod 600 "$HOME/private/server.key"
pgarbor serve dev.pga --port 5432 \
  -c ssl=on \
  -c ssl_cert_file="$HOME/private/server.crt" \
  -c ssl_key_file="$HOME/private/server.key" \
  -c ssl_min_protocol_version=TLSv1.3
```

In another terminal, point libpq at the issuing CA and verify the server identity. Use the public certificate itself for a self-signed development certificate.

```sh
export PGSSLROOTCERT="$HOME/private/ca.crt"
psql 'postgres://postgres@127.0.0.1:5432/postgres?sslmode=verify-full' \
  -c 'SHOW ssl' -c 'SHOW ssl_min_protocol_version'
```

Expect `on` and `TLSv1.3`. Check the negotiated protocol with `\conninfo` in psql. For a direct handshake with a supporting client, append `&sslnegotiation=direct` to the URL. Run `mise run wire-tls` from a checkout to test both handshakes with temporary keys and a disposable database.

- **Encryption is mandatory** on an enabled listener. The default minimum is TLS 1.2. A plaintext client cannot connect. Omitted paths default to `server.crt` and `server.key` in the working directory. Restart after replacing the key or certificate.
- **Authentication is separate.** Local roles without passwords still use the default local trust behavior. Set a role password before requiring `--auth scram-sha-256`.
- **Branch leases** inherit the active server's TLS policy. A standalone `branch exec` starts its own plaintext loopback listener. TLS listeners reject `--socket-dir` and `--transcript`.

## Inspect live TLS sessions

Run this in psql to check the actual handshake of the current connection.

```sql
SELECT ssl, version, cipher, bits, client_dn, client_serial, issuer_dn
FROM pg_stat_ssl
WHERE pid = pg_backend_pid();
```

On an encrypted connection, expect `ssl = true`, a negotiated version such as `TLSv1.3`, a cipher name and its key size. The client certificate fields stay NULL unless the client presented a certificate. Plain TCP and Unix sockets report `ssl = false` and NULL details. An embedded session has no wire connection of its own.

To find clients still using plaintext, join the [PostgreSQL statistics views](https://www.postgresql.org/docs/18/monitoring-stats.html#MONITORING-PG-STAT-SSL-VIEW) on the backend PID.

```sql
SELECT a.pid, a.usename, a.application_name, a.client_port
FROM pg_stat_ssl s
JOIN pg_stat_activity a USING (pid)
WHERE NOT s.ssl AND a.client_port > 0;
```

The port filter excludes local Unix sockets. Results cover the current branch and the roles whose activity you can inspect. A role with `pg_read_all_stats` can see all client connections on that branch. Certificate names are shortened to 63 bytes for display. Use the issuer and exact numeric serial to check a certificate against the CA's records.

## Bind SCRAM to the server certificate

When you use a SCRAM password over TLS, PGArbor offers [SCRAM-SHA-256-PLUS](https://www.postgresql.org/docs/18/sasl-authentication.html) first if it can compute the server certificate digest. This ties the password exchange to the certificate your client saw. Keep `sslmode=verify-full` to check the issuer and hostname as well.

Start the TLS listener above with `--auth scram-sha-256` after setting the role password. Require channel binding in psql so the connection fails if the server cannot provide it.

```sh
PGSSLROOTCERT="$HOME/private/ca.crt" \
psql 'postgres://postgres@127.0.0.1:5432/postgres?sslmode=verify-full&channel_binding=require' \
  -c 'SELECT current_user'
```

For a branch on that running listener, set `PGCHANNELBINDING=require` in the client environment. A standalone plaintext branch listener cannot satisfy this requirement. Node's `pg` driver can opt in with `enableChannelBinding: true` alongside a verified TLS configuration.

Ordinary SCRAM remains available. Use a SHA-256, SHA-384 or SHA-512 signed RSA or ECDSA server certificate for client compatibility. Unsupported signature algorithms leave PLUS unavailable. You can combine channel binding with a client certificate and SCRAM. Certificate-only login skips SCRAM, so it cannot satisfy `channel_binding=require`.

## Require client certificates

To require both a password and a certificate, give the role a SCRAM password and issue a client certificate with its exact role name as the subject common name (CN). For this example, create a login role named `developer`. Start the listener with a dedicated client CA.

```sh
pgarbor serve dev.pga --auth scram-sha-256 --clientcert verify-full \
  -c ssl=on \
  -c ssl_cert_file="$HOME/private/server.crt" \
  -c ssl_key_file="$HOME/private/server.key" \
  -c ssl_ca_file="$HOME/private/client-ca.crt"
```

From the client, verify the server and present your own certificate. Enter the role password when prompted.

```sh
chmod 600 "$HOME/private/developer.key"
PGSSLROOTCERT="$HOME/private/ca.crt" \
PGSSLCERT="$HOME/private/developer.crt" \
PGSSLKEY="$HOME/private/developer.key" \
psql 'postgres://developer@127.0.0.1:5432/postgres?sslmode=verify-full' \
  -c 'SELECT current_user'
```

| Listener options | What a client needs |
| --- | --- |
| `--auth scram-sha-256 --clientcert verify-full` | A trusted certificate with exactly one case-sensitive matching CN and the role password |
| `--auth scram-sha-256 --clientcert verify-ca` | Any trusted client certificate and the role password |
| `--auth cert` | A trusted certificate with exactly one matching CN. No password prompt. |

Use a private CA dedicated to your database clients. With `--auth cert`, anyone who can issue certificates through that CA can act as any login role, including `postgres`. Never point `ssl_ca_file` at a general-purpose system trust store.

The policy covers every branch served by this listener. A certificate cannot create a role or grant LOGIN. PGArbor supports a subset of [PostgreSQL certificate authentication](https://www.postgresql.org/docs/18/auth-cert.html). Use [host authentication rules](/docs/cli#control-access-by-host) to vary authentication by role or address. Role maps are pending. Restart the listener to replace the trust bundle.

## Control access by host

Use `-c hba_file=PATH` when different clients need different authentication on one listener. For example, require a certificate and a password for a deploy job while developers use SCRAM passwords.

Create the login roles `deploy` and `developer` with SCRAM passwords first. Issue the job a client certificate with CN `deploy`. Save the following as `$HOME/private/pg_hba.conf`.

```text
# Type    Database  Role       Address         Method          Options
hostssl   postgres  deploy     127.0.0.1/32    scram-sha-256   clientcert=verify-full
hostssl   postgres  developer  127.0.0.1/32    scram-sha-256
host      all       all        all             reject
```

Start the listener with the same server identity and client CA used above. Omit `--auth` and `--clientcert` because the file selects them.

```sh
pgarbor serve dev.pga \
  -c hba_file="$HOME/private/pg_hba.conf" \
  -c ssl=on \
  -c ssl_cert_file="$HOME/private/server.crt" \
  -c ssl_key_file="$HOME/private/server.key" \
  -c ssl_ca_file="$HOME/private/client-ca.crt"
```

Connect as `developer` with the server CA and a password. For `deploy`, also set `PGSSLCERT` and `PGSSLKEY` to the job's certificate and key. The example denies other roles, including `postgres`. Test changes with disposable data before using them on shared branches.

**The first matching line decides.** A failed challenge ends the login. An unmatched client is refused, including on loopback. PGArbor parses the complete file before opening a listener. Restart to apply edits. Branches served on demand inherit that snapshot. A standalone `branch exec` without a running listener uses its own local configuration.

| Field | Accepted values |
| --- | --- |
| Type | `local` for Unix sockets, `host` for TCP, `hostssl` for encrypted TCP, `hostnossl` for plaintext TCP |
| Database and role | `all` or comma-separated simple names without spaces. Database also accepts `sameuser` |
| Address | IPv4 or IPv6 network in CIDR notation, or `all`. Omit for `local` |
| Method | `reject`, `scram-sha-256`, `md5`, `password`, local-only `trust`, or `cert` on `hostssl` |
| Option | `clientcert=verify-ca` or `clientcert=verify-full` on a `hostssl` password rule |

A TLS listener still requires encryption for every connection. A rule cannot enable plaintext on it. Configure `ssl_ca_file` when the file contains a certificate rule. TLS validates any certificate presented before the server knows which role is connecting. A missing certificate is allowed only if the matching rule permits it. [Revocation checks](/docs/cli#revoke-a-client-certificate) apply to every presented certificate.

This is a subset of [PostgreSQL host authentication](https://www.postgresql.org/docs/18/auth-pg-hba-conf.html). Use numeric network prefixes with zero host bits. Quoted names, role groups, hostnames, regular expressions, includes, line continuations and live reload are unsupported.

## Revoke a client certificate

If a device is lost, revoke its certificate by serial number with the issuing CA. Export a fresh signed PEM certificate revocation list (CRL). This lets another certificate for the same role keep working. A CA update alone has no effect on a running listener.

Add `ssl_crl_file` to the client certificate configuration, then restart the listener. Use an absolute path. PGArbor resolves relative paths from its working directory.

```sh
pgarbor serve dev.pga --auth scram-sha-256 --clientcert verify-full \
  -c ssl=on \
  -c ssl_cert_file="$HOME/private/server.crt" \
  -c ssl_key_file="$HOME/private/server.key" \
  -c ssl_ca_file="$HOME/private/client-ca.crt" \
  -c ssl_crl_file="$HOME/private/client-crls.pem"
```

- **Cover the whole chain.** Include one current list per issuing CA in the bundle, including the issuers of intermediate certificates. The listener refuses empty, expired, future-dated and duplicate-issuer lists at startup. Each new connection checks signatures and coverage. Missing coverage or an invalid signature blocks that connection.
- **Verify the change.** Connect with an unaffected certificate and run `SHOW ssl_crl_file`. Confirm the revoked certificate fails on a fresh connection. Run `mise run wire-tls` to try the flow with disposable certificates.
- **Schedule renewal.** Replace the bundle and restart before the earliest `nextUpdate`. An expired list blocks new connections that rely on it. Existing sessions stay open until disconnected. TLS session resumption is disabled while CRL checks are enabled.

The same setting works with `--auth cert` and `--clientcert verify-ca`. Without a CRL file the listener skips revocation checks. PGArbor does not fetch lists or watch a directory for changes.

## MCP server

`pgarbor mcp <DB_PATH> [--branch <NAME>] [--read-only] [--create]` runs a synchronous stdio JSON-RPC 2.0 Model Context
Protocol (MCP) server for AI coding agents such as Claude Code and Cursor. Pass `--read-only` to refuse write
statements and branch mutations, or `--create` to initialize a missing database file on startup.

| Tool | Purpose |
| --- | --- |
| `pgarbor_query` | Execute SQL against a branch and return columns and rows as JSON |
| `pgarbor_schema` | Inspect tables, views, indexes, and column types |
| `pgarbor_explain` | Return the `EXPLAIN` plan (optionally with `ANALYZE`) for a SQL query |
| `pgarbor_branch_list` | List branches in the database (optionally including deleted retained branches) |
| `pgarbor_branch_create` | Create an instant zero-copy copy-on-write branch |
| `pgarbor_branch_diff` | Compare schema changes between two branches |
| `pgarbor_branch_reset` | Reset a branch head to match another branch |
| `pgarbor_vector_search` | Run a read-only `pgvector` similarity search (`l2`/`cosine`/`ip`/`l1`) with optional `filter`, `iterative_scan` (`off`/`relaxed_order`/`strict_order`), and hybrid `bm25_score` + `rrf_score` reranking |
| `pgarbor_branch_ephemeral_query` | Run SQL/DDL on a unique scratch branch, return results + schema diff, and always delete the scratch branch (refused in `--read-only` mode) |

Verified in Wave 29 (`dd27bf71c`, PR `#434`; `tests/apps/orm_dropin_matrix.py` **13 / 13 PASS** incl. 9/9 MCP
tools).

Add PGArbor to Claude Code (`.mcp.json`) or Cursor (`.cursor/mcp.json`):

```json
{
  "mcpServers": {
    "pgarbor": {
      "command": "pgarbor",
      "args": ["mcp", "./dev.pga", "--branch", "main"]
    }
  }
}
```

Use `--read-only` in shared or inspection-only agent configurations:

```json
{
  "mcpServers": {
    "pgarbor-readonly": {
      "command": "pgarbor",
      "args": ["mcp", "./dev.pga", "--read-only"]
    }
  }
}
```

## Auto-explain (`LOAD 'auto_explain'`)

PGArbor supports PostgreSQL 18.7's `auto_explain` custom GUCs when loaded in a superuser session:

```sql
LOAD 'auto_explain';
SET auto_explain.log_min_duration = 0;
SET auto_explain.log_level = 'notice';
SET auto_explain.log_format = 'json'; -- text | xml | json | yaml
SET auto_explain.log_analyze = on;
SELECT * FROM notes WHERE id = 1;
```

Supported parameters: `auto_explain.log_min_duration` (default `-1`), `auto_explain.log_analyze` (`off`),
`auto_explain.log_verbose` (`off`), `auto_explain.log_buffers` (`off`), `auto_explain.log_format` (`text`),
`auto_explain.log_nested_statements` (`off`), `auto_explain.sample_rate` (`1`), and `auto_explain.log_level` (`log`).
`LOAD 'pgoutput'` and `LOAD 'pg_stat_statements'` are also accepted as built-ins (zero overhead when unloaded or when
`auto_explain.log_min_duration = -1`).

## Built-in AI & JSON extensions

Wave 29 (`dd27bf71c`, PR `#434`) ships **52 bundled extensions** — adding **`pg_surgery 1.0`**, **`pageinspect 1.12`**,
**`pg_walinspect 1.1`**, and **`pg_logicalinspect 1.0`** alongside native Rust `pgvector 0.8.0` (dense
`vector`/`halfvec`/`sparsevec` plus binary-quantized `bit_hamming_ops` `<~>` and `bit_jaccard_ops` `<%>` HNSW/IVFFlat
indexes, expression HNSW indexes, **7.03× faster** in-memory Algorithm 4 HNSW bulk build — `1,752.07 → 249.27 ms` on
2,000×64-d cosine — and snapshot-keyed HNSW CSR cache + fast `f32` beam search — `search_avg` `1.498 → 0.233 ms/q`
[`6.43×`], `warm_ef100` `0.079 ms/q` [`18.96×`], `warm_ef40` `0.059 ms/q`, kernel `37.6 µs/q`, `recall@10 = 1.0000`
across all 5 metrics), zero-dep `pg_jsonschema 0.3.3` (Draft 4/7/2020-12 validation and `CHECK` constraints), native
zero-dep `amcheck 1.5` (`bt_index_check`, `bt_index_parent_check`, `gin_index_check`, `verify_heapam`),
`pg_buffercache 1.6`, `pg_freespacemap 1.2/1.3`, `pg_visibility 1.2`, `pgstattuple 1.5`, `pgrowlocks 1.2`,
`pg_prewarm 1.2`, `sslinfo 1.2`, and `isn` 13-digit types + `isn.weak`. See [Compatibility](/docs/compatibility/) for
verified recall and suite results.

## Benchmarks

Run the reproducible head-to-head benchmark suite against a live PostgreSQL 18.7 server with `scripts/bench_vs_pg.py`.
Pass `--durable` to also measure durable group-commit throughput (`commit_1c_durable`, `commit_8c_durable` at
`fsync=on, synchronous_commit=on, full_page_writes=on`) alongside live `SHOW` durability disclosure without altering
the default 14-benchmark suite.

```sh
python3 scripts/bench_vs_pg.py --pgarbor-bin ./target/release/pgarbor \
  --pg-dsn postgresql://postgres:postgres@127.0.0.1:54321/postgres \
  --durable
```

Wave 29 (`dd27bf71c`, PR `#434`) `--durable` group commit (`fsync=on, synchronous_commit=on`): **245.7 -> 1,950.4 tps
(7.94× scaling)**. See [Compatibility](/docs/compatibility/) for full head-to-head numbers.

## Dump and import

```sh
pgarbor dump dev.pga -o backup.sql
pgarbor import backup.sql --db restored.pga --create
```

`dump` refuses objects it cannot reproduce. It is not a `pg_dump` replacement.
