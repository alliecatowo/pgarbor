//! Server configuration (frozen, v1). Fully implemented.
//!
//! ## Authentication policy ([`AuthPolicy`])
//! | policy | behavior |
//! |---|---|
//! | `Auto` (default) | per connection: Unix-socket and loopback peers whose role has NO password verifier are trusted; a role WITH a verifier is challenged using the verifier's type (`SCRAM-SHA-256$..` -> SCRAM, `md5..` -> MD5); a non-loopback peer without a verifier is refused (`28000`, no trust over the network) |
//! | `Cert` | mandatory client certificate with exact role CN, no password challenge |
//! | `Trust` | no password check for anyone who can reach the listener; `validate` refuses non-loopback listeners unless `allow_nonloopback` |
//! | `Password` | AuthenticationCleartextPassword for every role (verifier may be plain `md5..` or SCRAM; the password is checked against whatever is stored) |
//! | `Md5` | md5 challenge; roles with a SCRAM verifier are challenged with SCRAM instead (PG behavior) |
//! | `ScramSha256` | SCRAM-SHA-256 for every role; a role with an md5 verifier fails with `28P01` |
//! | `Oidc` | JWT/OIDC bearer token delivered over cleartext password framing (`hostssl`/`local` only) |
//!
//! ## TLS
//! Plain TCP is the default. ServerConfig::require_tls loads a mandatory TLS identity.
//! Non-loopback binds still require explicit permission and password or certificate authentication.
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use pgarbor::BranchRef;
use pgarbor_common::{BranchId, PgError, Result, SqlState};

use crate::consts::{DEFAULT_IDLE_POLL_MS, DEFAULT_MAX_FRAME_BYTES};
use crate::transcript::TranscriptHandle;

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
    Cert,
    Oidc,
}

impl AuthPolicy {
    /// Parse the CLI spelling: `auto`, `cert`, `trust`, `password`, `md5`, `scram-sha-256` (also `scram`), `oidc`.
    pub fn parse(s: &str) -> Option<AuthPolicy> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Some(AuthPolicy::Auto),
            "cert" => Some(AuthPolicy::Cert),
            "trust" => Some(AuthPolicy::Trust),
            "password" | "cleartext" => Some(AuthPolicy::Password),
            "md5" => Some(AuthPolicy::Md5),
            "scram-sha-256" | "scram" => Some(AuthPolicy::ScramSha256),
            "oidc" => Some(AuthPolicy::Oidc),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            AuthPolicy::Auto => "auto",
            AuthPolicy::Cert => "cert",
            AuthPolicy::Trust => "trust",
            AuthPolicy::Password => "password",
            AuthPolicy::Md5 => "md5",
            AuthPolicy::ScramSha256 => "scram-sha-256",
            AuthPolicy::Oidc => "oidc",
        }
    }
}

/// TLS policy (module docs): disabled by default.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TlsPolicy {
    /// Answer SSLRequest/GSSENCRequest with `N`.
    #[default]
    Disabled,
    /// Upgrade TCP connections when `SSLRequest` (or direct TLS) is sent; also allow plaintext.
    Optional,
    /// Reject plaintext, including unencrypted cancellation.
    Required,
}

/// Everything a [`crate::server::Server`] needs.
// CONTRACT
/// Optional branch check invoked after auth and branch resolution.
pub type BranchSessionCheck = Arc<dyn Fn(&BranchId) -> Result<()> + Send + Sync>;

