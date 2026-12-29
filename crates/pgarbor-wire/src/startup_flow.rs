//! Connection startup negotiation (lease WIR-08). PG: `postmaster/postmaster.c`
//! `ProcessStartupPacket`, `BackendInitialize`; `protocol.sgml` "Start-up", "Protocol Versions".
//!
//! [`negotiate`] drives the untagged phase on a fresh [`ConnIo`] until the connection either
//! proceeds to authentication, is a finished CancelRequest, or must be dropped.
//!
//! ## Algorithm
//! Loop (at most 3 iterations: SSLRequest, GSSENCRequest, then the real packet):
//! 1. `io.poll_startup(Some(remaining))` where `remaining` = time left until `deadline`
//!    (`ServerConfig::startup_timeout` after accept). `TimedOut` -> FATAL `57014`
//!    `canceling authentication due to timeout`; `Eof` -> `Ok(Outcome::Dropped)` (port scanners,
//!    health checks; silent).
//! 2. `parse_startup_packet`. Errors are FATAL `08P01` and are sent before closing.
//! 3. `SslRequest` / `GssEncRequest`: when encryption is disabled, decline with
//!    `N`, then loop for the next packet. At most one SSLRequest and one GSSENCRequest are accepted;
//!    a repeat of either -> FATAL `08P01` `invalid startup packet layout`.
//! 4. `Cancel{pid, secret}`: `cancel::handle(&shared.db, pid, &secret)`, return
//!    `Outcome::CancelHandled` (caller closes, sends nothing).
//! 5. `Startup{major, minor, params}`:
//!    * `major != 3`: FATAL `0A000` `unsupported frontend protocol {major}.{minor}: server supports 3.0
//!      to 3.2`;
//!    * effective minor: `minor >= 2 -> 2`, else `0` (3.1 was never used; treat as 3.0);
//!    * unrecognized protocol options: every param named `_pq_.*` (we support none);
//!    * if `minor > 2` or `minor == 1` or any `_pq_.` option: send
//!      `NegotiateProtocolVersion{ newest_minor: effective_minor, unrecognized: [names] }` and flush
//!      (names exactly as received, in order);
//!    * `user`: last occurrence wins; missing/empty -> FATAL `28000` `no PostgreSQL user name specified
//!      in startup packet`; truncated to 63 bytes at a char boundary (NAMEDATALEN - 1);
//!    * `database`: last occurrence wins; missing/empty defaults to the resolved `user`;
//!      truncated to 63 bytes;
//!    * `application_name` (last wins; the full value is kept, the GUC layer validates it) ->
//!      `StartupInfo::application_name`;
//!    * `replication` present: `false`/`off`/`no`/`0` (case-insensitive) -> normal SQL session;
//!      `database` -> logical replication walsender (`ReplicationMode::Database`);
//!      physical modes (`true`/`on`/`yes`/`1`) -> FATAL `0A000` `replication connections are not supported`;
//!    * `options` (last wins) + remaining params + `ServerConfig::default_gucs` ->
//!      `options_parse::build_startup_gucs`;
//!    * `cancel_key_len = 4` when effective minor is 0 else `32` (`consts::CANCEL_KEY_LEN_*`).
//!
//! The returned [`StartupInfo`] feeds `auth` and `SessionOptions`. No ReadyForQuery is sent here.
use std::time::Instant;

use pgarbor::BranchRef;
use pgarbor_common::{BranchId, PgError, Severity, SqlState};

use crate::backend::Backend;
use crate::cancel;
use crate::conn_io::ConnIo;
use crate::consts::{CANCEL_KEY_LEN_3_0, CANCEL_KEY_LEN_3_2, NEWEST_MINOR};
use crate::error::{WireError, WireResult};
use crate::error_fields;
use crate::framing::Polled;
use crate::options_parse;
use crate::shared::Shared;
use crate::startup_packet::{parse_startup_packet, StartupPacket};
use crate::config::TlsPolicy;

