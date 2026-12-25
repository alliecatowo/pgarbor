# Amendment: wire-tls (WIRE-13 TLS encryption, client-cert CA verification, `pg_stat_ssl`)

Status: implemented (unit `6H-tls-and-dropin-docker`, issues #235 and #189).
Replaces: the "TLS is NOT implemented yet (WIRE-13)" clause in `contracts/crates/pgarbor-wire.md`.
Touches:
- `Cargo.toml`, `Cargo.lock`, `crates/pgarbor-wire/Cargo.toml`
- `crates/pgarbor-wire/src/{tls.rs, transport.rs, config.rs, listener.rs, startup_flow.rs, auth.rs, connection.rs}`
- `crates/pgarbor-cli/src/{cli.rs, cmd/serve.rs, cmd/postgres_front.rs}`
- `crates/pgarbor-catalog/src/{session.rs, vrel/runtime.rs, sysfuncs/session_fns.rs}`
- `crates/pgarbor-core/src/{options.rs, session.rs, diag.rs, lib.rs, engine.rs}`
- `crates/pgarbor/src/{types.rs, lib.rs, bootstrap.rs, engine_info.rs}`
- `Dockerfile.postgres-dropin`, `tests/apps/driver_matrix.py`

## 1. Dependencies

Approved addition of:
- `rustls = { version = "0.23", default-features = false, features = ["ring", "std", "tls12"] }`
- `rustls-pemfile = "2"`
- `rcgen = "0.13"` (dev-dependency of `pgarbor-wire` for test certificates)

Engine crates remain synchronous (no async runtime). `pgarbor-wasm` does not depend on `pgarbor-wire` and continues to compile for `wasm32-unknown-unknown`.

## 2. Wire protocol behavior

- When `ServerConfig::tls_config` is `Some` and `ServerConfig::tls` is `Optional` or `Required` on a TCP socket:
  - `SSLRequest` (`80877103`) is answered with the single byte `S` (flushed and recorded as `SSLResponse`).
  - Any already-buffered frontend bytes after `SSLRequest` are rejected with FATAL `08P01` (`received unencrypted data after SSL request`), preventing pre-TLS injection.
  - The socket upgrades in place to `rustls::ServerConnection` (TLS 1.2 and TLS 1.3 via the `ring` crypto provider), respecting `ServerConfig::startup_timeout`. Handshake failures return FATAL `08006`; timeout returns FATAL `57014`.
  - Both halves of `ConnIo` share one `rustls::ServerConnection` via `Stream::TlsShared` while control operations (`set_read_timeout`, `set_write_timeout`, `set_nodelay`, `shutdown_both`, `peer_addr`, `local_addr`) operate on a cloned `TcpStream`. `Stream::Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>)` is also provided as a single-owner stream variant.
- When `ServerConfig::tls_config` is `None`, `ServerConfig::tls` is `Disabled`, or the peer is a Unix-domain socket:
  - `SSLRequest` is answered with `N` and connections remain plaintext (preserving all non-TLS tests and `sslmode=disable`/`prefer`/`allow`).
- `GSSENCRequest` (`80877104`) is always answered with `N`.
- `TlsPolicy`:
  - `Disabled`: default; answers `SSLRequest` with `N`.
  - `Optional`: matches PostgreSQL `ssl = on`; accepts TLS upgrades and allows plaintext TCP connections unless rejected by `pg_hba.conf` `hostssl`.
  - `Required`: accepts TLS upgrades and rejects non-TLS TCP startup packets with FATAL `28000 SSL connection is required`.
- `ServerConfig::validate()` rejects `Optional` or `Required` when `tls_config` is `None` with `22023`.

## 3. Client certificates and `pg_hba.conf`

- When `ssl_ca_file` is configured, `WebPkiClientVerifier` is installed with the loaded CA roots:
  - With `require_client_cert = false` (default for `ssl_ca_file`), clients without a certificate may still connect, while any presented certificate must verify against the CA.
  - With `require_client_cert = true`, clients without a valid CA-signed certificate are rejected during the handshake.
- `auth::authenticate` passes `io.reader.stream().is_tls()` to `choose_method_with_hba`, so `hostssl` matches only TLS TCP connections and `hostnossl` matches only plaintext TCP connections.

## 4. Configuration and CLI

- `pgarbor serve` / `pgarbor branch serve`:
  - Adds `--ssl-cert FILE`, `--ssl-key FILE`, and `--ssl-ca FILE`.
  - Also recognizes `-c ssl=on|off`, `-c ssl_cert_file=FILE`, `-c ssl_key_file=FILE`, and `-c ssl_ca_file=FILE`.
  - CLI flags take precedence over `-c`. Setting only one of cert/key or setting CA without cert/key is refused (exit 7).
  - When TLS is enabled, the printed/JSON connection URL reports `sslmode=require` instead of `sslmode=disable`.
- `postgres` drop-in front-end:
  - Reads `ssl`, `ssl_cert_file`, `ssl_key_file`, and `ssl_ca_file` from `postgresql.conf`, `postgresql.auto.conf`, and `-c` overrides.
  - Relative paths resolve against `PGDATA`, matching `hba_file`. Defaults follow PostgreSQL (`server.crt`, `server.key`) when `ssl = on`.
  - Live `SIGHUP` TLS certificate rotation is not implemented yet; changing TLS parameters requires restart.

## 5. `pg_stat_ssl` and `pg_stat_get_activity`

- `SessionOptions`, `SessionRequest`, `SessionShared`, and `ActivityRow` carry optional negotiated TLS metadata (`version`, `cipher`, `bits`, `client_dn`, `client_serial`, `issuer_dn`).
- Active TLS connections report `ssl = true`, protocol version (`TLSv1.3` / `TLSv1.2`), cipher suite name, symmetric key bits, and (when a client certificate was presented and verified) OpenSSL-style subject/issuer DNs and decimal serial number (`numeric`).
- Plaintext TCP, Unix-domain, and embedded connections continue to report `ssl = false` with all detail columns `NULL`.

## 6. Supported client `sslmode` values

- `disable`: connects in plaintext (accepted when `TlsPolicy::Disabled` or `Optional` and allowed by `pg_hba.conf`).
- `prefer` / `allow`: negotiates TLS when configured, otherwise falls back to plaintext.
- `require`: negotiates encrypted TLS connection (fails when server TLS is disabled).
- `verify-ca` / `verify-full`: negotiates TLS and validates server certificate chain (and hostname/SAN for `verify-full`).

## 7. Non-goals

- GSSAPI encryption (`GSSENCRequest`) remains unsupported (`N`).
- Direct TLS negotiation without `SSLRequest` (PostgreSQL 17+ `sslnegotiation=direct` with ALPN `postgresql`) is not implemented yet.
- `pg_hba.conf` `cert` authentication method remains `0A000` (`HBA-METHOD`).
