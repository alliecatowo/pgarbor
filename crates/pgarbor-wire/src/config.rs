//! Server configuration (frozen, v1). Fully implemented.
//!
//! ## Authentication policy ([`AuthPolicy`])
//! | policy | behavior |
//! |---|---|
//! | `Auto` (default) | per connection: Unix-socket and loopback peers whose role has NO password verifier are trusted; a role WITH a verifier is challenged using the verifier's type (`SCRAM-SHA-256$..` -> SCRAM, `md5..` -> MD5); a non-loopback peer without a verifier is refused (`28000`, no trust over the network) |
//! | `Trust` | no password check for anyone who can reach the listener; `validate` refuses non-loopback listeners unless `allow_nonloopback` |
//! | `Password` | AuthenticationCleartextPassword for every role (verifier may be plain `md5..` or SCRAM; the password is checked against whatever is stored) |
//! | `Md5` | md5 challenge; roles with a SCRAM verifier are challenged with SCRAM instead (PG behavior) |
//! | `ScramSha256` | SCRAM-SHA-256 for every role; a role with an md5 verifier fails with `28P01` |
//!
//! ## TLS
//! TLS is implemented with `rustls` (WIRE-13, `contracts/amendments/wire-tls.md`). When
//! `tls_config` is configured (with `TlsPolicy::Optional` or `TlsPolicy::Required`), TCP
//! `SSLRequest` packets are answered with `S` and upgraded in place. When `tls_config` is absent
//! (`TlsPolicy::Disabled`), `SSLRequest` is answered with `N` and non-loopback binds require
//! `allow_nonloopback` together with a password policy. `GSSENCRequest` is always answered `N`.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use pgarbor::BranchRef;
use pgarbor_common::{BranchId, PgError, Result, SqlState};

use crate::consts::{DEFAULT_IDLE_POLL_MS, DEFAULT_MAX_FRAME_BYTES};
use crate::transcript::TranscriptHandle;
use crate::transport::PeerInfo;

/// Where to listen.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenAddr {
    /// `host:port`; `port == 0` = pick a free port (real port via `Server::tcp_addr`).
    Tcp { host: String, port: u16 },
    /// Unix-domain socket file `<dir>/.s.PGSQL.<port>` (libpq convention, so `psql -h <dir> -p <port>` works).
    Unix { dir: PathBuf, port: u16 },
}

/// Authentication policy (module docs).
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthPolicy {
    #[default]
    Auto,
    Trust,
    Password,
    Md5,
    ScramSha256,
}

impl AuthPolicy {
    /// Parse the CLI spelling: `auto`, `trust`, `password`, `md5`, `scram-sha-256` (also `scram`).
    pub fn parse(s: &str) -> Option<AuthPolicy> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Some(AuthPolicy::Auto),
            "trust" => Some(AuthPolicy::Trust),
            "password" | "cleartext" => Some(AuthPolicy::Password),
            "md5" => Some(AuthPolicy::Md5),
            "scram-sha-256" | "scram" => Some(AuthPolicy::ScramSha256),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            AuthPolicy::Auto => "auto",
            AuthPolicy::Trust => "trust",
            AuthPolicy::Password => "password",
            AuthPolicy::Md5 => "md5",
            AuthPolicy::ScramSha256 => "scram-sha-256",
        }
    }
}

/// TLS policy (module docs).
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TlsPolicy {
    /// Answer SSLRequest with `N`.
    #[default]
    Disabled,
    /// Answer SSLRequest with `S` when `tls_config` is loaded; also allow plaintext TCP connections
    /// (PG `ssl = on`, where `pg_hba.conf` `hostssl`/`hostnossl` governs enforcement).
    Optional,
    /// Answer SSLRequest with `S` and reject plaintext TCP connections during startup.
    Required,
}

/// Connection type column of a `pg_hba.conf` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HbaConnType {
    Local,
    Host,
    HostSsl,
    HostNoSsl,
    HostGssEnc,
    HostNoGssEnc,
}

