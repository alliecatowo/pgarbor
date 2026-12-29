# Amendment: CLI dynamic masking config and asymmetric OIDC files

Date: 2026-12-29
Status: Accepted (Wave 47, Lane D)
Scope: `pgarbor-cli` (`cli.rs`, `serve_runtime.rs`, `cmd/serve.rs`, `cmd/postgres_front.rs`)

## 1. `--masking-config` / `PGARBOR_MASKING_CONFIG`

`pgarbor serve` and `pgarbor branch serve` accept an optional `--masking-config <FILE>` flag,
falling back to the `PGARBOR_MASKING_CONFIG` environment variable when the flag is omitted. The
drop-in `postgres` front-end honors `PGARBOR_MASKING_CONFIG`.

Because `pgarbor-cli` does not enable `clap`'s `env` feature, the environment fallback is read
explicitly in `serve_runtime.rs`.

### 1.1 Safe file loading

Config and credential files (`PGARBOR_MASKING_CONFIG` / `--masking-config`,
`PGARBOR_OIDC_HS256_SECRET_FILE`, `PGARBOR_OIDC_JWKS_FILE`, and `PGARBOR_OIDC_PUBLIC_KEY_FILE`) are
opened with:

- Unix: `O_RDONLY | O_NOFOLLOW | O_NONBLOCK` (refusing symlinks and avoiding FIFO hangs).
- Non-Unix: `symlink_metadata` check rejecting symlinks before opening.
- `metadata().is_file()` check rejecting directories, sockets, FIFOs, and device nodes.
- Hard byte-size limits: 64 KiB for `PGARBOR_OIDC_HS256_SECRET_FILE` and
  `PGARBOR_OIDC_PUBLIC_KEY_FILE`; 1 MiB for `PGARBOR_OIDC_JWKS_FILE` and masking TOML files.

### 1.2 TOML schema

Parsed with the already-vendored `toml_edit` crate:

```toml
salt = "deployment-secret-salt" # required (non-empty) when any rule is keyed

[[rules]]
schema = "public"               # optional, defaults to "public"; must be non-empty if present
table = "users"                 # required, non-empty
column = "email"                # required, non-empty
rule = "salted_email"           # required; see supported values below
exempt_roles = ["admin"]        # optional string array
exempt_branches = ["staging"]   # optional string array
```

Supported `rule` values match `pgarbor::MaskRule` (case-insensitive snake_case):

- Unkeyed: `keep`, `redact`, `nullify`, `email`, `phone`, `last4`, `sha256_hash`
- Keyed (require non-empty `salt`): `salted_email`, `salted_phone`, `salted_hash`, `fake_name`

Unknown rule names (including `zero` and `constant`, which are not variants of
`pgarbor::MaskRule`), unknown top-level keys, and unknown `[[rules]]` keys are rejected so
misconfigurations fail closed.

The parsed policy installs a `pgarbor_wire::config::ServerMasking { registry, salt }` into
`ServerConfig::masking`.

## 2. Asymmetric OIDC key files

`serve_runtime::parse_oidc_from` accepts two asymmetric credential environment variables alongside
the existing HS256 options:

- `PGARBOR_OIDC_JWKS_FILE`: RFC 7517 JWKS JSON document loaded via
  `AsymmetricVerifier::from_jwks_json(&bytes, kid)`.
- `PGARBOR_OIDC_PUBLIC_KEY_FILE`: PEM SPKI or X.509 certificate loaded via
  `AsymmetricVerifier::from_pem(&bytes, kid)`.

Exactly one of the five credential sources (`PGARBOR_OIDC_HS256_SECRET_FILE`,
`PGARBOR_OIDC_HS256_SECRET_ENV`, `PGARBOR_OIDC_HS256_SECRET`, `PGARBOR_OIDC_JWKS_FILE`,
`PGARBOR_OIDC_PUBLIC_KEY_FILE`) must be configured; specifying more than one or none is refused.
`PGARBOR_OIDC_KID`, when present, is trimmed and rejected if blank.