/// Everything learned from the startup packet.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupInfo {
    pub user: String,
    pub database: String,
    pub application_name: String,
    /// Effective protocol minor (0 or 2).
    pub minor: u16,
    /// `SessionOptions::startup_gucs` (module docs of `options_parse`).
    pub startup_gucs: Vec<(String, String)>,
    /// `ServerConfig::command_line_gucs`.
    pub command_line_gucs: Vec<(String, String)>,
    /// 4 (protocol 3.0) or 32 (protocol 3.2).
    pub cancel_key_len: usize,
    /// Whether this connection requested logical replication mode (`replication=database`).
    pub replication: crate::repl_proto::ReplicationMode,
    /// Validated routed branch name requested by the client (`database@branch` or
    /// `-c pgarbor.branch=...`). Resolved and auto-created only after authentication.
    pub requested_branch: Option<String>,
}

/// What `negotiate` decided.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Continue with authentication.
    Proceed(StartupInfo),
    /// A CancelRequest was processed; close without a reply.
    CancelHandled,
    /// The peer disconnected before sending a startup message; close silently.
    Dropped,
}

/// Run the startup phase (module docs).
pub fn negotiate(io: &mut ConnIo, shared: &Shared, deadline: Instant) -> WireResult<Outcome> {
    negotiate_with_gss(io, shared, deadline, false)
}

/// Run the startup phase preserving whether `GSSENCRequest` was already answered during
/// optional TLS negotiation.
pub(crate) fn negotiate_with_gss(
    io: &mut ConnIo,
    shared: &Shared,
    deadline: Instant,
    already_saw_gss: bool,
) -> WireResult<Outcome> {
    let mut saw_ssl = matches!(io.reader.stream(), crate::transport::Stream::Tls { .. });
    let tls_ok = match shared.config.tls {
        TlsPolicy::Required => saw_ssl,
        TlsPolicy::Disabled => !saw_ssl,
        TlsPolicy::Optional => true,
    };
    if !tls_ok {
        return Err(WireError::Closed);
    }
    let mut saw_gss = saw_ssl || already_saw_gss;

    for _ in 0..3 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return send_fatal(io, authentication_timeout());
        }
        let body = match io.poll_startup_deadline(deadline) {
            Ok(Polled::Ready(body)) => body,
            Ok(Polled::Eof) => return Ok(Outcome::Dropped),
            Ok(Polled::TimedOut) => return send_fatal(io, authentication_timeout()),
            Err(WireError::Pg(err)) => return send_fatal(io, err),
            Err(err) => return Err(err),
        };
        let packet = match parse_startup_packet(&body) {
            Ok(packet) => packet,
            Err(err) => return send_fatal(io, err),
        };

        match packet {
            StartupPacket::SslRequest => {
                if saw_ssl {
                    return send_fatal(io, layout_error());
                }
                saw_ssl = true;
                io.write_ssl_answer(b'N')?;
            }
            StartupPacket::GssEncRequest => {
                if saw_gss {
                    return send_fatal(io, layout_error());
                }
                saw_gss = true;
                io.write_ssl_answer(b'N')?;
            }
            StartupPacket::Cancel { pid, secret } => {
                cancel::handle(&shared.db, pid, &secret);
                return Ok(Outcome::CancelHandled);
            }
            StartupPacket::Startup { major, minor, params } => {
                if major != 3 {
                    return send_fatal(io, PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("unsupported frontend protocol {major}.{minor}: server supports 3.0 to 3.2"),
                    ));
                }

                let effective_minor = if minor >= 2 { 2 } else { 0 };
                let unrecognized: Vec<String> = params.iter()
                    .filter(|(name, _)| name.starts_with("_pq_."))
                    .map(|(name, _)| name.clone())
                    .collect();
                if minor > NEWEST_MINOR as u16 || minor == 1 || !unrecognized.is_empty() {
                    io.send_flush(&Backend::NegotiateProtocolVersion {
                        newest_minor: effective_minor as u32,
                        unrecognized,
                    })?;
                }

                let last = |key: &str| params.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.as_str());
                let user = match last("user") {
                    Some(s) if !s.is_empty() => truncate_name(s),
                    _ => return send_fatal(io, PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION, "no PostgreSQL user name specified in startup packet")),
                };
                let routing_enabled = shared.config.branch_routing_enabled();
                let raw_database = last("database").filter(|s| !s.is_empty());
                let (database, db_branch) = if routing_enabled {
                    match raw_database {
                        Some(raw) => match raw.rsplit_once('@') {
                            Some((db_part, branch_part)) => {
                                let db_name = if db_part.is_empty() {
                                    user.clone()
                                } else {
                                    truncate_name(db_part)
                                };
                                (db_name, Some(branch_part.to_owned()))
                            }
                            None => (truncate_name(raw), None),
                        },
                        None => (user.clone(), None),
                    }
                } else {
                    (
                        raw_database.map(truncate_name).unwrap_or_else(|| user.clone()),
                        None,
                    )
                };
                let replication = match last("replication") {
                    Some(value) => match crate::repl_proto::parse_replication_mode(value) {
                        Ok(mode) => mode,
                        Err(err) => {
                            if err.is_unimplemented() {
                                return send_fatal(io, PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "replication connections are not supported"));
                            }
                            return send_fatal(io, err);
                        }
                    },
                    None => crate::repl_proto::ReplicationMode::False,
                };
                let options = last("options").unwrap_or("");
                let raw_gucs = match options_parse::build_startup_gucs(&shared.config.default_gucs, &params, options) {
                    Ok(gucs) => gucs,
                    Err(err) => return send_fatal(io, err),
                };
                let (option_branch, startup_gucs) = if routing_enabled {
                    options_parse::take_branch_guc(raw_gucs)
                } else {
                    (None, raw_gucs)
                };
                let requested_branch = match option_branch.or(db_branch) {
                    Some(branch_name) => {
                        if let Err(err) = validate_branch_name(&branch_name) {
                            return send_fatal(io, err);
                        }
                        Some(branch_name)
                    }
                    None => None,
                };
                return Ok(Outcome::Proceed(StartupInfo {
                    user,
                    database,
                    application_name: last("application_name").unwrap_or("").to_owned(),
                    minor: effective_minor,
                    startup_gucs,
                    command_line_gucs: {
                        let mut settings = shared.config.command_line_gucs.clone();
                        if let Some(rules) = &shared.config.hba {
                            settings.push((
                                "hba_file".into(),
                                rules.read().unwrap_or_else(|e| e.into_inner()).path.clone(),
                            ));
                        }
                        if let Some(identity) = &shared.config.tls_identity {
                            settings.extend(identity.settings());
                        }
                        settings
                    },
                    cancel_key_len: if effective_minor == 0 { CANCEL_KEY_LEN_3_0 } else { CANCEL_KEY_LEN_3_2 },
                    replication,
                    requested_branch,
                }));
            }
        }
    }
    // Three request slots are sufficient for SSL, GSS, and the StartupMessage. Reaching this
    // indicates a repeated negotiation request before the actual startup packet.
    send_fatal(io, layout_error())
}

