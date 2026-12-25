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
| `version` | Version and build information |

## Which database and branch

The database is the positional `FILE`, else `--db`, else `$PGARBOR_DB`, else the file named by
`--handle` or the nearest `.pgabranch` handle. `-b NAME` picks a branch.

## Serving

`serve` defaults to `127.0.0.1:5432`; `--port 0` picks a free port. `--auth` accepts `auto`, `trust`,
`password`, `md5` and `scram-sha-256`. A non-loopback `--host` needs `--allow-nonloopback` and password
authentication. Keep the listener on loopback. The default is plaintext.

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
- **Authentication is separate.** Local roles without passwords still use the default local trust behavior. Set a role password before requiring `--auth scram-sha-256`. Client certificate authentication and SCRAM channel binding are pending.
- **Branch leases** inherit the active server's TLS policy. A standalone `branch exec` starts its own plaintext loopback listener. TLS listeners reject `--socket-dir` and `--transcript`.

## Dump and import

```sh
pgarbor dump dev.pga -o backup.sql
pgarbor import backup.sql --db restored.pga --create
```

`dump` refuses objects it cannot reproduce. It is not a `pg_dump` replacement.
