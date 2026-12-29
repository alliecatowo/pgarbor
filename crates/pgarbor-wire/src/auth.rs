//! Authentication (lease WIR-10). PG: `libpq/auth.c` (`ClientAuthentication`, `CheckPWChallengeAuth`,
//! `CheckPasswordAuth`, `CheckMD5Auth`), `libpq/auth-scram.c`, `libpq/crypt.c`
//! (`get_role_password`, `md5_crypt_verify`, `plain_crypt_verify`).
//!
//! [`authenticate`] runs the whole authentication exchange for one connection and, on success,
//! sends `AuthenticationOk` (flushed). Nothing else is sent: ParameterStatus/BackendKeyData/ReadyForQuery
//! come later from `connection.rs`.
//!
//! ## Method selection ([`choose_method`])
//! Looks up `Database::role_auth(branch, user)` (`Ok(None)` = unknown role; an `Err` is sent as FATAL).
//! With `peer.is_local()` = Unix socket or loopback TCP:
//! | policy | unknown role | role without verifier | role with verifier |
//! |---|---|---|---|
//! | `Cert` | `Cert` | `Cert` | `Cert` |
//! | `Trust` | `Trust` | `Trust` | `Trust` |
//! | `Auto` | `Trust` | `Trust` | by verifier type: `SCRAM-SHA-256$` -> `Scram`, `md5` + 32 hex -> `Md5` |
//! | `Password` | `Cleartext` | `Cleartext` | `Cleartext` |
//! | `Md5` | `Md5` | `Md5` | SCRAM verifier -> `Scram`, else `Md5` |
//! | `ScramSha256` | `Scram` | `Scram` | `Scram` (md5 verifier -> challenge runs, then fails 28P01) |
//! `Trust` for an unknown role does not fail here: the session connect reports `28000 role "x" does
//! not exist` (PG does the same under trust). Non-local peers: `Trust`/`Auto`-without-verifier are
//! refused with FATAL `28000` `no pg_hba.conf entry for host "<ip>", user "<user>", database "<db>",
//! no encryption`.
//!
//! ## Exchanges
//! * `Cert`: require a verified client leaf with one matching CN before method selection.
//!   Session creation still checks role existence and LOGIN.
//! * `Trust`: send AuthenticationOk.
//! * `Cleartext`: send `AuthenticationCleartextPassword`, flush, read ONE `p` frame (`io.poll_raw`,
//!   timeout = remaining startup time), `frontend::parse_password`. Compare with the stored verifier:
//!   md5 verifier -> `md5_verifier(password, user) == stored`; SCRAM verifier -> recompute
//!   StoredKey via PBKDF2 and compare in constant time (`scram::make_verifier` with the stored salt and
//!   iterations, compare the `StoredKey`/`ServerKey` parts). No verifier -> failure.
//! * `Md5`: random 4-byte salt (`rand::fill`), send `AuthenticationMD5Password{salt}`, read the `p`
//!   frame (`md5` + 32 hex + NUL), expected = `"md5" + hex(md5(hex_part_of_stored_md5_verifier + salt))`
//!   where the stored verifier is `"md5" + hex(md5(password + user))`. Constant-time compare.
//! * `Scram`: offer SCRAM-SHA-256 (PLUS first on supported TLS connections), read the `p` frame as SASLInitialResponse
//!   (`frontend::parse_sasl_initial`): unknown mechanism -> FATAL `28000` `client selected an invalid
//!   SASL authentication mechanism`; `ScramServer::client_first` -> send
//!   `AuthenticationSaslContinue{server_first}`; read the next `p` frame (SASLResponse = raw body, must
//!   be UTF-8) -> `client_final`; `Authenticated{server_final}` -> send
//!   `AuthenticationSaslFinal{server_final}` then `AuthenticationOk`. For unknown roles or roles without a
//!   SCRAM verifier use `scram::mock_verifier(&shared.mock_secret, user)` with `mock = true`.
//! * every challenge is flushed before the blocking read.
//!
//! ## Failure
//! Wrong password / mock exchange / md5 verifier under SCRAM / `valid_until` in the past /
//! no verifier: FATAL `28P01` `password authentication failed for user "<user>"` (no DETAIL to the
//! client; PG logs the detail server-side only). Wrong message type where a password response is
//! expected: FATAL `08P01` `expected password response, got message type <tag as decimal>`. EOF
//! during auth: `WireError::Closed`. After success the caller (`connection.rs`) creates the session;
//! role-level checks (`can_login`, unknown role under trust) are the session's job (28000).
#[path = "oidc.rs"]
pub mod oidc;

