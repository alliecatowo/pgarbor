# WIRE-14 · client certificates

This amends architecture §12, WIRE-13 and the wire and CLI contracts for [#235](https://github.com/alliecatowo/pgarbor/issues/235).

- `ServerConfig::require_mutual_tls(cert, key, minimum, ca, policy)` extends required TLS with a dedicated PEM trust bundle. Startup builds a rustls WebPkiClientVerifier before binding. Failure leaves the required identity unset and validation fails. Authentication applies to all branches on the listener.
- `ClientCert::VerifyCa` requires a client certificate verified by rustls at handshake. `VerifyFull` additionally parses the verified leaf with x509-parser and compares its single nonempty subject common name exactly to the startup role. No issuer, SAN or role map fallback. A role mismatch returns FATAL 28000 before a password challenge.
- `AuthPolicy::Cert` requires VerifyFull and selects `AuthMethod::Cert` without a password challenge. Session creation checks role existence and LOGIN. Password, MD5 and SCRAM retain their own challenges with either client policy. Auto and Trust cannot be combined with client verification.
- `serve` and `branch serve` accept `--auth cert` or an explicit password method with `--clientcert verify-ca|verify-full`. Both require `-c ssl=on -c ssl_ca_file=PATH`. A CA file without an explicit client policy is refused. Restart for rotation. Default listeners are unchanged.
- HBA rules, role maps, CRLs, channel binding and TLS statistics remain open. Run `mise run wire-tls` for PostgreSQL 18.7 psql and Node pg coverage. No oracle changes.