fn send_fatal<T>(io: &mut ConnIo, err: PgError) -> WireResult<T> {
    let fatal = err.with_severity(Severity::Fatal);
    io.send_flush(&error_fields::error_message(&fatal))?;
    Err(WireError::fatal(fatal))
}

fn layout_error() -> PgError {
    PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid startup packet layout")
}

fn authentication_timeout() -> PgError {
    PgError::new(SqlState::QUERY_CANCELED, "canceling authentication due to timeout")
}

fn truncate_name(value: &str) -> String {
    let mut end = value.len().min(63);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// Same rule as `pgarbor_branches::name::validate_branch_name` (not a direct dep of `pgarbor-wire`).
fn validate_branch_name(name: &str) -> Result<(), PgError> {
    const MAX_NAME_LEN: usize = 200;
    const NAME_RULE: &str =
        "Names must be 1 to 200 characters from [A-Za-z0-9._/-] and must not start with \"-\" or \"/\".";
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && !name.starts_with('-')
        && !name.starts_with('/')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
        && name.split('/').all(|seg| !matches!(seg, "." | ".."));
    if valid {
        Ok(())
    } else {
        Err(PgError::new(SqlState::INVALID_NAME, format!("invalid branch name \"{name}\""))
            .with_detail(NAME_RULE))
    }
}

pub(crate) fn resolve_routed_branch(shared: &Shared, name: &str) -> Result<BranchId, PgError> {
    validate_branch_name(name)?;
    let branch_ref = BranchRef::name(name);
    match shared.db.engine().branches().get(&branch_ref) {
        Ok(rec) => Ok(rec.id),
        Err(err) if err.sqlstate.code() == "42704" => {
            if !shared.config.auto_branch {
                return Err(PgError::new(
                    SqlState::INVALID_CATALOG_NAME,
                    format!("branch \"{name}\" does not exist"),
                ));
            }
            let base = shared.db.engine().branches().get(&shared.config.branch_ref())?;
            match shared.db.create_branch(name, &base.name) {
                Ok(info) => BranchId::parse(&info.id).ok_or_else(|| {
                    PgError::internal(format!("created branch \"{name}\" has a malformed id"))
                }),
                // Another connection created the branch between get() and create_branch().
                Err(create_err) if create_err.sqlstate.code() == "42710" => {
                    Ok(shared.db.engine().branches().get(&branch_ref)?.id)
                }
                Err(create_err) => Err(create_err),
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
fn is_false(value: &str) -> bool {
    ["false", "off", "no", "0"].iter().any(|false_value| value.eq_ignore_ascii_case(false_value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_limit_is_bytes_and_utf8_safe() {
        let value = format!("{}é", "a".repeat(62));
        assert_eq!(truncate_name(&value), "a".repeat(62));
        assert_eq!(truncate_name(&"x".repeat(80)).len(), 63);
    }

    #[test]
    fn replication_false_spellings() {
        for value in ["false", "OFF", "no", "0"] { assert!(is_false(value)); }
        assert!(!is_false("true"));
    }

    #[test]
    fn validate_branch_name_rejects_dot_segments() {
        for bad in [".", "..", "a/./b", "a/../b", "../secret", "foo/.", "foo/.."] {
            assert!(validate_branch_name(bad).is_err(), "expected rejection for {bad}");
        }
        for ok in ["main", "feature/auth", "v1.2_rc", "a..b", ".hidden"] {
            assert!(validate_branch_name(ok).is_ok(), "expected valid name for {ok}");
        }
    }

    #[test]
    fn concurrent_auto_branch_connections_are_isolated() {
        use std::sync::{Arc, Barrier};
        use crate::client::WireClient;
        use crate::config::ServerConfig;
        use crate::server::Server;

        let db = pgarbor::Database::in_memory().expect("in_memory db");
        {
            let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("seed session");
            s.simple_query("CREATE TABLE items (id int PRIMARY KEY, owner text NOT NULL); INSERT INTO items VALUES (1, 'seed');").expect("seed");
            s.close();
        }
        let mut cfg = ServerConfig::loopback("main");
        cfg.branch_routing = true;
        cfg.auto_branch = true;
        let server = Server::start(db.clone(), cfg).expect("start server");
        let addr = server.tcp_addr().expect("tcp addr");
        let barrier = Arc::new(Barrier::new(2));

        let run_agent = |db_spec: &'static str, id: i32, owner: &'static str, b: Arc<Barrier>| {
            std::thread::spawn(move || {
                b.wait();
                let mut client = WireClient::connect_tcp(addr, "postgres", db_spec, None).expect("connect");
                let ins = client.simple_query(&format!("INSERT INTO items VALUES ({id}, '{owner}')")).expect("insert");
                assert!(ins.error.is_none(), "insert error: {:?}", ins.error);
                b.wait();
                let sel = client.simple_query("SELECT owner FROM items ORDER BY id").expect("select");
                assert!(sel.error.is_none(), "select error: {:?}", sel.error);
                let owners: Vec<String> = sel.results[0].rows.iter()
                    .map(|r| String::from_utf8(r[0].clone().expect("val")).expect("utf8"))
                    .collect();
                client.terminate().expect("terminate");
                owners
            })
        };

        let t1 = run_agent("postgres@agent-1", 2, "agent-1", Arc::clone(&barrier));
        let t2 = run_agent("postgres@agent-2", 3, "agent-2", Arc::clone(&barrier));
        let o1 = t1.join().expect("agent-1 thread");
        let o2 = t2.join().expect("agent-2 thread");

        assert_eq!(o1, vec!["seed", "agent-1"]);
        assert_eq!(o2, vec!["seed", "agent-2"]);

        let mut main_client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("main connect");
        let sel = main_client.simple_query("SELECT owner FROM items ORDER BY id").expect("main select");
        assert!(sel.error.is_none());
        let main_owners: Vec<String> = sel.results[0].rows.iter()
            .map(|r| String::from_utf8(r[0].clone().expect("val")).expect("utf8"))
            .collect();
        assert_eq!(main_owners, vec!["seed"]);
        main_client.terminate().expect("main terminate");

        server.shutdown().expect("shutdown");
        db.close().expect("close");
    }

    #[test]
    fn options_branch_routing_strips_guc_and_handles_missing_and_invalid_and_races() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::sync::{Arc, Barrier};
        use crate::client::WireClient;
        use crate::config::ServerConfig;
        use crate::server::Server;

        let db = pgarbor::Database::in_memory().expect("in_memory db");
        {
            let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("seed session");
            s.simple_query("CREATE TABLE items (id int PRIMARY KEY, owner text NOT NULL); INSERT INTO items VALUES (1, 'seed');").expect("seed");
            s.close();
        }
        let mut cfg = ServerConfig::loopback("main");
        cfg.branch_routing = true;
        cfg.auto_branch = true;
        let server = Server::start(db.clone(), cfg).expect("start server");
        let addr = server.tcp_addr().expect("tcp addr");

        // Startup packet with `-c pgarbor.branch=opt-agent -c statement_timeout=7s`.
        let mut stream = TcpStream::connect(addr).expect("tcp connect");
        let mut body = 196_608u32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0postgres\0database\0postgres\0options\0-c pgarbor.branch=opt-agent -c statement_timeout=7s\0\0");
        let mut pkt = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        pkt.extend(body);
        stream.write_all(&pkt).expect("write startup");
        stream.flush().expect("flush");
        let read_until_ready = |st: &mut TcpStream| -> Vec<(u8, Vec<u8>)> {
            let mut frames = Vec::new();
            loop {
                let mut tag = [0u8];
                st.read_exact(&mut tag).expect("tag");
                let mut len_b = [0u8; 4];
                st.read_exact(&mut len_b).expect("len");
                let len = u32::from_be_bytes(len_b) as usize;
                let mut b = vec![0u8; len - 4];
                st.read_exact(&mut b).expect("body");
                frames.push((tag[0], b));
                if tag[0] == b'Z' || tag[0] == b'E' { break; }
            }
            frames
        };
        let startup_frames = read_until_ready(&mut stream);
        assert!(startup_frames.iter().any(|(t, _)| *t == b'Z'), "expected ReadyForQuery, got {startup_frames:?}");
        assert!(!startup_frames.iter().any(|(t, _)| *t == b'E'), "unexpected error: {startup_frames:?}");
        let sql = b"SHOW statement_timeout\0";
        stream.write_all(&[b'Q']).expect("tag");
        stream.write_all(&((sql.len() + 4) as u32).to_be_bytes()).expect("len");
        stream.write_all(sql).expect("sql");
        stream.flush().expect("flush");
        let q_frames = read_until_ready(&mut stream);
        assert!(q_frames.iter().any(|(t, b)| *t == b'D' && b.windows(2).any(|w| w == b"7s")), "expected 7s: {q_frames:?}");
        let _ = stream.write_all(&[b'X', 0, 0, 0, 4]);
        assert!(db.list_branches(false).expect("branches").iter().any(|b| b.name == "opt-agent"));

        // Four connections racing to auto-create the exact same branch all succeed.
        let barrier = Arc::new(Barrier::new(4));
        let racers: Vec<_> = (0..4).map(|_| {
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait();
                let c = WireClient::connect_tcp(addr, "postgres", "postgres@racer-x", None).expect("racer connect");
                c.terminate().expect("racer terminate");
            })
        }).collect();
        for r in racers { r.join().expect("racer join"); }

        // Invalid branch name returns 42602.
        let bad = WireClient::connect_tcp(addr, "postgres", "postgres@-bad", None);
        assert_eq!(bad.err().expect("invalid branch err").sqlstate.code(), "42602");
        let empty = WireClient::connect_tcp(addr, "postgres", "postgres@", None);
        assert_eq!(empty.err().expect("empty branch err").sqlstate.code(), "42602");

        server.shutdown().expect("shutdown");

        // With branch_routing=true and auto_branch=false, missing branch returns 3D000.
        let mut strict_cfg = ServerConfig::loopback("main");
        strict_cfg.branch_routing = true;
        strict_cfg.auto_branch = false;
        let strict = Server::start(db.clone(), strict_cfg).expect("start strict server");
        let saddr = strict.tcp_addr().expect("strict addr");
        let missing = WireClient::connect_tcp(saddr, "postgres", "postgres@nope", None);
        assert_eq!(missing.err().expect("missing branch err").sqlstate.code(), "3D000");
        strict.shutdown().expect("shutdown strict");

        // With branch_routing=false (default), database name with '@' stays literal and does not route to existing branch `opt-agent`.
        let default_srv = Server::start(db.clone(), ServerConfig::loopback("main")).expect("start default");
        let daddr = default_srv.tcp_addr().expect("default addr");
        let lit = WireClient::connect_tcp(daddr, "postgres", "postgres@opt-agent", None);
        let lit_err = lit.err().expect("literal db@branch must not route when disabled");
        assert_eq!(lit_err.sqlstate.code(), "3D000");
        assert_eq!(lit_err.message, "database \"postgres@opt-agent\" does not exist");
        default_srv.shutdown().expect("shutdown default");

        db.close().expect("close");
    }

    #[test]
    fn unauthenticated_peer_cannot_create_or_enumerate_branches_and_auth_uses_target_branch() {
        use crate::client::WireClient;
        use crate::config::{AuthPolicy, ServerConfig};
        use crate::server::Server;

        let db = pgarbor::Database::in_memory().expect("in_memory db");
        {
            let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("seed");
            s.simple_query("ALTER ROLE postgres WITH PASSWORD 'main-pw';").expect("set main pw");
            s.close();
        }
        db.create_branch("feature", "main").expect("create feature branch");
        {
            let mut s = db.session("feature", pgarbor::SessionOptions::default()).expect("feat session");
            s.simple_query("ALTER ROLE postgres WITH PASSWORD 'feat-pw';").expect("set feat pw");
            s.close();
        }

        // 1. Auto-branch must NOT create branches when auth fails.
        let mut auto_cfg = ServerConfig::loopback("main");
        auto_cfg.branch_routing = true;
        auto_cfg.auto_branch = true;
        auto_cfg.auth = AuthPolicy::Password;
        let auto_srv = Server::start(db.clone(), auto_cfg).expect("start auto");
        let aaddr = auto_srv.tcp_addr().expect("auto addr");
        let err = WireClient::connect_tcp(aaddr, "postgres", "postgres@attacker-branch", Some("wrong"))
            .err()
            .expect("wrong password must fail");
        assert_eq!(err.sqlstate.code(), "28P01");
        assert!(
            !db.list_branches(true).expect("list").iter().any(|b| b.name == "attacker-branch"),
            "failed auth must never auto-create a branch"
        );

        // 2. Existing routed branch authenticates against target branch password (not main password).
        let old_pw_err = WireClient::connect_tcp(aaddr, "postgres", "postgres@feature", Some("main-pw"))
            .err()
            .expect("main password must be rejected on feature branch");
        assert_eq!(old_pw_err.sqlstate.code(), "28P01");
        let ok_feat = WireClient::connect_tcp(aaddr, "postgres", "postgres@feature", Some("feat-pw"))
            .expect("feature password must succeed on feature branch");
        ok_feat.terminate().expect("terminate");
        auto_srv.shutdown().expect("shutdown auto");

        // 3. Without auto-branch, failed auth on nonexistent branch returns 28P01 (not 3D000).
        let mut strict_cfg = ServerConfig::loopback("main");
        strict_cfg.branch_routing = true;
        strict_cfg.auto_branch = false;
        strict_cfg.auth = AuthPolicy::Password;
        let strict_srv = Server::start(db.clone(), strict_cfg).expect("start strict");
        let saddr = strict_srv.tcp_addr().expect("strict addr");
        let enum_err = WireClient::connect_tcp(saddr, "postgres", "postgres@secret-branch", Some("wrong"))
            .err()
            .expect("wrong password must fail");
        assert_eq!(enum_err.sqlstate.code(), "28P01", "must not leak branch existence pre-auth");
        strict_srv.shutdown().expect("shutdown strict");

        db.close().expect("close");
    }
}