impl HbaConnType {
    pub fn as_str(self) -> &'static str {
        match self {
            HbaConnType::Local => "local",
            HbaConnType::Host => "host",
            HbaConnType::HostSsl => "hostssl",
            HbaConnType::HostNoSsl => "hostnossl",
            HbaConnType::HostGssEnc => "hostgssenc",
            HbaConnType::HostNoGssEnc => "hostnogssenc",
        }
    }

    pub fn parse(s: &str) -> Option<HbaConnType> {
        match s.to_ascii_lowercase().as_str() {
            "local" => Some(HbaConnType::Local),
            "host" => Some(HbaConnType::Host),
            "hostssl" => Some(HbaConnType::HostSsl),
            "hostnossl" => Some(HbaConnType::HostNoSsl),
            "hostgssenc" => Some(HbaConnType::HostGssEnc),
            "hostnogssenc" => Some(HbaConnType::HostNoGssEnc),
            _ => None,
        }
    }

    pub fn is_host(self) -> bool {
        self != HbaConnType::Local
    }
}

/// Authentication method column of a `pg_hba.conf` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HbaAuthMethod {
    Trust,
    Reject,
    Password,
    Md5,
    ScramSha256,
    /// Recognized PostgreSQL method that PGArbor does not implement yet (raises `0A000` on match).
    Unsupported(String),
}

impl HbaAuthMethod {
    pub fn as_str(&self) -> &str {
        match self {
            HbaAuthMethod::Trust => "trust",
            HbaAuthMethod::Reject => "reject",
            HbaAuthMethod::Password => "password",
            HbaAuthMethod::Md5 => "md5",
            HbaAuthMethod::ScramSha256 => "scram-sha-256",
            HbaAuthMethod::Unsupported(m) => m.as_str(),
        }
    }
}

/// Database selector token in a `pg_hba.conf` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HbaDbPattern {
    All,
    SameUser,
    SameRole,
    Replication,
    Exact(String),
    FileRef(String),
}

/// User selector token in a `pg_hba.conf` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HbaUserPattern {
    All,
    Exact(String),
    Group(String),
    FileRef(String),
}

/// Client address selector in a host-based `pg_hba.conf` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HbaAddrPattern {
    All,
    SameHost,
    SameNet,
    Cidr { ip: IpAddr, prefix_len: u8 },
    Hostname(String),
}

impl HbaAddrPattern {
    /// True when `peer_ip` matches this address pattern.
    pub fn matches(&self, peer_ip: IpAddr, server_ip: Option<IpAddr>) -> bool {
        match self {
            HbaAddrPattern::All => true,
            HbaAddrPattern::SameHost => server_ip.is_some_and(|s| same_ip(peer_ip, s)),
            HbaAddrPattern::SameNet => {
                // Without interface netmask introspection, fall back to same /24 (IPv4) or /64 (IPv6)
                // or exact loopback match.
                match (normalize_ip(peer_ip), server_ip.map(normalize_ip)) {
                    (IpAddr::V4(p), Some(IpAddr::V4(s))) => {
                        if p.is_loopback() && s.is_loopback() {
                            true
                        } else {
                            ip_matches_cidr(IpAddr::V4(p), IpAddr::V4(s), 24)
                        }
                    }
                    (IpAddr::V6(p), Some(IpAddr::V6(s))) => {
                        if p.is_loopback() && s.is_loopback() {
                            true
                        } else {
                            ip_matches_cidr(IpAddr::V6(p), IpAddr::V6(s), 64)
                        }
                    }
                    _ => false,
                }
            }
            HbaAddrPattern::Cidr { ip, prefix_len } => ip_matches_cidr(peer_ip, *ip, *prefix_len),
            HbaAddrPattern::Hostname(host) => {
                let h = host.trim_start_matches('[').trim_end_matches(']');
                if h.eq_ignore_ascii_case("localhost") {
                    normalize_ip(peer_ip).is_loopback()
                } else if let Ok(ip) = h.parse::<IpAddr>() {
                    same_ip(peer_ip, ip)
                } else {
                    false
                }
            }
        }
    }
}

/// One parsed line of `pg_hba.conf` (mirrors PostgreSQL's `pg_hba_file_rules` columns).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HbaRule {
    pub rule_number: usize,
    pub file_name: String,
    pub line_number: usize,
    pub conn_type: HbaConnType,
    pub databases: Vec<HbaDbPattern>,
    pub users: Vec<HbaUserPattern>,
    pub address: Option<HbaAddrPattern>,
    pub raw_address: Option<String>,
    pub raw_netmask: Option<String>,
    pub auth_method: HbaAuthMethod,
    pub options: Vec<String>,
    pub error: Option<String>,
}

/// Result of matching a client connection against [`HbaConfig`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HbaMatchOutcome<'a> {
    Matched(&'a HbaRule),
    NoMatch,
}

/// Parsed `pg_hba.conf` rule set evaluated in order (first matching rule wins).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HbaConfig {
    pub rules: Vec<HbaRule>,
}