use pgarbor::RoleAuth;
use pgarbor_common::{PgError, Result, Severity, SqlState};

use crate::config::AuthPolicy;
use crate::backend::Backend;
use crate::conn_io::ConnIo;
use crate::error::{WireError, WireResult};
use crate::framing::{Frame, Polled};
use crate::shared::Shared;
use crate::startup_flow::StartupInfo;
use crate::transport::PeerInfo;
use md5::{Digest, Md5};

/// The challenge actually used for this connection.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    Cert,
    Trust,
    Cleartext,
    Md5,
    Scram,
    Oidc,
}

/// Pick the method (module docs table) or refuse the connection (`28000` pg_hba-style message).
pub fn choose_method(
    policy: AuthPolicy,
    role: Option<&RoleAuth>,
    peer: &PeerInfo,
    user: &str,
    database: &str,
) -> Result<AuthMethod> {
    choose_method_with_tls(policy, role, peer, user, database, false)
}

fn choose_method_with_tls(
    policy: AuthPolicy,
    role: Option<&RoleAuth>,
    peer: &PeerInfo,
    user: &str,
    database: &str,
    encrypted: bool,
) -> Result<AuthMethod> {
    let verifier = role.and_then(|r| r.password_verifier.as_deref());
    let scram = verifier.is_some_and(|v| v.starts_with("SCRAM-SHA-256$"));
    let md5 = verifier.is_some_and(valid_md5_verifier);
    let method = match policy {
        AuthPolicy::Trust => AuthMethod::Trust,
        AuthPolicy::Cert => AuthMethod::Cert,
        AuthPolicy::Oidc => AuthMethod::Oidc,
        AuthPolicy::Password => AuthMethod::Cleartext,
        AuthPolicy::Md5 => if scram { AuthMethod::Scram } else { AuthMethod::Md5 },
        AuthPolicy::ScramSha256 => AuthMethod::Scram,
        AuthPolicy::Auto => match (peer.is_local(), verifier) {
            (true, None) => AuthMethod::Trust,
            (true, Some("")) => AuthMethod::Trust,
            (true, Some(_)) if scram => AuthMethod::Scram,
            (true, Some(_)) if md5 => AuthMethod::Md5,
            (true, Some(_)) => AuthMethod::Trust,
            (false, Some(_)) if scram => AuthMethod::Scram,
            (false, Some(_)) if md5 => AuthMethod::Md5,
            (false, _) => return Err(pg_hba_error(peer, user, database, encrypted)),
        },
    };
    Ok(method)
}

/// `"md5" + hex(md5(password || user))` - the legacy stored form.
pub fn md5_verifier(password: &str, user: &str) -> Result<String> {
    let mut h = Md5::new();
    h.update(password.as_bytes());
    h.update(user.as_bytes());
    Ok(format!("md5{}", hex(&h.finalize())))
}

/// The md5 response a client must send: `"md5" + hex(md5(hex_inner || salt))`, where `hex_inner` is the
/// 32 hex characters after the `md5` prefix of the stored verifier.
pub fn md5_response(stored_verifier: &str, salt: &[u8; 4]) -> Result<String> {
    if !valid_md5_verifier(stored_verifier) {
        return Err(PgError::new(SqlState::INVALID_PASSWORD, "invalid MD5 password verifier"));
    }
    let mut h = Md5::new();
    h.update(&stored_verifier.as_bytes()[3..]);
    h.update(salt);
    Ok(format!("md5{}", hex(&h.finalize())))
}

/// Verify a plaintext password against a stored verifier (md5 or SCRAM) for `AuthMethod::Cleartext`.
pub fn verify_plain_password(stored_verifier: &str, user: &str, password: &str) -> Result<bool> {
    if valid_md5_verifier(stored_verifier) {
        let candidate = md5_verifier(password, user)?;
        return Ok(constant_time_eq(candidate.as_bytes(), stored_verifier.as_bytes()));
    }
    if let Some(v) = crate::scram::parse_verifier(stored_verifier)? {
        let candidate = crate::scram::make_verifier(password, &v.salt, v.iterations)?;
        if let Some(c) = crate::scram::parse_verifier(&candidate)? {
            return Ok(constant_time_eq(&c.stored_key, &v.stored_key)
                & constant_time_eq(&c.server_key, &v.server_key));
        }
    }
    Ok(false)
}

