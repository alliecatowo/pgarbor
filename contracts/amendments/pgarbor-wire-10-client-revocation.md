# WIRE-16 · client certificate revocation

This amends WIRE-14 and the wire and CLI contracts for [#235](https://github.com/alliecatowo/pgarbor/issues/235).

- `ServerConfig::require_mutual_tls_with_crl(cert, key, minimum, ca, policy, crl)` extends required mutual TLS. `serve` and `branch serve` accept `-c ssl_crl_file=PATH` only with a client certificate policy and its required TLS settings. Relative paths use the working directory. Sessions report the configured file. Without this option revocation checking remains off.
- Before binding, load a PEM bundle of current X.509 CRLs. Require at least one list and a future nextUpdate for each. Reject duplicate DER issuer names to avoid ambiguous ordering. Errors leave the required TLS identity unset.
- The [rustls client verifier](https://docs.rs/rustls/0.23.49/rustls/server/struct.ClientCertVerifierBuilder.html) checks signatures and revocation for the client chain up to its trust anchor during the handshake. Reject unknown status and enforce expiration. Disable session caching and TLS 1.3 tickets on CRL listeners to require fresh checks.
- Restart for rotation. No live reload, CRL directory, distribution point fetch or automatic termination of established sessions on list expiry.
- Run `mise run wire-tls` for disposable CA, revocation, TLS negotiation, password, branch and client checks. No oracle changes.