#[derive(Clone)]
pub struct ServerConfig {
    /// The branch every connection of this listener is bound to (RFC 001 section 7).
    pub branch: String,
    /// Identity of that branch. When set, connections are bound by it and `branch` is only the name
    /// it had: the listener stays on its branch when the branch is renamed and the name reused.
    pub branch_id: Option<BranchId>,
    pub listen: Vec<ListenAddr>,
    pub auth: AuthPolicy,
    /// When present, all connections require a matching rule, including local peers.
    pub hba: Option<Arc<RwLock<crate::hba::Rules>>>,
    pub tls: TlsPolicy,
    pub tls_identity: Option<crate::tls::Identity>,
    /// Cipher suite selection and server-preference policy applied when building TLS configs.
    pub cipher_policy: crate::tls::TlsCipherPolicy,
    /// Maximum simultaneously established sessions (PG `max_connections`). Further connections get
    /// FATAL `53300 sorry, too many clients already`. Default 100.
    pub max_connections: usize,
    /// Slots reserved for roles with privileges of `pg_use_reserved_connections`. Default 0.
    pub reserved_connections: usize,
    /// Slots reserved for roles with the `SUPERUSER` attribute. Default 0 for programmatic
    /// configs (CLI `serve` defaults to PG's 3 when `max_connections > 3 + reserved_connections`).
    pub superuser_reserved_connections: usize,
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
    /// TCP keepalive settings (`tcp_keepalives_idle`, `tcp_keepalives_interval`,
    /// `tcp_keepalives_count`; `0` = OS default).
    pub tcp_keepalive: crate::tcp_keepalive::TcpKeepaliveConfig,
    /// Reloadable `postgresql.conf` server settings (lowest precedence: overridden by
    /// `postgresql.auto.conf` / `ALTER SYSTEM` and `-c` CLI overrides).
    pub main_conf_gucs: Vec<(String, String)>,
    /// Route connections to branches via `database@branch` or `-c pgarbor.branch=NAME`.
    pub branch_routing: bool,
    /// When routing is enabled, auto-create missing branches from the server's default branch.
    pub auto_branch: bool,
    /// Optional post-commit callback invoked with the durable `commit_seq` after a SQL commit.
    pub on_commit: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Optional Prometheus metrics registry updated by connection/auth/error paths.
    pub metrics: Option<Arc<crate::metrics::MetricsRegistry>>,
    /// Optional hash-chained audit log receiving auth-success and auth-failure events.
    pub audit_log: Option<Arc<crate::audit_log::AuditLog>>,
    /// Optional bounded connection pool gating active client sessions (`PGARBOR_POOL_*`).
    pub pool: Option<Arc<crate::pool::ConnectionPool<crate::pool::PoolSlot>>>,
    /// Optional branch check invoked after auth and branch resolution (e.g. disk-delta quota
    /// returning SQLSTATE `53100` and idle-TTL activity tracking).
    pub branch_session_check: Option<BranchSessionCheck>,
    /// Optional OIDC/JWT token authenticator used by `AuthPolicy::Oidc` and `oidc` HBA rules.
    pub oidc: Option<crate::auth::oidc::OidcAuth>,
    /// Optional server-wide dynamic PII masking registry installed on every wire session.
    pub masking: Option<ServerMasking>,
}

/// Server-wide dynamic PII masking registry installed on every wire session.
#[derive(Clone)]
pub struct ServerMasking {
    pub registry: Arc<pgarbor::MaskRegistry>,
    pub salt: Vec<u8>,
}

impl std::fmt::Debug for ServerMasking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerMasking")
            .field("registry", &self.registry)
            .field("salt", &"<redacted>")
            .field("salt_len", &self.salt.len())
            .finish()
    }
}