/// Run the exchange (module docs). `deadline` bounds every password read.
pub fn authenticate(
    io: &mut ConnIo,
    shared: &Shared,
    startup: &StartupInfo,
    deadline: std::time::Instant,
) -> WireResult<()> {
    let encrypted = matches!(io.reader.stream(), crate::transport::Stream::Tls { .. });
    let is_replication = startup.replication != crate::repl_proto::ReplicationMode::False;
    // Authenticate against the routed branch when it already exists; fall back to the server's
    // base branch otherwise so unauthenticated peers cannot enumerate or create branches.
    let auth_branch = match startup.requested_branch.as_deref() {
        Some(name) => match shared.db.engine().branches().get(&pgarbor::BranchRef::name(name)) {
            Ok(rec) => pgarbor::BranchRef::id(rec.id),
            Err(e) if e.sqlstate.code() == "42704" => shared.config.branch_ref(),
            Err(e) => return send_fatal(io, e),
        },
        None => shared.config.branch_ref(),
    };
    let (policy, client, auth_map) = if let Some(hba_lock) = &shared.config.hba {
        let rules = hba_lock.read().unwrap_or_else(|e| e.into_inner()).clone();
        let role_groups = if rules.has_group_selectors() {
            load_role_membership(shared, &auth_branch, &startup.user)
        } else {
            None
        };
        let selected = rules.select_match(
            io.peer(),
            encrypted,
            &startup.database,
            &startup.user,
            is_replication,
            |group| role_groups.as_ref().is_some_and(|g| g.is_member_of(group)),
        );
        match selected {
            Ok(sel) => {
                let map = sel.map.map(|name| (rules.ident_maps().cloned(), name));
                (sel.policy, sel.client, map)
            }
            Err(error) => return send_fatal(io, error),
        }
    } else {
        (
            shared.config.auth,
            shared.config.tls_identity.as_ref().and_then(|identity| identity.client_policy()),
            None,
        )
    };
    if policy == AuthPolicy::Cert && client != Some(crate::tls::ClientCert::VerifyFull) {
        return send_fatal(io, PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
            format!("certificate authentication failed for user \"{}\"", startup.user)));
    }
    if policy == AuthPolicy::Oidc {
        if !encrypted && !io.peer().is_unix {
            return send_fatal(io, PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                "oidc authentication requires TLS or local Unix socket"));
        }
        if shared.config.oidc.is_none() {
            return send_fatal(io, PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                "oidc authentication is not configured"));
        }
    }
    if let Some(client_policy) = client {
        let permitted = match (policy, &auth_map, client_policy) {
            (AuthPolicy::Cert, Some((maps, map_name)), crate::tls::ClientCert::VerifyFull) => {
                extract_client_cn(io.reader.stream())
                    .zip(maps.as_ref())
                    .is_some_and(|(cn, maps)| maps.allows(map_name, &cn, &startup.user))
            }
            _ => crate::tls::permits_role(io.reader.stream(), client_policy, &startup.user),
        };
        if !permitted {
            return send_fatal(io, PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                format!("certificate authentication failed for user \"{}\"", startup.user)));
        }
    }
    let role = match shared.db.role_auth_on(&auth_branch, &startup.user) {
        Ok(r) => r,
        Err(e) => return send_fatal(io, e),
    };
    let method = match choose_method_with_tls(policy, role.as_ref(), io.peer(), &startup.user, &startup.database, encrypted) {
        Ok(m) => m,
        Err(e) => return send_fatal(io, e),
    };
    let verifier = role.as_ref().and_then(|r| r.password_verifier.as_deref());
    let expired = role.as_ref().and_then(|r| r.valid_until).is_some_and(|v| {
        const PG_EPOCH_UNIX_MICROS: i64 = 946_684_800_000_000;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        v < now.saturating_sub(PG_EPOCH_UNIX_MICROS)
    });
    let mut authenticated = false;
    let result: WireResult<bool> = (|| {
        match method {
            // As with trust, session creation checks role existence and LOGIN.
            // Certificate authentication skips the password challenge.
            AuthMethod::Cert => authenticated = true,
            AuthMethod::Trust => authenticated = true,
            AuthMethod::Cleartext => {
                io.send_flush(&Backend::AuthenticationCleartextPassword)?;
                let body = read_password(io, deadline)?;
                let password = crate::frontend::parse_password(&body).map_err(WireError::Pg)?;
                authenticated = !expired && match verifier {
                    Some(v) => verify_plain_password(v, &startup.user, &password).map_err(WireError::Pg)?,
                    None => false,
                };
            }
            AuthMethod::Oidc => {
                let Some(oidc) = shared.config.oidc.as_ref() else {
                    return Err(WireError::fatal(PgError::new(
                        SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                        "oidc authentication is not configured",
                    )));
                };
                io.send_flush(&Backend::AuthenticationCleartextPassword)?;
                let body = read_password(io, deadline)?;
                let token = crate::frontend::parse_password(&body).map_err(WireError::Pg)?;
                authenticated = !expired
                    && role.is_some()
                    && match oidc.verify_identity_now(&token) {
                        Ok((_claims, claimed_identity)) => {
                            let mapped = match &auth_map {
                                Some((maps, map_name)) => maps
                                    .as_ref()
                                    .is_some_and(|m| m.allows(map_name, &claimed_identity, &startup.user)),
                                None => claimed_identity == startup.user,
                            };
                            mapped && oidc.check_allowed_role(&startup.user).is_ok()
                        }
                        Err(_) => false,
                    };
            }
            AuthMethod::Md5 => {
                let mut salt = [0u8; 4];
                rand::fill(&mut salt);
                io.send_flush(&Backend::AuthenticationMd5Password { salt })?;
                let body = read_password(io, deadline)?;
                let response = crate::frontend::parse_password(&body).map_err(WireError::Pg)?;
                let expected = match verifier.filter(|v| valid_md5_verifier(v)) {
                    Some(v) => Some(md5_response(v, &salt).map_err(WireError::Pg)?),
                    None => None,
                };
                authenticated = !expired && expected.as_ref().is_some_and(|e| constant_time_eq(e.as_bytes(), response.as_bytes()));
            }
            AuthMethod::Scram => {
                use crate::consts::{SASL_SCRAM_SHA_256, SASL_SCRAM_SHA_256_PLUS};
                use crate::scram::ChannelBinding;
                let endpoint = shared.config.tls_identity.as_ref()
                    .and_then(|identity| identity.channel_binding(io.reader.stream()));
                let mut mechanisms = Vec::new();
                if endpoint.is_some() { mechanisms.push(SASL_SCRAM_SHA_256_PLUS.to_owned()); }
                mechanisms.push(SASL_SCRAM_SHA_256.to_owned());
                io.send_flush(&Backend::AuthenticationSasl { mechanisms })?;
                let initial = read_password(io, deadline)?;
                let (mechanism, first) = crate::frontend::parse_sasl_initial(&initial).map_err(WireError::Pg)?;
                let binding = match (mechanism.as_str(), endpoint) {
                    (SASL_SCRAM_SHA_256_PLUS, Some(hash)) => ChannelBinding::Plus(hash),
                    (SASL_SCRAM_SHA_256, Some(_)) => ChannelBinding::Offered,
                    (SASL_SCRAM_SHA_256, None) => ChannelBinding::Unavailable,
                    _ => return Err(WireError::fatal(PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                        "client selected an invalid SASL authentication mechanism"))),
                };
                let mock = verifier.and_then(|v| crate::scram::parse_verifier(v).ok().flatten()).is_none();
                let parsed = if mock { None } else { verifier.and_then(|v| crate::scram::parse_verifier(v).ok().flatten()) };
                let scram_verifier = match parsed {
                    Some(v) => v,
                    None => crate::scram::mock_verifier(&shared.mock_secret, &startup.user).map_err(WireError::Pg)?,
                };
                let mut server = crate::scram::ScramServer::new(scram_verifier, mock || expired);
                server.binding = binding;
                let first = first.ok_or_else(|| WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION, "malformed SCRAM message")))?;
                let first = std::str::from_utf8(&first).map_err(|_| WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION, "malformed SCRAM message")))?;
                let server_first = server.client_first(first).map_err(WireError::fatal)?;
                io.send_flush(&Backend::AuthenticationSaslContinue { data: server_first.into_bytes() })?;
                let final_body = read_password(io, deadline)?;
                let final_msg = std::str::from_utf8(&final_body).map_err(|_| WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION, "malformed SCRAM message")))?;
                match server.client_final(final_msg).map_err(WireError::fatal)? {
                    crate::scram::ScramOutcome::Authenticated { server_final } => {
                        io.send_flush(&Backend::AuthenticationSaslFinal { data: server_final.into_bytes() })?;
                        authenticated = true;
                    }
                    crate::scram::ScramOutcome::Failed => authenticated = false,
                }
            }
        }
        Ok(authenticated)
    })();
    match result {
        Err(WireError::Pg(e)) => send_fatal(io, e),
        Err(e) => Err(e),
        Ok(true) => io.send_flush(&Backend::AuthenticationOk),
        Ok(false) => send_fatal(io, password_failure(&startup.user)),
    }
}

