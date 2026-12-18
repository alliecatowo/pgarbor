# Security Policy

## Supported versions

PGArbor is pre-release software. Security fixes land on `main` and ship in the next
pre-release; only the most recent pre-release and current `main` are supported.
There is no LTS branch and no backport policy yet.

## Reporting a vulnerability

**Please do not open a public issue for a security vulnerability.** Report it
privately through [GitHub Security Advisories](https://github.com/alliecatowo/pgarbor/security/advisories/new)
("Report a vulnerability" under the Security tab). If that is not workable for you,
email me@allisons.dev.

Please include:

- what you found and why you think it is a security issue;
- steps to reproduce or a proof of concept;
- the version or commit you tested (the release tag, or the commit SHA if you built from source) and your platform;
- whether you know of it being public or exploited.

You should get an acknowledgement within a few days. This is a single-maintainer
project, so fix timelines depend on severity and complexity; you will be kept
informed and credited in the advisory unless you prefer otherwise.

## Scope

In scope: the PGArbor engine, storage format, wire server, CLI, bindings and WebAssembly build — for example memory-safety issues, crashes from crafted SQL, `.pga` files or wire messages, authentication or privilege bypasses in the wire server, and data corruption. PGArbor is pre-alpha: keep the wire server off untrusted networks. Known PostgreSQL incompatibilities are ordinary bugs, not security issues.