impl HbaConfig {
    pub fn new(rules: Vec<HbaRule>) -> HbaConfig {
        HbaConfig { rules }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn rules(&self) -> &[HbaRule] {
        &self.rules
    }

    /// Evaluate the first matching rule for a connection.
    ///
    /// Returns `Err(PgError::unimplemented("HBA-GROUP", ...))` if a `+group` rule is encountered
    /// without a `member_of` resolver, or `HBA-FILE-REF` if an unexpanded `@file` token is hit.
    pub fn match_connection(
        &self,
        peer: &PeerInfo,
        user: &str,
        database: &str,
        is_ssl: bool,
        is_gss: bool,
        server_ip: Option<IpAddr>,
        is_replication: bool,
        member_of: Option<&dyn Fn(&str, &str) -> bool>,
    ) -> Result<HbaMatchOutcome<'_>> {
        for rule in &self.rules {
            if rule.error.is_some() {
                continue;
            }
            if !conn_type_matches(rule.conn_type, peer, is_ssl, is_gss) {
                continue;
            }
            if rule.conn_type.is_host() {
                let Some(addr) = peer.addr.map(|a| a.ip()) else { continue };
                let Some(pattern) = &rule.address else { continue };
                if !pattern.matches(addr, server_ip) {
                    continue;
                }
            }
            if !db_list_matches(&rule.databases, database, user, is_replication, member_of)? {
                continue;
            }
            if !user_list_matches(&rule.users, user, member_of)? {
                continue;
            }
            return Ok(HbaMatchOutcome::Matched(rule));
        }
        Ok(HbaMatchOutcome::NoMatch)
    }
}

fn conn_type_matches(conn_type: HbaConnType, peer: &PeerInfo, is_ssl: bool, is_gss: bool) -> bool {
    let is_unix = peer.is_unix && peer.addr.is_none();
    match conn_type {
        HbaConnType::Local => is_unix,
        HbaConnType::Host => !is_unix,
        HbaConnType::HostSsl => !is_unix && is_ssl,
        HbaConnType::HostNoSsl => !is_unix && !is_ssl,
        HbaConnType::HostGssEnc => !is_unix && is_gss,
        HbaConnType::HostNoGssEnc => !is_unix && !is_gss,
    }
}

fn db_list_matches(
    patterns: &[HbaDbPattern],
    database: &str,
    user: &str,
    is_replication: bool,
    member_of: Option<&dyn Fn(&str, &str) -> bool>,
) -> Result<bool> {
    for pat in patterns {
        let hit = match pat {
            HbaDbPattern::All => !is_replication,
            HbaDbPattern::SameUser => !is_replication && database == user,
            HbaDbPattern::SameRole => {
                !is_replication && (database == user || member_of.is_some_and(|f| f(user, database)))
            }
            HbaDbPattern::Replication => is_replication,
            HbaDbPattern::Exact(name) => !is_replication && name == database,
            HbaDbPattern::FileRef(path) => {
                return Err(PgError::unimplemented(
                    "HBA-FILE-REF",
                    format!("unexpanded pg_hba.conf database file reference \"@{path}\""),
                ));
            }
        };
        if hit {
            return Ok(true);
        }
    }
    Ok(false)
}