struct RoleMembership {
    snapshot: pgarbor_catalog::snapshot::CatalogSnapshot,
    graph: pgarbor_catalog::acl::RoleGraph,
    user_oid: pgarbor_common::Oid,
}

impl RoleMembership {
    fn is_member_of(&self, group_name: &str) -> bool {
        let Some(group) = self.snapshot.role_by_name(group_name) else {
            return false;
        };
        self.graph.is_member_of_role(self.user_oid, group.oid).unwrap_or(false)
    }
}

fn load_role_membership(
    shared: &Shared,
    branch: &pgarbor::BranchRef,
    user: &str,
) -> Option<RoleMembership> {
    const POSTGRES_DB_OID: pgarbor_common::Oid = 5;
    let engine = shared.db.engine();
    let rec = engine.branches().get(branch).ok()?;
    let head = engine.branch_head(&rec.id, POSTGRES_DB_OID).ok()?;
    if !pgarbor_catalog::persist::is_bootstrapped(&head.tree).ok()? {
        return None;
    }
    let data = pgarbor_catalog::persist::load_data(&head.tree).ok()?;
    let snapshot = pgarbor_catalog::snapshot::CatalogSnapshot::build(
        pgarbor_catalog::persist::CatalogVersion::ZERO,
        data,
    )
    .ok()?;
    let user_oid = snapshot.role_by_name(user)?.oid;
    let graph = pgarbor_catalog::acl::RoleGraph::build(&snapshot, POSTGRES_DB_OID).ok()?;
    Some(RoleMembership { snapshot, graph, user_oid })
}

