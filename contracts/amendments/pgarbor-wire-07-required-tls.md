# WIRE-13 · encrypted TCP listeners

This amends architecture §12 and the wire and CLI contracts for [#235](https://github.com/alliecatowo/pgarbor/issues/235). The default listener remains unchanged.

- `ServerConfig::require_tls(cert, key, minimum)` selects `TlsPolicy::Required` and loads a reusable `tls_identity` before bind. Configuration failure leaves the policy required without an identity so validation fails. Unix listeners and wire transcripts are incompatible with this policy. Non-loopback and authentication checks still apply.
- The wire crate uses synchronous rustls with the AWS-LC provider. The server accepts TLS 1.2 and 1.3 by default or only 1.3. One connection thread drives the shared TLS state of both I/O handles. The registry retains an independent socket handle for shutdown.
- The required listener accepts an optional GSS probe (declined), then SSLRequest (accepted), or a direct handshake with PostgreSQL ALPN. The initial exchange consumes the startup time budget. Plaintext startup and cancellation close before authentication. Additional encryption negotiation inside TLS is a protocol error. The disabled listener continues to decline both probes.
- `serve` and `branch serve` accept `-c ssl=on`, `ssl_cert_file`, `ssl_key_file` and `ssl_min_protocol_version`. Enabling TLS requires encryption for every connection. This differs from PostgreSQL's mixed listener. Restart to rotate the identity. Existing authentication methods remain in force.
- The required listener advertises `sslmode=verify-full`. The control socket adds `tls_required: true` to successful encrypted listener leases. Missing means the legacy plaintext mode. Reusing a listener through `branch exec` inherits its mode. A standalone temporary listener remains on plaintext loopback.
- The encrypted session reports its effective settings and rustls library. Client certificate authentication, channel binding, HBA matching, TLS statistics and the sslinfo extension remain open. A server certificate alone does not authorize a client.
- Run `mise run wire-tls` for the PostgreSQL 18.7 psql and Node pg acceptance checks. No SQL oracle results change.