fn user_list_matches(
    patterns: &[HbaUserPattern],
    user: &str,
    member_of: Option<&dyn Fn(&str, &str) -> bool>,
) -> Result<bool> {
    for pat in patterns {
        let hit = match pat {
            HbaUserPattern::All => true,
            HbaUserPattern::Exact(name) => name == user,
            HbaUserPattern::Group(group) => match member_of {
                Some(f) => f(user, group),
                None => {
                    return Err(PgError::unimplemented(
                        "HBA-GROUP",
                        format!("pg_hba.conf group membership check \"+{group}\""),
                    ));
                }
            },
            HbaUserPattern::FileRef(path) => {
                return Err(PgError::unimplemented(
                    "HBA-FILE-REF",
                    format!("unexpanded pg_hba.conf user file reference \"@{path}\""),
                ));
            }
        };
        if hit {
            return Ok(true);
        }
    }
    Ok(false)
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

fn same_ip(a: IpAddr, b: IpAddr) -> bool {
    normalize_ip(a) == normalize_ip(b)
}

/// Match `peer` against `network/prefix_len` handling IPv4-mapped IPv6 addresses consistently.
pub fn ip_matches_cidr(peer: IpAddr, network: IpAddr, prefix_len: u8) -> bool {
    match (normalize_ip(peer), normalize_ip(network)) {
        (IpAddr::V4(p), IpAddr::V4(n)) => {
            if prefix_len > 32 {
                return false;
            }
            if prefix_len == 0 {
                return true;
            }
            let mask = u32::MAX.checked_shl(u32::from(32 - prefix_len)).unwrap_or(0);
            (u32::from(p) & mask) == (u32::from(n) & mask)
        }
        (IpAddr::V6(p), IpAddr::V6(n)) => {
            if prefix_len > 128 {
                return false;
            }
            if prefix_len == 0 {
                return true;
            }
            let mask = u128::MAX.checked_shl(u32::from(128 - prefix_len)).unwrap_or(0);
            (u128::from(p) & mask) == (u128::from(n) & mask)
        }
        _ => false,
    }
}

/// Convert a contiguous IPv4 or IPv6 netmask into a CIDR prefix length.
pub fn netmask_to_prefix(mask: IpAddr) -> Option<u8> {
    match mask {
        IpAddr::V4(v4) => {
            let bits = u32::from(v4);
            let ones = bits.leading_ones() as u8;
            let expected = if ones == 0 {
                0
            } else {
                u32::MAX.checked_shl(u32::from(32 - ones)).unwrap_or(0)
            };
            (bits == expected).then_some(ones)
        }
        IpAddr::V6(v6) => {
            let bits = u128::from(v6);
            let ones = bits.leading_ones() as u8;
            let expected = if ones == 0 {
                0
            } else {
                u128::MAX.checked_shl(u32::from(128 - ones)).unwrap_or(0)
            };
            (bits == expected).then_some(ones)
        }
    }
}

/// Convert an IPv4/IPv6 CIDR string (e.g. `127.0.0.1/32` or `::1/128`) into `(IpAddr, prefix_len)`.
pub fn parse_cidr(spec: &str) -> Option<(IpAddr, u8)> {
    let (ip_str, prefix_str) = spec.split_once('/')?;
    let ip: IpAddr = ip_str.parse().ok()?;
    let prefix: u8 = prefix_str.parse().ok()?;
    let max_len = match ip {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    (prefix <= max_len).then_some((ip, prefix))
}

/// Zero-valued unspecified helper exported for callers building default rules.
pub fn any_ipv4_cidr() -> HbaAddrPattern {
    HbaAddrPattern::Cidr { ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED), prefix_len: 0 }
}

/// Zero-valued IPv6 unspecified helper exported for callers building default rules.
pub fn any_ipv6_cidr() -> HbaAddrPattern {
    HbaAddrPattern::Cidr { ip: IpAddr::V6(Ipv6Addr::UNSPECIFIED), prefix_len: 0 }
}

/// Everything a [`crate::server::Server`] needs.
// CONTRACT
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// The branch every connection of this listener is bound to (RFC 001 section 7).
    pub branch: String,
    /// Identity of that branch. When set, connections are bound by it and `branch` is only the name
    /// it had: the listener stays on its branch when the branch is renamed and the name reused.
    pub branch_id: Option<BranchId>,
    pub listen: Vec<ListenAddr>,
    /// Authentication policy used when [`Self::hba`] is `None`.
    pub auth: AuthPolicy,
    /// Optional live-reloadable `pg_hba.conf` rule set. When `Some`, replaces `auth` per connection.
    pub hba: Option<Arc<RwLock<HbaConfig>>>,
    pub tls: TlsPolicy,
    /// Loaded server TLS certificate/key/optional client CA bundle.
    pub tls_config: Option<Arc<crate::tls::TlsConfig>>,
    /// Maximum simultaneously established sessions (PG `max_connections`). Further connections get
    /// FATAL `53300 sorry, too many clients already`. Default 100.
    pub max_connections: usize,
    /// Time allowed for startup + authentication (PG `authentication_timeout`, 60 s): on expiry the
    /// connection is closed after FATAL `57014 canceling authentication due to timeout`.
    pub startup_timeout: Duration,
    /// Idle poll interval of connection threads (stop flag, NOTIFY delivery).
    pub idle_poll: Duration,
    /// Cap for one frontend message body.
    pub max_frame_bytes: usize,
    /// Mode bits of created Unix socket files (default 0o700: owner only).
    pub unix_socket_mode: u32,
    /// GUCs applied to every session as startup defaults BEFORE the client's own `-c` options
    /// (e.g. `statement_timeout`).
    pub default_gucs: Vec<(String, String)>,
    /// Server-start settings (`-c name=value`, source `command line`) applied to every session.
    pub command_line_gucs: Vec<(String, String)>,
    /// Tee of all messages for WIRE-12 diagnostics.
    pub transcript: Option<TranscriptHandle>,
    /// How long `shutdown` waits for sessions to end before closing their sockets.
    pub shutdown_grace: Duration,
    /// Allow binding non-loopback TCP addresses (opt-in, needs a password policy).
    pub allow_nonloopback: bool,
    pub tcp_nodelay: bool,
}

