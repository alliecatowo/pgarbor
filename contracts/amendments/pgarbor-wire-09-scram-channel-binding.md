# WIRE-15 · SCRAM channel binding

This amends architecture §12 and the wire authentication contract for [#235](https://github.com/alliecatowo/pgarbor/issues/235).

- A TLS identity caches the [tls-server-end-point](https://www.rfc-editor.org/rfc/rfc5929#section-4) digest of its single configured DER server leaf at startup. Use the signature digest for supported RSA and ECDSA signatures, reading RSA-PSS parameters when applicable. MD5 and SHA-1 RSA signatures select SHA-256 for binding. An unrecognized signature leaves binding unavailable.
- Only a TLS stream with a known endpoint offers SCRAM-SHA-256-PLUS before SCRAM-SHA-256. Reject any selection outside the offer. A cleartext transport offers ordinary SCRAM only. Existing mock exchanges, verifier handling, and client certificate checks remain in force.
- Enforce [GS2 flag agreement](https://www.rfc-editor.org/rfc/rfc5802#section-6). PLUS requires the exact header `p=tls-server-end-point,,` and the final decoded binding must contain that header followed by the leaf digest. Ordinary SCRAM accepts `n,,` and accepts `y,,` only when PLUS was unavailable. The proof covers the original final message without its proof field.
- Verify with wire unit tests and `mise run wire-tls` using psql 18.7 and Node pg. No SQL oracle changes.