impl Drop for ServerMasking {
    fn drop(&mut self) {
        for byte in &mut self.salt {
            // SAFETY: `byte` is a valid, aligned, uniquely borrowed element of `self.salt`; the
            // volatile write plus compiler fence prevents the optimizer from eliding zeroization on drop.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("branch", &self.branch)
            .field("branch_id", &self.branch_id)
            .field("listen", &self.listen)
            .field("auth", &self.auth)
            .field("hba", &self.hba)
            .field("tls", &self.tls)
            .field("tls_identity", &self.tls_identity)
            .field("cipher_policy", &self.cipher_policy)
            .field("max_connections", &self.max_connections)
            .field("reserved_connections", &self.reserved_connections)
            .field("superuser_reserved_connections", &self.superuser_reserved_connections)
            .field("startup_timeout", &self.startup_timeout)
            .field("idle_poll", &self.idle_poll)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .field("unix_socket_mode", &self.unix_socket_mode)
            .field("default_gucs", &self.default_gucs)
            .field("command_line_gucs", &self.command_line_gucs)
            .field("transcript", &self.transcript)
            .field("shutdown_grace", &self.shutdown_grace)
            .field("allow_nonloopback", &self.allow_nonloopback)
            .field("tcp_nodelay", &self.tcp_nodelay)
            .field("tcp_keepalive", &self.tcp_keepalive)
            .field("main_conf_gucs", &self.main_conf_gucs)
            .field("branch_routing", &self.branch_routing)
            .field("auto_branch", &self.auto_branch)
            .field("on_commit", &self.on_commit.is_some())
            .field("metrics", &self.metrics.is_some())
            .field("audit_log", &self.audit_log.is_some())
            .field("pool", &self.pool.is_some())
            .field("branch_session_check", &self.branch_session_check.is_some())
            .field("oidc", &self.oidc.is_some())
            .field("masking", &self.masking.is_some())
            .finish()
    }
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
            tls_identity: None,
            cipher_policy: crate::tls::TlsCipherPolicy::default(),
            max_connections: 100,
            reserved_connections: 0,
            superuser_reserved_connections: 0,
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
            tcp_keepalive: crate::tcp_keepalive::TcpKeepaliveConfig::default(),
            main_conf_gucs: Vec::new(),
            branch_routing: false,
            auto_branch: false,
            on_commit: None,
            metrics: None,
            audit_log: None,
            pool: None,
            branch_session_check: None,
            oidc: None,
            masking: None,
        }
    }

    /// Install a server-wide dynamic PII masking configuration on every wire session.
    pub fn with_masking(mut self, masking: ServerMasking) -> ServerConfig {
        self.masking = Some(masking);
        self
    }

    /// Bind connections to a branch identity (see `branch_id`).
    pub fn with_branch_id(mut self, id: BranchId) -> ServerConfig {
        self.branch_id = Some(id);
        self
    }

    /// Install an ordered HBA rule set (replaces `auth` policy for connection checks).
    pub fn with_hba(mut self, rules: crate::hba::Rules) -> ServerConfig {
        self.hba = Some(Arc::new(RwLock::new(rules)));
        self
    }

    /// Atomically replace the active HBA rule set (used on `SIGHUP` live reload).
    /// Rejects rules that require a client CA when this listener has no per-rule CA configured,
    /// leaving the active HBA snapshot untouched.
    pub fn reload_hba(&self, rules: crate::hba::Rules) -> Result<()> {
        let Some(slot) = &self.hba else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "cannot reload pg_hba.conf: no HBA configuration is attached",
            ));
        };
        let hba_needs_ca = rules.needs_client_ca();
        let per_rule = self.tls_identity.as_ref().is_some_and(|identity| identity.per_rule());
        if hba_needs_ca && !per_rule {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "hba_file certificate rules require TLS and a per-rule client CA",
            ));
        }
        if self.tls == TlsPolicy::Required && hba_needs_ca != per_rule {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "hba_file certificate rules require TLS and a per-rule client CA",
            ));
        }
        if rules.needs_oidc() && self.oidc.is_none() {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "hba_file oidc rules require oidc configuration",
            ));
        }
        let mut guard = slot.write().unwrap_or_else(|e| e.into_inner());
        *guard = rules;
        Ok(())
    }

    /// Re-read and parse the attached `pg_hba.conf` (and `pg_ident.conf` if attached), then
    /// atomically swap the immutable HBA snapshot. Errors leave the active policy untouched.
    pub fn reload_hba_file(&self) -> Result<()> {
        let Some(slot) = &self.hba else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "cannot reload pg_hba.conf: no HBA configuration is attached",
            ));
        };
        let (hba_path, ident_path) = {
            let guard = slot.read().unwrap_or_else(|e| e.into_inner());
            (guard.path.clone(), guard.ident_maps().and_then(|m| m.path()).map(str::to_owned))
        };
        let rules = match ident_path {
            Some(ident) => crate::hba::Rules::load_with_ident(
                std::path::Path::new(&hba_path),
                std::path::Path::new(&ident),
            )?,
            None => crate::hba::Rules::load(std::path::Path::new(&hba_path))?,
        };
        self.reload_hba(rules)
    }

    /// What connections are bound to: the identity when known, else the name.
    pub fn branch_ref(&self) -> BranchRef {
        match self.branch_id {
            Some(id) => BranchRef::id(id),
            None => BranchRef::name(self.branch.as_str()),
        }
    }

    /// True when connection-time branch routing is enabled (`auto_branch` implies `branch_routing`).
    pub fn branch_routing_enabled(&self) -> bool {
        self.branch_routing || self.auto_branch
    }

    /// Replace the listener list with one TCP listener.
    pub fn with_tcp(mut self, host: &str, port: u16) -> ServerConfig {
        self.listen = vec![ListenAddr::Tcp { host: host.to_string(), port }];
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
    /// * TLS requires an identity, TCP-only listeners and no transcript sink.
    /// * non-loopback TCP host without `allow_nonloopback`: `42501 refusing to listen on non-loopback
    ///   address "H"` (HINT: pass allow_nonloopback with a password or cert auth policy);
    /// * non-loopback TCP host with `allow_nonloopback` and `AuthPolicy::Trust`: `42501 refusing
    ///   trust authentication on a non-loopback address`.
    pub fn validate(&self) -> Result<()> {
        if self.listen.is_empty() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "no listen address configured"));
        }
        if self.max_connections == 0 {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "max_connections must be positive"));
        }
        if self.reserved_connections.saturating_add(self.superuser_reserved_connections) >= self.max_connections {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "superuser_reserved_connections plus reserved_connections must be less than max_connections",
            ));
        }
        if matches!(self.tls, TlsPolicy::Required | TlsPolicy::Optional) != self.tls_identity.is_some() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "configure TLS with require_tls"));
        }
        let hba_needs_ca = self
            .hba
            .as_ref()
            .is_some_and(|rules| rules.read().unwrap_or_else(|e| e.into_inner()).needs_client_ca());
        let hba_needs_oidc = self
            .hba
            .as_ref()
            .is_some_and(|rules| rules.read().unwrap_or_else(|e| e.into_inner()).needs_oidc());
        let client = self.tls_identity.as_ref().and_then(|identity| identity.client_policy());
        let per_rule = self.tls_identity.as_ref().is_some_and(|identity| identity.per_rule());
        if self.hba.is_some() && (self.auth != AuthPolicy::Auto || client.is_some()) {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "hba_file conflicts with a listener-wide authentication policy"));
        }
        if hba_needs_oidc && self.oidc.is_none() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "hba_file oidc rules require oidc configuration"));
        }
        if self.auth == AuthPolicy::Oidc {
            if self.oidc.is_none() {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "oidc authentication requires oidc configuration"));
            }
            if self.tls == TlsPolicy::Disabled
                && self.listen.iter().any(|l| matches!(l, ListenAddr::Tcp { .. }))
            {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "oidc authentication requires TLS for TCP listeners"));
            }
        }
        if hba_needs_ca && !per_rule {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "hba_file certificate rules require TLS and a per-rule client CA"));
        }
        if self.tls == TlsPolicy::Required && hba_needs_ca != per_rule {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "hba_file certificate rules require TLS and a per-rule client CA"));
        }
        if self.auth == AuthPolicy::Cert && client != Some(crate::tls::ClientCert::VerifyFull) {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "cert authentication requires verify-full client TLS"));
        }
        if client.is_some() && matches!(self.auth, AuthPolicy::Trust | AuthPolicy::Auto) {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "client TLS requires cert or an explicit password method"));
        }
        if self.tls != TlsPolicy::Disabled && self.transcript.is_some() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "TLS does not allow wire transcripts"));
        }
        if self.tls == TlsPolicy::Required
            && self.listen.iter().any(|l| matches!(l, ListenAddr::Unix { .. }))
        {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "TLS requires TCP only"));
        }
        for l in &self.listen {
            if let ListenAddr::Tcp { host, .. } = l
                && !is_loopback_host(host) {
                    if !self.allow_nonloopback {
                        return Err(PgError::new(
                            SqlState::INSUFFICIENT_PRIVILEGE,
                            format!("refusing to listen on non-loopback address \"{host}\""),
                        )
                        .with_hint("pass allow_nonloopback together with a password or certificate authentication policy"));
                    }
                    if self.auth == AuthPolicy::Trust {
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
    fn reserved_connections_validate_enforces_strict_sum() {
        let mut c = ServerConfig::loopback("main");
        c.max_connections = 5;
        c.reserved_connections = 2;
        c.superuser_reserved_connections = 2;
        assert!(c.validate().is_ok());

        c.superuser_reserved_connections = 3;
        let err = c.validate().unwrap_err();
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(
            err.message,
            "superuser_reserved_connections plus reserved_connections must be less than max_connections"
        );
    }

    #[test]
    fn auth_policy_parse() {
        assert_eq!(AuthPolicy::parse("SCRAM-SHA-256"), Some(AuthPolicy::ScramSha256));
        assert_eq!(AuthPolicy::parse("nope"), None);
    }

    #[test]
    fn server_masking_debug_redacts_salt() {
        let secret = b"super-secret-masking-salt".to_vec();
        let masking = ServerMasking {
            registry: Arc::new(pgarbor::MaskRegistry::new()),
            salt: secret,
        };
        let dbg = format!("{masking:?}");
        assert!(!dbg.contains("super-secret-masking-salt"), "salt leaked in Debug: {dbg}");
        assert!(dbg.contains("<redacted>"), "missing redaction marker: {dbg}");
        assert!(dbg.contains("salt_len: 25"), "missing salt_len: {dbg}");
    }
}