impl ServerConfig {
    /// Loopback TCP on an automatically chosen port, default policies.
    pub fn loopback(branch: &str) -> ServerConfig {
        ServerConfig {
            branch: branch.to_string(),
            branch_id: None,
            listen: vec![ListenAddr::Tcp { host: "127.0.0.1".to_string(), port: 0 }],
            auth: AuthPolicy::Auto,
            hba: None,
            tls: TlsPolicy::Disabled,
            tls_config: None,
            max_connections: 100,
            startup_timeout: Duration::from_secs(60),
            idle_poll: Duration::from_millis(DEFAULT_IDLE_POLL_MS),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            unix_socket_mode: 0o700,
            default_gucs: Vec::new(),
            command_line_gucs: Vec::new(),
            transcript: None,
            shutdown_grace: Duration::from_secs(5),
            allow_nonloopback: false,
            tcp_nodelay: true,
        }
    }

    /// Bind connections to a branch identity (see `branch_id`).
    pub fn with_branch_id(mut self, id: BranchId) -> ServerConfig {
        self.branch_id = Some(id);
        self
    }

    /// Install a `pg_hba.conf` rule set (replaces `auth` policy for connection checks).
    pub fn with_hba(mut self, hba: HbaConfig) -> ServerConfig {
        self.hba = Some(Arc::new(RwLock::new(hba)));
        self
    }

    /// Atomically replace the active `pg_hba.conf` rule set (used on `SIGHUP` live reload).
    pub fn reload_hba(&self, hba: HbaConfig) -> Result<()> {
        let Some(slot) = &self.hba else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "cannot reload pg_hba.conf: no HBA configuration is attached",
            ));
        };
        let mut guard = slot.write().unwrap_or_else(|e| e.into_inner());
        *guard = hba;
        Ok(())
    }

    /// What connections are bound to: the identity when known, else the name.
    pub fn branch_ref(&self) -> BranchRef {
        match self.branch_id {
            Some(id) => BranchRef::id(id),
            None => BranchRef::name(self.branch.as_str()),
        }
    }

    /// Replace the listener list with one TCP listener.
    pub fn with_tcp(mut self, host: &str, port: u16) -> ServerConfig {
        self.listen = vec![ListenAddr::Tcp { host: host.to_string(), port }];
        self
    }

    /// Install a loaded TLS configuration (`required = false` matches PostgreSQL `ssl = on`).
    pub fn with_tls(mut self, tls_config: crate::tls::TlsConfig, required: bool) -> ServerConfig {
        self.tls = if required { TlsPolicy::Required } else { TlsPolicy::Optional };
        self.tls_config = Some(Arc::new(tls_config));
        self
    }

    /// Add a Unix-socket listener `<dir>/.s.PGSQL.<port>`.
    pub fn with_unix(mut self, dir: impl Into<PathBuf>, port: u16) -> ServerConfig {
        self.listen.push(ListenAddr::Unix { dir: dir.into(), port });
        self
    }

    /// Reject unsafe or unsupported combinations before binding anything.
    /// * no listeners: `22023 no listen address configured`;
    /// * `max_connections == 0`: `22023 max_connections must be positive`;
    /// * `TlsPolicy::Optional` / `TlsPolicy::Required` without `tls_config`: `22023`;
    /// * non-loopback TCP host without `allow_nonloopback`: `42501 refusing to listen on non-loopback
    ///   address "H"` (HINT: pass allow_nonloopback with a password auth policy);
    /// * non-loopback TCP host with `allow_nonloopback` and `AuthPolicy::Trust`: `42501 refusing
    ///   trust authentication on a non-loopback address`.
    pub fn validate(&self) -> Result<()> {
        if self.listen.is_empty() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "no listen address configured"));
        }
        if self.max_connections == 0 {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "max_connections must be positive"));
        }
        if matches!(self.tls, TlsPolicy::Optional | TlsPolicy::Required) && self.tls_config.is_none() {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "TLS is enabled but no ssl_cert_file/ssl_key_file is configured",
            )
            .with_hint("pass --ssl-cert and --ssl-key or configure ssl_cert_file and ssl_key_file"));
        }
        for l in &self.listen {
            if let ListenAddr::Tcp { host, .. } = l
                && !is_loopback_host(host) {
                    if !self.allow_nonloopback {
                        return Err(PgError::new(
                            SqlState::INSUFFICIENT_PRIVILEGE,
                            format!("refusing to listen on non-loopback address \"{host}\""),
                        )
                        .with_hint("pass allow_nonloopback together with a password authentication policy"));
                    }
                    if self.hba.is_none() && self.auth == AuthPolicy::Trust {
                        return Err(PgError::new(
                            SqlState::INSUFFICIENT_PRIVILEGE,
                            "refusing trust authentication on a non-loopback address",
                        ));
                    }
                }
        }
        Ok(())
    }
}