fn extract_client_cn(stream: &crate::transport::Stream) -> Option<String> {
    let crate::transport::Stream::Tls { state, .. } = stream else {
        return None;
    };
    let session = state.lock().ok()?;
    let leaf = session.peer_certificates().and_then(|chain| chain.first())?;
    let ([], cert) = x509_parser::parse_x509_certificate(leaf.as_ref()).ok()? else {
        return None;
    };
    let mut names = cert.subject().iter_common_name();
    let cn = names.next().and_then(|attr| attr.as_str().ok())?;
    if cn.is_empty() || names.next().is_some() {
        return None;
    }
    Some(cn.to_owned())
}

fn valid_md5_verifier(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 35 && &b[..3] == b"md5" && b[3..].iter().all(u8::is_ascii_hexdigit)
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes { out.push(HEX[(b >> 4) as usize] as char); out.push(HEX[(b & 15) as usize] as char); }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let n = a.len().max(b.len());
    for i in 0..n { diff |= usize::from(*a.get(i).unwrap_or(&0) ^ *b.get(i).unwrap_or(&0)); }
    diff == 0
}

fn pg_hba_error(peer: &PeerInfo, user: &str, database: &str, encrypted: bool) -> PgError {
    let host = peer.addr.map(|a| a.ip().to_string()).unwrap_or_else(|| "local".to_string());
    let encryption = if encrypted { "SSL encryption" } else { "no encryption" };
    PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
        format!("no pg_hba.conf entry for host \"{host}\", user \"{user}\", database \"{database}\", {encryption}"))
        .with_severity(Severity::Fatal)
}

fn password_failure(user: &str) -> PgError {
    PgError::new(SqlState::INVALID_PASSWORD, format!("password authentication failed for user \"{user}\""))
        .with_severity(Severity::Fatal)
}

fn send_fatal<T>(io: &mut ConnIo, err: PgError) -> WireResult<T> {
    let err = err.with_severity(Severity::Fatal);
    io.send_flush(&crate::error_fields::error_message(&err))?;
    Err(WireError::Pg(err))
}