/// `localhost`, `127.0.0.0/8`, `::1` are loopback; everything else (including `0.0.0.0`, `::`) is not.
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_nonloopback_is_refused() {
        assert!(ServerConfig::loopback("main").validate().is_ok());
        let c = ServerConfig::loopback("main").with_tcp("0.0.0.0", 5432);
        assert_eq!(c.validate().unwrap_err().sqlstate.code(), "42501");
        let mut c = ServerConfig::loopback("main").with_tcp("0.0.0.0", 5432);
        c.allow_nonloopback = true;
        c.auth = AuthPolicy::Trust;
        assert!(c.validate().is_err());
        c.auth = AuthPolicy::ScramSha256;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn auth_policy_parse() {
        assert_eq!(AuthPolicy::parse("SCRAM-SHA-256"), Some(AuthPolicy::ScramSha256));
        assert_eq!(AuthPolicy::parse("nope"), None);
    }

    #[test]
    fn hba_cidr_netmask_and_reload() {
        let (ip, prefix) = parse_cidr("10.20.0.0/16").expect("cidr");
        assert!(ip_matches_cidr("10.20.30.40".parse().expect("ip"), ip, prefix));
        assert!(!ip_matches_cidr("10.21.0.1".parse().expect("ip"), ip, prefix));
        assert!(ip_matches_cidr("::ffff:10.20.1.2".parse().expect("mapped"), ip, prefix));
        assert_eq!(netmask_to_prefix("255.255.255.0".parse().expect("mask")), Some(24));
        assert_eq!(netmask_to_prefix("255.0.255.0".parse().expect("bad mask")), None);

        let local_rule = HbaRule {
            rule_number: 1,
            file_name: "pg_hba.conf".into(),
            line_number: 1,
            conn_type: HbaConnType::Local,
            databases: vec![HbaDbPattern::All],
            users: vec![HbaUserPattern::All],
            address: None,
            raw_address: None,
            raw_netmask: None,
            auth_method: HbaAuthMethod::Trust,
            options: Vec::new(),
            error: None,
        };
        let cfg = ServerConfig::loopback("main").with_hba(HbaConfig::new(vec![local_rule]));
        assert!(cfg.validate().is_ok());
        let unix_peer = PeerInfo { addr: None, is_unix: true };
        let guard = cfg.hba.as_ref().expect("hba").read().unwrap_or_else(|e| e.into_inner());
        let matched = guard
            .match_connection(&unix_peer, "postgres", "postgres", false, false, None, false, None)
            .expect("match");
        assert!(matches!(matched, HbaMatchOutcome::Matched(r) if r.auth_method == HbaAuthMethod::Trust));
        drop(guard);

        let reject_rule = HbaRule {
            rule_number: 1,
            file_name: "pg_hba.conf".into(),
            line_number: 1,
            conn_type: HbaConnType::Local,
            databases: vec![HbaDbPattern::All],
            users: vec![HbaUserPattern::All],
            address: None,
            raw_address: None,
            raw_netmask: None,
            auth_method: HbaAuthMethod::Reject,
            options: Vec::new(),
            error: None,
        };
        cfg.reload_hba(HbaConfig::new(vec![reject_rule])).expect("reload");
        let guard = cfg.hba.as_ref().expect("hba").read().unwrap_or_else(|e| e.into_inner());
        let matched = guard
            .match_connection(&unix_peer, "postgres", "postgres", false, false, None, false, None)
            .expect("match");
        assert!(matches!(matched, HbaMatchOutcome::Matched(r) if r.auth_method == HbaAuthMethod::Reject));
    }
}