fn read_password(io: &mut ConnIo, deadline: std::time::Instant) -> WireResult<Vec<u8>> {
    if deadline.saturating_duration_since(std::time::Instant::now()).is_zero() {
        return Err(WireError::fatal(PgError::new(SqlState::QUERY_CANCELED, "canceling authentication due to timeout")));
    }
    match io.poll_raw_deadline(deadline)? {
        Polled::TimedOut => Err(WireError::fatal(PgError::new(SqlState::QUERY_CANCELED, "canceling authentication due to timeout"))),
        Polled::Eof => Err(WireError::Closed),
        Polled::Ready(Frame { tag: b'p', body }) => Ok(body),
        Polled::Ready(Frame { tag, .. }) => Err(WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION,
            format!("expected password response, got message type {}", tag as u32)))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_verifier_and_challenge_follow_postgres_formula() {
        assert_eq!(md5_verifier("secret", "postgres").unwrap(), "md553f48b7c4b76a86ce72276c5755f217d");
        let stored = md5_verifier("secret", "postgres").unwrap();
        let salt = [1, 2, 3, 4];
        let response = md5_response(&stored, &salt).unwrap();
        let mut inner = Md5::new();
        inner.update(b"secretpostgres");
        let inner = hex(&inner.finalize());
        let mut outer = Md5::new();
        outer.update(inner.as_bytes());
        outer.update(salt);
        assert_eq!(response, format!("md5{}", hex(&outer.finalize())));
        assert!(verify_plain_password(&stored, "postgres", "secret").unwrap());
        assert!(!verify_plain_password(&stored, "postgres", "wrong").unwrap());
    }

    #[test]
    fn trust_method_and_nonlocal_auto_refusal() {
        let local = PeerInfo { addr: Some("127.0.0.1:5432".parse().unwrap()), is_unix: false };
        assert_eq!(choose_method(AuthPolicy::Auto, None, &local, "u", "d").unwrap(), AuthMethod::Trust);
        let remote = PeerInfo { addr: Some("192.0.2.1:5432".parse().unwrap()), is_unix: false };
        let e = choose_method(AuthPolicy::Auto, None, &remote, "u", "d").unwrap_err();
        assert_eq!(e.sqlstate, SqlState::INVALID_AUTHORIZATION_SPECIFICATION);
        assert!(e.message.contains("no pg_hba.conf entry"));
        // Explicit Trust policy is allowed for non-local peers (e.g. selected by pg_hba.conf).
        assert_eq!(choose_method(AuthPolicy::Trust, None, &remote, "u", "d").unwrap(), AuthMethod::Trust);
        let e_tls = choose_method_with_tls(AuthPolicy::Auto, None, &remote, "u", "d", true).unwrap_err();
        assert!(e_tls.message.contains("SSL encryption"), "got: {}", e_tls.message);
    }

    #[test]
    fn read_password_with_expired_deadline_times_out_immediately() {
        let (server, _client) = crate::transport::scripted(Vec::new());
        let cfg = crate::config::ServerConfig::loopback("main");
        let mut io = ConnIo::new(server, 1, &cfg).expect("conn_io");
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let err = read_password(&mut io, past).unwrap_err();
        match err {
            WireError::Pg(pg) => assert_eq!(pg.sqlstate.code(), "57014"),
            other => panic!("expected 57014 timeout error, got {other:?}"),
        }
    }

    #[test]
    fn load_role_membership_resolves_transitive_groups() {
        let db = pgarbor::Database::in_memory().expect("db");
        {
            let mut s = db.session("main", Default::default()).expect("seed session");
            s.simple_query(
                "CREATE ROLE base_grp; \
                 CREATE ROLE mid_grp IN ROLE base_grp; \
                 CREATE ROLE alice LOGIN IN ROLE mid_grp; \
                 CREATE ROLE bob LOGIN;",
            )
            .expect("create roles");
            s.close();
        }
        let shared = crate::shared::Shared::new(db, crate::config::ServerConfig::loopback("main"));
        let branch = shared.config.branch_ref();
        let alice = load_role_membership(&shared, &branch, "alice").expect("alice membership");
        assert!(alice.is_member_of("mid_grp"));
        assert!(alice.is_member_of("base_grp"));
        assert!(!alice.is_member_of("nonexistent"));
        let bob = load_role_membership(&shared, &branch, "bob").expect("bob membership");
        assert!(!bob.is_member_of("base_grp"));
        assert!(load_role_membership(&shared, &branch, "no_such_user").is_none());
    }
}
